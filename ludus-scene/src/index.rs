//! The cooked scene index: what `ludus-cook` writes beside the cooked blobs
//! and what a game reads to build its world. It names assets by hash and
//! places them; it holds no geometry and no texels.
//!
//! The file comes from the title's signed bundle, and is read as if it did
//! not: every count is bounded before anything is allocated, every number is
//! checked, and a file with bytes left over is refused.
//!
//! Format 1, little-endian:
//!
//! ```text
//! "LUDUSSCN"  u32 format
//! u32 geometries  u32 textures  u32 materials  u32 models  u32 flags
//! environment radiance 3×f32
//! camera: origin 3×f32, rotation 4×f32 (x y z w), vertical field of view
//!         f32 radians, width over height f32        (zeros unless flag 1)
//! sun: direction to the light 3×f32, irradiance 3×f32 (zeros unless flag 2)
//! geometries × 32-byte hash
//! textures × 32-byte hash
//! materials × { base colour 3×f32, u32 texture or NONE }
//! models × { u8 name length, name, u32 geometry, u32 material,
//!            translation 3×f32, rotation 4×f32, scale 3×f32,
//!            u8 body, u8 shape, shape centre 3×f32, shape half extents 3×f32 }
//! ```

pub const MAGIC: &[u8; 8] = b"LUDUSSCN";
pub const FORMAT: u32 = 1;
pub const NONE: u32 = u32::MAX;
pub const MAX_INDEX_BYTES: usize = 16 << 20;
pub const MAX_ENTRIES: u32 = 65_536;
pub const MAX_NAME: usize = 64;
const FLAG_CAMERA: u32 = 1;
const FLAG_SUN: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// Drawn, and nothing collides with it.
    None,
    /// Collides and never moves.
    Fixed,
    /// Collides, falls and is pushed.
    Dynamic,
}

/// A collision shape in the mesh's own space, before the model's scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    None,
    Box { centre: [f32; 3], half: [f32; 3] },
    Ball { centre: [f32; 3], radius: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Material {
    pub base_colour: [f32; 3],
    /// An index into [`Index::textures`].
    pub texture: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub name: String,
    /// Indices into [`Index::geometries`] and [`Index::materials`].
    pub geometry: u32,
    pub material: u32,
    pub translation: [f32; 3],
    /// A unit quaternion, x y z w.
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
    pub body: Body,
    pub shape: Shape,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub origin: [f32; 3],
    /// A unit quaternion, x y z w. Unrotated, it looks along -z with +y up.
    pub rotation: [f32; 4],
    /// Top to bottom, in radians.
    pub field_of_view: f32,
    /// Width over height.
    pub aspect: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sun {
    /// From the scene towards the light, length one.
    pub direction: [f32; 3],
    pub irradiance: [f32; 3],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub environment: [f32; 3],
    pub camera: Option<Camera>,
    pub sun: Option<Sun>,
    pub geometries: Vec<[u8; 32]>,
    pub textures: Vec<[u8; 32]>,
    pub materials: Vec<Material>,
    pub models: Vec<Model>,
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (head, tail) = self.0.split_at_checked(n).ok_or("index is cut short")?;
        self.0 = tail;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(*self.take(1)?.first().ok_or("index is cut short")?)
    }
    fn u32(&mut self) -> Result<u32, &'static str> {
        let bytes: [u8; 4] = self.take(4)?.try_into().map_err(|_| "index is cut short")?;
        Ok(u32::from_le_bytes(bytes))
    }
    /// A finite number no larger than a million either way.
    fn f32(&mut self) -> Result<f32, &'static str> {
        let value = f32::from_bits(self.u32()?);
        if value.is_finite() && value.abs() <= 1e6 {
            Ok(value)
        } else {
            Err("index holds a number out of range")
        }
    }
    fn floats<const N: usize>(&mut self) -> Result<[f32; N], &'static str> {
        let mut out = [0.0; N];
        for slot in &mut out {
            *slot = self.f32()?;
        }
        Ok(out)
    }
    fn hash(&mut self) -> Result<[u8; 32], &'static str> {
        self.take(32)?.try_into().map_err(|_| "index is cut short")
    }
    fn count(&mut self) -> Result<u32, &'static str> {
        let n = self.u32()?;
        if n > MAX_ENTRIES {
            return Err("index holds too many entries");
        }
        Ok(n)
    }
}

fn unit<const N: usize>(v: &[f32; N]) -> bool {
    (v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() <= 1e-3
}
fn colour(v: &[f32; 3]) -> bool {
    v.iter().all(|x| (0.0..=1.0).contains(x))
}
fn light(v: &[f32; 3]) -> bool {
    v.iter().all(|x| (0.0..=1e6).contains(x))
}

impl Index {
    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_INDEX_BYTES {
            return Err("index is too large");
        }
        let mut r = Reader(bytes);
        if r.take(8)? != MAGIC {
            return Err("not a scene index");
        }
        if r.u32()? != FORMAT {
            return Err("scene index format is not known");
        }
        let (geometries, textures, materials, models) = (r.count()?, r.count()?, r.count()?, r.count()?);
        let flags = r.u32()?;
        if flags & !(FLAG_CAMERA | FLAG_SUN) != 0 {
            return Err("scene index flags are not known");
        }
        let environment: [f32; 3] = r.floats()?;
        if !light(&environment) {
            return Err("environment is out of range");
        }
        let camera = Camera {
            origin: r.floats()?,
            rotation: r.floats()?,
            field_of_view: r.f32()?,
            aspect: r.f32()?,
        };
        let camera = if flags & FLAG_CAMERA == 0 {
            None
        } else if unit(&camera.rotation)
            && (0.01..=3.0).contains(&camera.field_of_view)
            && (0.01..=100.0).contains(&camera.aspect)
        {
            Some(camera)
        } else {
            return Err("camera is out of range");
        };
        let sun = Sun { direction: r.floats()?, irradiance: r.floats()? };
        let sun = if flags & FLAG_SUN == 0 {
            None
        } else if unit(&sun.direction) && light(&sun.irradiance) {
            Some(sun)
        } else {
            return Err("sun is out of range");
        };

        // Each entry below is at least 16 bytes, so the bytes that are left
        // bound every allocation before it is made.
        let entries = u64::from(geometries) + u64::from(textures) + u64::from(materials) + u64::from(models);
        if usize::try_from(entries.saturating_mul(16)).map_or(true, |need| need > r.0.len()) {
            return Err("index is cut short");
        }
        let mut out = Index {
            environment,
            camera,
            sun,
            geometries: Vec::new(),
            textures: Vec::new(),
            materials: Vec::new(),
            models: Vec::new(),
        };
        for _ in 0..geometries {
            out.geometries.push(r.hash()?);
        }
        for _ in 0..textures {
            out.textures.push(r.hash()?);
        }
        for _ in 0..materials {
            let base_colour: [f32; 3] = r.floats()?;
            let texture = r.u32()?;
            if !colour(&base_colour) {
                return Err("material colour is out of range");
            }
            let texture = match texture {
                NONE => None,
                t if t < textures => Some(t),
                _ => return Err("material names a texture the index lacks"),
            };
            out.materials.push(Material { base_colour, texture });
        }
        for _ in 0..models {
            let len = usize::from(r.u8()?);
            if len > MAX_NAME {
                return Err("model name is too long");
            }
            let name = std::str::from_utf8(r.take(len)?).map_err(|_| "model name is not text")?;
            let (geometry, material) = (r.u32()?, r.u32()?);
            if geometry >= geometries || material >= materials {
                return Err("model names an entry the index lacks");
            }
            let (translation, rotation, scale): ([f32; 3], [f32; 4], [f32; 3]) =
                (r.floats()?, r.floats()?, r.floats()?);
            if !unit(&rotation) || scale.iter().any(|s| s.abs() < 1e-6) {
                return Err("model placement is out of range");
            }
            let (body, shape) = (r.u8()?, r.u8()?);
            let (centre, half): ([f32; 3], [f32; 3]) = (r.floats()?, r.floats()?);
            let body = match body {
                0 => Body::None,
                1 => Body::Fixed,
                2 => Body::Dynamic,
                _ => return Err("model body is not known"),
            };
            let shape = match shape {
                0 => Shape::None,
                1 if half.iter().all(|h| *h > 0.0) => Shape::Box { centre, half },
                2 if half[0] > 0.0 => Shape::Ball { centre, radius: half[0] },
                1 | 2 => return Err("collision shape is empty"),
                _ => return Err("collision shape is not known"),
            };
            if (body == Body::None) != (shape == Shape::None) {
                return Err("a body needs a shape, and a shape a body");
            }
            out.models.push(Model {
                name: name.to_owned(),
                geometry,
                material,
                translation,
                rotation,
                scale,
                body,
                shape,
            });
        }
        if !r.0.is_empty() {
            return Err("index has bytes left over");
        }
        Ok(out)
    }

    /// The bytes [`Index::decode`] reads back. `Err` if `decode` would
    /// refuse them.
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        let count = |n: usize| u32::try_from(n).map_err(|_| "index holds too many entries");
        let mut out = Vec::new();
        let floats = |out: &mut Vec<u8>, v: &[f32]| {
            for x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        };
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT.to_le_bytes());
        for n in [self.geometries.len(), self.textures.len(), self.materials.len(), self.models.len()] {
            out.extend_from_slice(&count(n)?.to_le_bytes());
        }
        let flags = if self.camera.is_some() { FLAG_CAMERA } else { 0 }
            | if self.sun.is_some() { FLAG_SUN } else { 0 };
        out.extend_from_slice(&flags.to_le_bytes());
        floats(&mut out, &self.environment);
        match &self.camera {
            Some(c) => {
                floats(&mut out, &c.origin);
                floats(&mut out, &c.rotation);
                floats(&mut out, &[c.field_of_view, c.aspect]);
            }
            None => floats(&mut out, &[0.0; 9]),
        }
        match &self.sun {
            Some(s) => {
                floats(&mut out, &s.direction);
                floats(&mut out, &s.irradiance);
            }
            None => floats(&mut out, &[0.0; 6]),
        }
        for hash in self.geometries.iter().chain(&self.textures) {
            out.extend_from_slice(hash);
        }
        for m in &self.materials {
            floats(&mut out, &m.base_colour);
            out.extend_from_slice(&m.texture.unwrap_or(NONE).to_le_bytes());
        }
        for m in &self.models {
            let len = u8::try_from(m.name.len()).map_err(|_| "model name is too long")?;
            out.push(len);
            out.extend_from_slice(m.name.as_bytes());
            out.extend_from_slice(&m.geometry.to_le_bytes());
            out.extend_from_slice(&m.material.to_le_bytes());
            floats(&mut out, &m.translation);
            floats(&mut out, &m.rotation);
            floats(&mut out, &m.scale);
            out.push(match m.body {
                Body::None => 0,
                Body::Fixed => 1,
                Body::Dynamic => 2,
            });
            let (kind, centre, half) = match m.shape {
                Shape::None => (0, [0.0; 3], [0.0; 3]),
                Shape::Box { centre, half } => (1, centre, half),
                Shape::Ball { centre, radius } => (2, centre, [radius, 0.0, 0.0]),
            };
            out.push(kind);
            floats(&mut out, &centre);
            floats(&mut out, &half);
        }
        Self::decode(&out)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Index {
        Index {
            environment: [0.2, 0.3, 0.4],
            camera: Some(Camera {
                origin: [0., 2., 8.],
                rotation: [0., 0., 0., 1.],
                field_of_view: 0.8,
                aspect: 16. / 9.,
            }),
            sun: Some(Sun { direction: [0., 1., 0.], irradiance: [3., 3., 2.5] }),
            geometries: vec![[1; 32], [2; 32]],
            textures: vec![[3; 32]],
            materials: vec![
                Material { base_colour: [1., 1., 1.], texture: Some(0) },
                Material { base_colour: [0.8, 0.1, 0.1], texture: None },
            ],
            models: vec![
                Model {
                    name: "ground".into(),
                    geometry: 0,
                    material: 0,
                    translation: [0., -0.5, 0.],
                    rotation: [0., 0., 0., 1.],
                    scale: [10., 0.5, 10.],
                    body: Body::Fixed,
                    shape: Shape::Box { centre: [0.; 3], half: [1.; 3] },
                },
                Model {
                    name: "ball".into(),
                    geometry: 1,
                    material: 1,
                    translation: [0., 3., 0.],
                    rotation: [0., 0., 0., 1.],
                    scale: [0.5; 3],
                    body: Body::Dynamic,
                    shape: Shape::Ball { centre: [0.; 3], radius: 1. },
                },
                Model {
                    name: String::new(),
                    geometry: 1,
                    material: 1,
                    translation: [4., 1., 0.],
                    rotation: [0., 0., 0., 1.],
                    scale: [1.; 3],
                    body: Body::None,
                    shape: Shape::None,
                },
            ],
        }
    }

    #[test]
    fn an_index_reads_back_as_written() {
        let index = sample();
        let bytes = index.encode().unwrap();
        assert_eq!(Index::decode(&bytes).unwrap(), index);
        let mut bare = sample();
        bare.camera = None;
        bare.sun = None;
        assert_eq!(Index::decode(&bare.encode().unwrap()).unwrap(), bare);
    }

    #[test]
    fn a_damaged_index_is_refused_wherever_it_is_cut_or_changed() {
        let bytes = sample().encode().unwrap();
        for len in 0..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(Index::decode(&longer), Err("index has bytes left over"));

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = sample();
            change(&mut index);
            index.encode().unwrap_err()
        };
        assert_eq!(refused(&|i| i.models[0].geometry = 2), "model names an entry the index lacks");
        assert_eq!(refused(&|i| i.models[1].material = 2), "model names an entry the index lacks");
        assert_eq!(refused(&|i| i.materials[0].texture = Some(1)), "material names a texture the index lacks");
        assert_eq!(refused(&|i| i.materials[1].base_colour[0] = 1.5), "material colour is out of range");
        assert_eq!(refused(&|i| i.models[0].translation[1] = f32::NAN), "index holds a number out of range");
        assert_eq!(refused(&|i| i.models[0].rotation = [0.; 4]), "model placement is out of range");
        assert_eq!(refused(&|i| i.models[0].scale[2] = 0.0), "model placement is out of range");
        assert_eq!(refused(&|i| i.models[0].shape = Shape::None), "a body needs a shape, and a shape a body");
        assert_eq!(
            refused(&|i| i.models[1].shape = Shape::Ball { centre: [0.; 3], radius: 0. }),
            "collision shape is empty"
        );
        assert_eq!(refused(&|i| i.camera.as_mut().unwrap().aspect = 0.0), "camera is out of range");
        assert_eq!(refused(&|i| i.sun.as_mut().unwrap().direction = [0., 2., 0.]), "sun is out of range");
        assert_eq!(refused(&|i| i.models[0].name = "n".repeat(65)), "model name is too long");

        // A count far above what the bytes could hold allocates nothing.
        let mut greedy = bytes.clone();
        greedy[12..16].copy_from_slice(&MAX_ENTRIES.to_le_bytes());
        assert_eq!(Index::decode(&greedy), Err("index is cut short"));
        greedy[12..16].copy_from_slice(&(MAX_ENTRIES + 1).to_le_bytes());
        assert_eq!(Index::decode(&greedy), Err("index holds too many entries"));
        let mut other = bytes.clone();
        other[8] = 2;
        assert_eq!(Index::decode(&other), Err("scene index format is not known"));
    }
}
