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
//!
//! Format 2 is written for a scene with a skin, and is format 1 with
//! three additions: the skins and the clips that move them stand between
//! the materials and the models, and each model ends with the skin it is
//! drawn under.
//!
//! ```text
//! u32 skins
//! skins × { u32 joints (1 to 256),
//!           joints × { u8 name length, name, u32 parent or NONE,
//!                      translation 3×f32, rotation 4×f32, scale 3×f32,
//!                      inverse bind 12×f32 (three rows of four) } }
//! u32 clips
//! clips × { u8 name length, name, u32 skin, 32-byte hash }
//! models × { as in format 1, then u32 skin or NONE }
//! ```
//!
//! A joint's parent comes before it in its skin, so one pass from the first
//! joint to the last places them all.

pub const MAGIC: &[u8; 8] = b"LUDUSSCN";
pub const FORMAT: u32 = 1;
/// The format of a scene with a skin.
pub const FORMAT_SKINS: u32 = 2;
pub const MAX_SKINS: u32 = 4096;
/// As many as a pose holds.
pub const MAX_JOINTS: u32 = 256;
pub const NONE: u32 = u32::MAX;
pub const MAX_INDEX_BYTES: usize = 16 << 20;
pub const MAX_ENTRIES: u32 = 65_536;
pub const MAX_NAME: usize = 64;
const FLAG_CAMERA: u32 = 1;
const FLAG_SUN: u32 = 2;
/// After the models: `u32 looks`, then each look as `u32 material`, its
/// stage's hash and sixteen numbers. A reader from before looks refuses
/// the flag.
const FLAG_LOOKS: u32 = 4;
/// After the looks: `u32 finishes`, then each finish as `u32 material`,
/// metal and roughness (2×f32), the measures texture and the normal
/// texture (u32 or NONE each), the normal texture's scale (f32), the
/// occlusion texture (u32 or NONE) and its strength (f32), what the
/// surface sends of itself (3×f32) and that light's texture (u32 or
/// NONE). A reader from before finishes refuses the flag.
const FLAG_FINISHES: u32 = 8;
/// After the finishes: `u32 alphas`, then for each finish that is not
/// all there and opaque its `u32 material`, its alpha (f32, 0..=1), how
/// the alpha is read (u32: 1 cut-out, 2 blended, 0 opaque) and the
/// cut-out's cutoff (f32, 0..=1). Each names a material with a finish,
/// once. A reader from before alpha refuses the flag.
const FLAG_ALPHAS: u32 = 16;
/// After the alphas: `u32 lights` (1 to `fresco_3d::MAX_LIGHTS`), then
/// each light's position 3×f32, power 3×f32 in watts, range f32, u32
/// spot (0 or 1), the way a spot points 3×f32 at length one and its
/// cone's two angles 2×f32, and u32 shadow (1 for a spot that casts
/// shadows, at most `fresco_3d::MAX_SHADOWED` of them):
/// `fresco_3d::LightParams`, held to its
/// limits and, as every number of an index, to [`MAX_NUMBER`]. A reader
/// from before lights refuses the flag.
const FLAG_LIGHTS: u32 = 32;
/// After the lights: `u32 settings` (1 to [`MAX_SETTINGS`]), then each in
/// the order of their names, no two the same: u8 name length (1 to
/// [`MAX_NAME`]), name, u8 kind and what it is: 0 a number f64; 1 a flag
/// u8 (0 or 1); 2 text, u16 length (at most [`MAX_TEXT`]) and the text;
/// 3 numbers, u8 how many (2 to 4) and as many f64. Every number is
/// finite. A reader from before settings refuses the flag.
const FLAG_SETTINGS: u32 = 64;
/// After the settings: `u32 morphs` (1 to one a geometry), then each as
/// `u32 geometry`, its targets' hash and `u32 targets` (1 to
/// `fresco_3d::MAX_TARGETS`), each target a u8 name length and name; then
/// `u32 standings`, each as `u32 model` and as many weights f32 as the
/// morph of the model's geometry has targets; then `u32 clips`, each as u8
/// name length, name, `u32 morph` and 32-byte hash. A morph names a
/// geometry no other does, and a standing a model no other does. A reader
/// from before morphs refuses the flag.
const FLAG_MORPHS: u32 = 128;
pub const MAX_SETTINGS: usize = 1024;
/// The longest text of a setting, in bytes.
pub const MAX_TEXT: usize = 1024;
/// No number of an index, but for a setting's, is further from zero: a light's power in a file
/// is at most this many watts.
pub const MAX_NUMBER: f32 = 1e6;
/// The bytes of one light.
const LIGHT_BYTES: usize = 56;
/// As `fresco_3d::MAX_NORMAL_SCALE`: the most a normal texture is scaled
/// by, either way.
pub const MAX_NORMAL_SCALE: f32 = 16.0;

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
    /// An index into [`Index::skins`]: the mesh is drawn where the skin's
    /// joints put it. Such a model has no body.
    pub skin: Option<u32>,
}

/// A material drawn by a surface stage of the title's own: the stage's
/// SPIR-V by its hash (`fresco_3d::admit_stage` says what the worker
/// takes), and the sixteen numbers it reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    /// An index into [`Index::materials`]; no two looks name the same.
    pub material: u32,
    pub stage: [u8; 32],
    pub own: [f32; 16],
}

/// The finish of a material (glTF's metallic-roughness model); its base
/// colour and that colour's texture are the material's own. Each texture
/// is an index into [`Index::textures`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finish {
    /// An index into [`Index::materials`]; no two finishes name the same,
    /// and none names a material with a look.
    pub material: u32,
    pub metallic: f32,
    pub roughness: f32,
    /// Roughness in green and metal in blue, multiplying the two numbers.
    pub measures: Option<u32>,
    pub normal: Option<u32>,
    pub normal_scale: f32,
    pub occlusion: Option<u32>,
    pub occlusion_strength: f32,
    pub emissive: [f32; 3],
    pub emissive_texture: Option<u32>,
    /// How much of the surface is there, 0..=1, times the alpha of the
    /// material's texture; read as `alpha` says.
    pub opacity: f32,
    pub alpha: Alpha,
}

/// How a finish's alpha is read (`fresco_3d::ALPHA_OPAQUE` and its
/// fellows).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alpha {
    /// Not at all: the surface is all there.
    Opaque,
    /// The surface is there where its alpha reaches this cutoff, 0..=1.
    Cut(f32),
    /// The surface's colour joins what is behind it by its alpha.
    Blended,
}

impl Finish {
    /// Whether the finish says anything of alpha: one that is all there
    /// and opaque is written without.
    fn has_alpha(&self) -> bool {
        (self.opacity, self.alpha) != (1.0, Alpha::Opaque)
    }
}

/// A value the level gives the game's code by name.
#[derive(Clone, Debug, PartialEq)]
pub enum Setting {
    Number(f64),
    Flag(bool),
    Text(String),
    /// Two to four numbers.
    Numbers(Vec<f64>),
}

/// One joint of a skin.
#[derive(Clone, Debug, PartialEq)]
pub struct Joint {
    pub name: String,
    /// An earlier joint of the same skin; without one the joint is placed
    /// in the scene.
    pub parent: Option<u32>,
    /// Where the joint rests, relative to its parent.
    pub translation: [f32; 3],
    /// A unit quaternion, x y z w.
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
    /// Three rows that take a position of the mesh into the joint's own
    /// space as the mesh was bound to it.
    pub inverse_bind: [[f32; 4]; 3],
}

/// An animation of one skin: a cooked clip (`crate::clip`) by its hash.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipRef {
    pub name: String,
    /// An index into [`Index::skins`].
    pub skin: u32,
    pub hash: [u8; 32],
}

/// A skeleton and how a mesh is bound to it. A vertex's joint numbers count
/// along `joints`.
#[derive(Clone, Debug, PartialEq)]
pub struct Skin {
    pub joints: Vec<Joint>,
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

/// The targets of a geometry: cooked (`fresco_3d::Targets`) by their hash,
/// and a name for each, which may be empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Morph {
    /// An index into [`Index::geometries`]; no two morphs name the same.
    pub geometry: u32,
    pub targets: [u8; 32],
    pub names: Vec<String>,
}

/// What the index holds of meshes that change shape. A model whose
/// geometry has a morph is drawn by its weights.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Morphs {
    pub morphs: Vec<Morph>,
    /// The models that start at other weights than zero: an index into
    /// [`Index::models`], and a weight for each target.
    pub standing: Vec<(u32, Vec<f32>)>,
    /// Animations of the weights of one morph.
    pub clips: Vec<MorphClip>,
}

/// An animation of a morph's weights: a cooked clip (`crate::clip`) of
/// `Path::Weight` tracks, one joint for each target.
#[derive(Clone, Debug, PartialEq)]
pub struct MorphClip {
    pub name: String,
    /// An index into [`Morphs::morphs`].
    pub morph: u32,
    pub hash: [u8; 32],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub environment: [f32; 3],
    pub camera: Option<Camera>,
    pub sun: Option<Sun>,
    pub geometries: Vec<[u8; 32]>,
    pub textures: Vec<[u8; 32]>,
    pub materials: Vec<Material>,
    pub skins: Vec<Skin>,
    pub clips: Vec<ClipRef>,
    pub models: Vec<Model>,
    /// The materials a stage of the title's own draws.
    pub looks: Vec<Look>,
    /// The materials with a finish; the others are plain scattering
    /// surfaces.
    pub finishes: Vec<Finish>,
    /// The scene's point lights and spots.
    pub lights: Vec<fresco_3d::LightParams>,
    /// What the game's code reads by name, in the order of the names.
    pub settings: Vec<(String, Setting)>,
    pub morphs: Morphs,
}

impl Index {
    /// The morph of a geometry, and its place in [`Morphs::morphs`].
    pub fn morph_of(&self, geometry: u32) -> Option<(u32, &Morph)> {
        (0u32..).zip(&self.morphs.morphs).find(|(_, morph)| morph.geometry == geometry)
    }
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
        if value.is_finite() && value.abs() <= MAX_NUMBER {
            Ok(value)
        } else {
            Err("index holds a number out of range")
        }
    }
    fn f64(&mut self) -> Result<f64, &'static str> {
        let bytes: [u8; 8] = self.take(8)?.try_into().map_err(|_| "index is cut short")?;
        Some(f64::from_le_bytes(bytes)).filter(|x| x.is_finite()).ok_or("index holds a number out of range")
    }
    fn floats<const N: usize>(&mut self) -> Result<[f32; N], &'static str> {
        let mut out = [0.0; N];
        for slot in &mut out {
            *slot = self.f32()?;
        }
        Ok(out)
    }
    /// Text of at most [`MAX_NAME`] bytes behind a byte of its length.
    fn name(&mut self, too_long: &'static str, not_text: &'static str) -> Result<String, &'static str> {
        let len = usize::from(self.u8()?);
        if len > MAX_NAME {
            return Err(too_long);
        }
        std::str::from_utf8(self.take(len)?).map(str::to_owned).map_err(|_| not_text)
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
        let format = r.u32()?;
        if format != FORMAT && format != FORMAT_SKINS {
            return Err("scene index format is not known");
        }
        let (geometries, textures, materials, models) = (r.count()?, r.count()?, r.count()?, r.count()?);
        let flags = r.u32()?;
        if flags & !(FLAG_CAMERA | FLAG_SUN | FLAG_LOOKS | FLAG_FINISHES | FLAG_ALPHAS | FLAG_LIGHTS | FLAG_SETTINGS | FLAG_MORPHS) != 0 {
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
            skins: Vec::new(),
            clips: Vec::new(),
            models: Vec::new(),
            looks: Vec::new(),
            finishes: Vec::new(),
            lights: Vec::new(),
            settings: Vec::new(),
            morphs: Morphs::default(),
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
        let skins = if format == FORMAT_SKINS { r.u32()? } else { 0 };
        // A skin is at least 4 bytes and a joint 93.
        if skins > MAX_SKINS || usize::try_from(skins).map_or(true, |n| n.saturating_mul(4) > r.0.len()) {
            return Err("index holds too many skins");
        }
        for _ in 0..skins {
            let joints = r.u32()?;
            if joints == 0 || joints > MAX_JOINTS {
                return Err("a skin holds from 1 to 256 joints");
            }
            let mut skin = Skin { joints: Vec::new() };
            for at in 0..joints {
                let len = usize::from(r.u8()?);
                if len > MAX_NAME {
                    return Err("joint name is too long");
                }
                let name = std::str::from_utf8(r.take(len)?).map_err(|_| "joint name is not text")?;
                let parent = match r.u32()? {
                    NONE => None,
                    parent if parent < at => Some(parent),
                    _ => return Err("a joint's parent comes before it"),
                };
                let (translation, rotation, scale): ([f32; 3], [f32; 4], [f32; 3]) =
                    (r.floats()?, r.floats()?, r.floats()?);
                if !unit(&rotation) || scale.iter().any(|s| s.abs() < 1e-6) {
                    return Err("joint placement is out of range");
                }
                let inverse_bind = [r.floats()?, r.floats()?, r.floats()?];
                skin.joints.push(Joint { name: name.to_owned(), parent, translation, rotation, scale, inverse_bind });
            }
            out.skins.push(skin);
        }
        let clips = if format == FORMAT_SKINS { r.count()? } else { 0 };
        // A clip is at least 37 bytes.
        if usize::try_from(clips).map_or(true, |n| n.saturating_mul(37) > r.0.len()) {
            return Err("index is cut short");
        }
        for _ in 0..clips {
            let len = usize::from(r.u8()?);
            if len > MAX_NAME {
                return Err("clip name is too long");
            }
            let name = std::str::from_utf8(r.take(len)?).map_err(|_| "clip name is not text")?;
            let skin = r.u32()?;
            if skin >= skins {
                return Err("clip names a skin the index lacks");
            }
            out.clips.push(ClipRef { name: name.to_owned(), skin, hash: r.hash()? });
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
            let skin = match if format == FORMAT_SKINS { r.u32()? } else { NONE } {
                NONE => None,
                skin if skin < skins => Some(skin),
                _ => return Err("model names a skin the index lacks"),
            };
            if skin.is_some() && body != Body::None {
                return Err("a model under a skin has no body");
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
                skin,
            });
        }
        if flags & FLAG_LOOKS != 0 {
            let looks = r.u32()?;
            if looks == 0 || looks > materials {
                return Err("index holds looks for materials it lacks");
            }
            for _ in 0..looks {
                let look = Look { material: r.u32()?, stage: r.hash()?, own: r.floats()? };
                if look.material >= materials || out.looks.iter().any(|l| l.material == look.material) {
                    return Err("a look names a material the index lacks, or one that has a look");
                }
                out.looks.push(look);
            }
            if out.models.iter().any(|m| m.skin.is_some() && out.looks.iter().any(|l| l.material == m.material)) {
                return Err("a model under a skin has no look");
            }
        }
        if flags & FLAG_FINISHES != 0 {
            let finishes = r.u32()?;
            if finishes == 0 || finishes > materials {
                return Err("index holds finishes for materials it lacks");
            }
            let textured = |r: &mut Reader<'_>| match r.u32()? {
                NONE => Ok(None),
                t if t < textures => Ok(Some(t)),
                _ => Err("a finish names a texture the index lacks"),
            };
            for _ in 0..finishes {
                let finish = Finish {
                    material: r.u32()?,
                    metallic: r.f32()?,
                    roughness: r.f32()?,
                    measures: textured(&mut r)?,
                    normal: textured(&mut r)?,
                    normal_scale: r.f32()?,
                    occlusion: textured(&mut r)?,
                    occlusion_strength: r.f32()?,
                    emissive: r.floats()?,
                    emissive_texture: textured(&mut r)?,
                    opacity: 1.0,
                    alpha: Alpha::Opaque,
                };
                if finish.material >= materials
                    || out.finishes.iter().any(|f| f.material == finish.material)
                    || out.looks.iter().any(|l| l.material == finish.material)
                {
                    return Err("a finish names a material the index lacks, or one that has a finish or a look");
                }
                if !colour(&[finish.metallic, finish.roughness, finish.occlusion_strength])
                    || finish.normal_scale.abs() > MAX_NORMAL_SCALE
                    || !light(&finish.emissive)
                {
                    return Err("a finish is out of range");
                }
                out.finishes.push(finish);
            }
        }
        if flags & FLAG_ALPHAS != 0 {
            let alphas = r.u32()?;
            if alphas == 0 || alphas as usize > out.finishes.len() {
                return Err("index holds alphas for finishes it lacks");
            }
            let mut named = Vec::new();
            for _ in 0..alphas {
                let (material, opacity, mode, cutoff) = (r.u32()?, r.f32()?, r.u32()?, r.f32()?);
                let Some(finish) = out.finishes.iter_mut().find(|f| f.material == material) else {
                    return Err("an alpha names a material with no finish");
                };
                if named.contains(&material) {
                    return Err("an alpha names a material with no finish");
                }
                named.push(material);
                if !colour(&[opacity, cutoff, 0.0]) {
                    return Err("a finish is out of range");
                }
                finish.opacity = opacity;
                finish.alpha = match mode {
                    0 => Alpha::Opaque,
                    1 => Alpha::Cut(cutoff),
                    2 => Alpha::Blended,
                    _ => return Err("a finish is out of range"),
                };
                if (finish.opacity, finish.alpha) == (1.0, Alpha::Opaque) {
                    return Err("an alpha that says nothing");
                }
            }
        }
        if flags & FLAG_LIGHTS != 0 {
            let lights = r.u32()? as usize;
            if lights == 0 || lights > fresco_3d::MAX_LIGHTS || lights.saturating_mul(LIGHT_BYTES) > r.0.len() {
                return Err("index holds more lights than a scene, or none under their flag");
            }
            for _ in 0..lights {
                let light = fresco_3d::LightParams {
                    position: r.floats()?,
                    power: r.floats()?,
                    range: r.f32()?,
                    spot: r.u32()?,
                    direction: r.floats()?,
                    cone: r.floats()?,
                    shadow: r.u32()?,
                };
                // A spot's direction is held at length one, as the sun's.
                if !light.valid() || (light.spot == 1 && !unit(&light.direction)) {
                    return Err("a light is out of range");
                }
                if light.shadow == 1 && out.lights.iter().filter(|held| held.shadow == 1).count() >= fresco_3d::MAX_SHADOWED {
                    return Err("index holds more spots that cast shadows than a scene");
                }
                out.lights.push(light);
            }
        }
        if flags & FLAG_SETTINGS != 0 {
            let settings = r.u32()? as usize;
            if settings == 0 || settings > MAX_SETTINGS {
                return Err("index holds too many settings, or none under their flag");
            }
            for _ in 0..settings {
                let len = usize::from(r.u8()?);
                if len == 0 || len > MAX_NAME {
                    return Err("setting has no name, or one too long");
                }
                let name = std::str::from_utf8(r.take(len)?).map_err(|_| "setting name is not text")?;
                if out.settings.last().is_some_and(|(before, _)| before.as_str() >= name) {
                    return Err("settings are not in the order of their names");
                }
                let value = match r.u8()? {
                    0 => Setting::Number(r.f64()?),
                    1 => match r.u8()? {
                        0 => Setting::Flag(false),
                        1 => Setting::Flag(true),
                        _ => return Err("a flag is 0 or 1"),
                    },
                    2 => {
                        let len: [u8; 2] = r.take(2)?.try_into().map_err(|_| "index is cut short")?;
                        let len = usize::from(u16::from_le_bytes(len));
                        if len > MAX_TEXT {
                            return Err("a setting's text is too long");
                        }
                        Setting::Text(std::str::from_utf8(r.take(len)?).map_err(|_| "a setting's text is not text")?.to_owned())
                    }
                    3 => {
                        let many = r.u8()?;
                        if !(2..=4).contains(&many) {
                            return Err("a setting holds two to four numbers");
                        }
                        Setting::Numbers((0..many).map(|_| r.f64()).collect::<Result<_, _>>()?)
                    }
                    _ => return Err("setting kind is not known"),
                };
                out.settings.push((name.to_owned(), value));
            }
        }
        if flags & FLAG_MORPHS != 0 {
            let morphs = r.u32()?;
            if morphs == 0 || morphs > geometries {
                return Err("index holds morphs for geometries it lacks");
            }
            let mut named = std::collections::HashSet::new();
            for _ in 0..morphs {
                let (geometry, targets, count) = (r.u32()?, r.hash()?, r.u32()?);
                if geometry >= geometries || !named.insert(geometry) {
                    return Err("a morph names a geometry the index lacks, or one that has a morph");
                }
                if !(1..=fresco_3d::MAX_TARGETS).contains(&count) {
                    return Err("a morph holds from 1 to 128 targets");
                }
                let names = (0..count)
                    .map(|_| r.name("target name is too long", "target name is not text"))
                    .collect::<Result<_, _>>()?;
                out.morphs.morphs.push(Morph { geometry, targets, names });
            }
            // How many targets each geometry with a morph has.
            let targets: std::collections::HashMap<u32, usize> =
                out.morphs.morphs.iter().map(|morph| (morph.geometry, morph.names.len())).collect();
            let standings = r.u32()?;
            if standings > models {
                return Err("index holds weights for models it lacks");
            }
            let mut named = std::collections::HashSet::new();
            for _ in 0..standings {
                let model = r.u32()?;
                let held = usize::try_from(model).ok().and_then(|at| out.models.get(at));
                let count = held.and_then(|held| targets.get(&held.geometry)).copied();
                let Some(count) = count.filter(|_| named.insert(model)) else {
                    return Err("weights name a model without a morph, or one that has weights");
                };
                let weights = (0..count).map(|_| r.f32()).collect::<Result<Vec<_>, _>>()?;
                if weights.iter().any(|weight| weight.abs() > fresco_3d::MAX_WEIGHT) {
                    return Err("a weight is out of range");
                }
                out.morphs.standing.push((model, weights));
            }
            for _ in 0..r.count()? {
                let name = r.name("clip name is too long", "clip name is not text")?;
                let morph = r.u32()?;
                if morph >= morphs {
                    return Err("clip names a morph the index lacks");
                }
                out.morphs.clips.push(MorphClip { name, morph, hash: r.hash()? });
            }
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
        // A scene without a skin is written as it always was.
        let skinned =
            !self.skins.is_empty() || !self.clips.is_empty() || self.models.iter().any(|m| m.skin.is_some());
        out.extend_from_slice(&if skinned { FORMAT_SKINS } else { FORMAT }.to_le_bytes());
        for n in [self.geometries.len(), self.textures.len(), self.materials.len(), self.models.len()] {
            out.extend_from_slice(&count(n)?.to_le_bytes());
        }
        let flags = if self.camera.is_some() { FLAG_CAMERA } else { 0 }
            | if self.sun.is_some() { FLAG_SUN } else { 0 }
            | if self.looks.is_empty() { 0 } else { FLAG_LOOKS }
            | if self.finishes.is_empty() { 0 } else { FLAG_FINISHES }
            | if self.finishes.iter().any(Finish::has_alpha) { FLAG_ALPHAS } else { 0 }
            | if self.lights.is_empty() { 0 } else { FLAG_LIGHTS }
            | if self.settings.is_empty() { 0 } else { FLAG_SETTINGS }
            | if self.morphs == Morphs::default() { 0 } else { FLAG_MORPHS };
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
        if skinned {
            out.extend_from_slice(&count(self.skins.len())?.to_le_bytes());
        }
        for skin in &self.skins {
            out.extend_from_slice(&count(skin.joints.len())?.to_le_bytes());
            for joint in &skin.joints {
                let len = u8::try_from(joint.name.len()).map_err(|_| "joint name is too long")?;
                out.push(len);
                out.extend_from_slice(joint.name.as_bytes());
                out.extend_from_slice(&joint.parent.unwrap_or(NONE).to_le_bytes());
                floats(&mut out, &joint.translation);
                floats(&mut out, &joint.rotation);
                floats(&mut out, &joint.scale);
                for row in &joint.inverse_bind {
                    floats(&mut out, row);
                }
            }
        }
        if skinned {
            out.extend_from_slice(&count(self.clips.len())?.to_le_bytes());
        }
        for clip in &self.clips {
            let len = u8::try_from(clip.name.len()).map_err(|_| "clip name is too long")?;
            out.push(len);
            out.extend_from_slice(clip.name.as_bytes());
            out.extend_from_slice(&clip.skin.to_le_bytes());
            out.extend_from_slice(&clip.hash);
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
            if skinned {
                out.extend_from_slice(&m.skin.unwrap_or(NONE).to_le_bytes());
            }
        }
        if !self.looks.is_empty() {
            out.extend_from_slice(&count(self.looks.len())?.to_le_bytes());
            for look in &self.looks {
                out.extend_from_slice(&look.material.to_le_bytes());
                out.extend_from_slice(&look.stage);
                floats(&mut out, &look.own);
            }
        }
        if !self.finishes.is_empty() {
            out.extend_from_slice(&count(self.finishes.len())?.to_le_bytes());
            for finish in &self.finishes {
                out.extend_from_slice(&finish.material.to_le_bytes());
                floats(&mut out, &[finish.metallic, finish.roughness]);
                out.extend_from_slice(&finish.measures.unwrap_or(NONE).to_le_bytes());
                out.extend_from_slice(&finish.normal.unwrap_or(NONE).to_le_bytes());
                floats(&mut out, &[finish.normal_scale]);
                out.extend_from_slice(&finish.occlusion.unwrap_or(NONE).to_le_bytes());
                floats(&mut out, &[finish.occlusion_strength]);
                floats(&mut out, &finish.emissive);
                out.extend_from_slice(&finish.emissive_texture.unwrap_or(NONE).to_le_bytes());
            }
        }
        let alphas = self.finishes.iter().filter(|finish| finish.has_alpha()).count();
        if alphas != 0 {
            out.extend_from_slice(&count(alphas)?.to_le_bytes());
            for finish in self.finishes.iter().filter(|finish| finish.has_alpha()) {
                let (mode, cutoff) = match finish.alpha {
                    Alpha::Opaque => (0u32, 0.0),
                    Alpha::Cut(cutoff) => (1, cutoff),
                    Alpha::Blended => (2, 0.0),
                };
                out.extend_from_slice(&finish.material.to_le_bytes());
                floats(&mut out, &[finish.opacity]);
                out.extend_from_slice(&mode.to_le_bytes());
                floats(&mut out, &[cutoff]);
            }
        }
        if !self.lights.is_empty() {
            out.extend_from_slice(&count(self.lights.len())?.to_le_bytes());
            for light in &self.lights {
                floats(&mut out, &light.position);
                floats(&mut out, &light.power);
                floats(&mut out, &[light.range]);
                out.extend_from_slice(&light.spot.to_le_bytes());
                floats(&mut out, &light.direction);
                floats(&mut out, &light.cone);
                out.extend_from_slice(&light.shadow.to_le_bytes());
            }
        }
        if !self.settings.is_empty() {
            out.extend_from_slice(&count(self.settings.len())?.to_le_bytes());
            for (name, value) in &self.settings {
                out.push(u8::try_from(name.len()).map_err(|_| "setting name is too long")?);
                out.extend_from_slice(name.as_bytes());
                match value {
                    Setting::Number(x) => {
                        out.push(0);
                        out.extend_from_slice(&x.to_le_bytes());
                    }
                    Setting::Flag(x) => out.extend_from_slice(&[1, u8::from(*x)]),
                    Setting::Text(text) => {
                        out.push(2);
                        out.extend_from_slice(&u16::try_from(text.len()).map_err(|_| "a setting's text is too long")?.to_le_bytes());
                        out.extend_from_slice(text.as_bytes());
                    }
                    Setting::Numbers(numbers) => {
                        out.extend_from_slice(&[3, u8::try_from(numbers.len()).map_err(|_| "a setting holds two to four numbers")?]);
                        for x in numbers {
                            out.extend_from_slice(&x.to_le_bytes());
                        }
                    }
                }
            }
        }
        if flags & FLAG_MORPHS != 0 {
            let named = |out: &mut Vec<u8>, name: &str| -> Result<(), &'static str> {
                out.push(u8::try_from(name.len()).map_err(|_| "target name is too long")?);
                out.extend_from_slice(name.as_bytes());
                Ok(())
            };
            out.extend_from_slice(&count(self.morphs.morphs.len())?.to_le_bytes());
            for morph in &self.morphs.morphs {
                out.extend_from_slice(&morph.geometry.to_le_bytes());
                out.extend_from_slice(&morph.targets);
                out.extend_from_slice(&count(morph.names.len())?.to_le_bytes());
                for name in &morph.names {
                    named(&mut out, name)?;
                }
            }
            out.extend_from_slice(&count(self.morphs.standing.len())?.to_le_bytes());
            for (model, weights) in &self.morphs.standing {
                out.extend_from_slice(&model.to_le_bytes());
                floats(&mut out, weights);
            }
            out.extend_from_slice(&count(self.morphs.clips.len())?.to_le_bytes());
            for clip in &self.morphs.clips {
                named(&mut out, &clip.name)?;
                out.extend_from_slice(&clip.morph.to_le_bytes());
                out.extend_from_slice(&clip.hash);
            }
        }
        // Weights carry no count of their own, so one too many would read
        // back as something else.
        if Self::decode(&out)? != *self {
            return Err("index does not read back as it is");
        }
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
            skins: Vec::new(),
            clips: Vec::new(),
            looks: Vec::new(),
            finishes: Vec::new(),
            lights: Vec::new(),
            settings: Vec::new(),
            morphs: Morphs::default(),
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
                    skin: None,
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
                    skin: None,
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
                    skin: None,
                },
            ],
        }
    }

    /// The sample with an arm of two joints, and a model drawn under it.
    #[test]
    fn settings_read_back_in_order_and_none_out_of_order_or_range_is_taken() {
        let of = |settings: Vec<(&str, Setting)>| Index {
            settings: settings.into_iter().map(|(name, value)| (name.to_owned(), value)).collect(),
            ..sample()
        };
        let all = of(vec![
            ("night", Setting::Flag(true)),
            ("push", Setting::Number(-6.5e9)),
            ("start", Setting::Numbers(vec![0.0, 3.0])),
            ("title", Setting::Text("Der Hof \u{fc}ber".into())),
        ]);
        let bytes = all.encode().unwrap();
        assert_eq!(Index::decode(&bytes).unwrap(), all);
        // A scene without them is written as before them.
        let plain = sample().encode().unwrap();
        assert_eq!(plain[28] & 64, 0);
        for cut in plain.len()..bytes.len() {
            assert!(Index::decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let over = [bytes.as_slice(), &[0]].concat();
        assert_eq!(Index::decode(&over).unwrap_err(), "index has bytes left over");
        for (settings, says) in [
            (vec![("b", Setting::Flag(true)), ("a", Setting::Flag(true))], "order"),
            (vec![("a", Setting::Flag(true)), ("a", Setting::Flag(true))], "order"),
            (vec![("", Setting::Flag(true))], "name"),
            (vec![("a", Setting::Number(f64::NAN))], "range"),
            (vec![("a", Setting::Numbers(vec![1.0]))], "two to four"),
            (vec![("a", Setting::Numbers(vec![1.0; 5]))], "two to four"),
            (vec![("a", Setting::Text("x".repeat(MAX_TEXT + 1)))], "too long"),
        ] {
            let why = of(settings).encode().unwrap_err();
            assert!(why.contains(says), "{says}: {why}");
        }
        // One flag, at the end: its byte, its kind, and how many there are.
        let one = of(vec![("a", Setting::Flag(true))]).encode().unwrap();
        for (back, byte, says) in [(1, 2, "0 or 1"), (2, 4, "kind"), (8, 0, "none under"), (8, 2, "cut short")] {
            let mut bad = one.clone();
            let at = bad.len() - back;
            bad[at] = byte;
            assert!(Index::decode(&bad).unwrap_err().contains(says), "{says}");
        }
    }

    #[test]
    fn morphs_read_back_as_written_and_none_that_does_not_fit_is_taken() {
        let mut index = sample();
        let plain = index.encode().unwrap();
        index.morphs = Morphs {
            morphs: vec![Morph { geometry: 1, targets: [7; 32], names: vec!["smile".into(), String::new()] }],
            standing: vec![(2, vec![0.25, -1.0])],
            clips: vec![MorphClip { name: "blink".into(), morph: 0, hash: [8; 32] }],
        };
        let bytes = index.encode().unwrap();
        assert_eq!(Index::decode(&bytes).unwrap(), index);
        assert_eq!(index.morph_of(1), Some((0, &index.morphs.morphs[0])));
        assert_eq!(index.morph_of(0), None);
        assert_eq!(bytes.len(), plain.len() + 4 + 40 + 6 + 1 + 4 + 12 + 4 + 6 + 4 + 32);
        for len in plain.len()..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut unflagged = bytes.clone();
        unflagged[28] &= !128;
        assert_eq!(Index::decode(&unflagged), Err("index has bytes left over"));

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = index.clone();
            change(&mut index);
            index.encode().unwrap_err()
        };
        const NAMES: &str = "a morph names a geometry the index lacks, or one that has a morph";
        assert_eq!(refused(&|i| i.morphs.morphs[0].geometry = 2), NAMES);
        assert_eq!(refused(&|i| i.morphs.morphs.push(i.morphs.morphs[0].clone())), NAMES);
        assert_eq!(refused(&|i| i.morphs.morphs.clear()), "index holds morphs for geometries it lacks");
        assert_eq!(refused(&|i| i.morphs.morphs[0].names.clear()), "a morph holds from 1 to 128 targets");
        assert_eq!(refused(&|i| i.morphs.morphs[0].names = vec![String::new(); 129]), "a morph holds from 1 to 128 targets");
        assert_eq!(refused(&|i| i.morphs.morphs[0].names[0] = "n".repeat(65)), "target name is too long");
        const WEIGHTS: &str = "weights name a model without a morph, or one that has weights";
        assert_eq!(refused(&|i| i.morphs.standing[0].0 = 0), WEIGHTS);
        assert_eq!(refused(&|i| i.morphs.standing[0].0 = 3), WEIGHTS);
        assert_eq!(refused(&|i| i.morphs.standing.push(i.morphs.standing[0].clone())), WEIGHTS);
        assert_eq!(refused(&|i| i.morphs.standing[0].1[0] = 16.5), "a weight is out of range");
        assert_eq!(refused(&|i| i.morphs.standing[0].1[0] = f32::NAN), "index holds a number out of range");
        refused(&|i| i.morphs.standing[0].1.push(0.0));
        refused(&|i| i.morphs.standing[0].1.truncate(1));
        assert_eq!(refused(&|i| i.morphs.clips[0].morph = 1), "clip names a morph the index lacks");
        assert_eq!(refused(&|i| i.morphs.clips[0].name = "n".repeat(65)), "clip name is too long");
    }

    fn skinned() -> Index {
        let mut index = sample();
        let joint = |name: &str, parent| Joint {
            name: name.into(),
            parent,
            translation: [0., 1., 0.],
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
            inverse_bind: [[1., 0., 0., 0.], [0., 1., 0., -1.], [0., 0., 1., 0.]],
        };
        index.skins.push(Skin { joints: vec![joint("upper", None), joint("lower", Some(0))] });
        index.clips.push(ClipRef { name: "wave".into(), skin: 0, hash: [9; 32] });
        index.models[2].skin = Some(0);
        index
    }

    #[test]
    fn a_scene_with_a_skin_reads_back_and_one_without_is_written_as_before() {
        let index = skinned();
        let bytes = index.encode().unwrap();
        assert_eq!(bytes[8], 2);
        assert_eq!(Index::decode(&bytes).unwrap(), index);
        for len in 0..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        assert_eq!(sample().encode().unwrap()[8], 1);

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = skinned();
            change(&mut index);
            index.encode().unwrap_err()
        };
        assert_eq!(refused(&|i| i.models[2].skin = Some(1)), "model names a skin the index lacks");
        assert_eq!(refused(&|i| i.models[1].skin = Some(0)), "a model under a skin has no body");
        assert_eq!(refused(&|i| i.skins[0].joints[1].parent = Some(1)), "a joint's parent comes before it");
        assert_eq!(refused(&|i| i.skins[0].joints[0].parent = Some(0)), "a joint's parent comes before it");
        assert_eq!(refused(&|i| i.skins[0].joints.clear()), "a skin holds from 1 to 256 joints");
        assert_eq!(
            refused(&|i| {
                let joint = i.skins[0].joints[0].clone();
                i.skins[0].joints = vec![joint; 257];
            }),
            "a skin holds from 1 to 256 joints"
        );
        assert_eq!(refused(&|i| i.skins[0].joints[0].rotation = [0.; 4]), "joint placement is out of range");
        assert_eq!(refused(&|i| i.skins[0].joints[1].inverse_bind[2][3] = f32::INFINITY), "index holds a number out of range");
        assert_eq!(refused(&|i| i.skins[0].joints[0].name = "n".repeat(65)), "joint name is too long");
        assert_eq!(refused(&|i| i.clips[0].skin = 1), "clip names a skin the index lacks");
        assert_eq!(refused(&|i| i.clips[0].name = "n".repeat(65)), "clip name is too long");
        assert_eq!(
            refused(&|i| {
                i.skins.clear();
                i.models[2].skin = None;
            }),
            "clip names a skin the index lacks"
        );

        // A count of skins far above what the bytes could hold allocates
        // nothing: the skins begin after the materials.
        let at = 8 + 4 + 20 + 12 + 36 + 24 + 2 * 32 + 32 + 2 * 16;
        assert_eq!(bytes[at..at + 4], 1u32.to_le_bytes());
        let mut greedy = bytes.clone();
        greedy[at..at + 4].copy_from_slice(&MAX_SKINS.to_le_bytes());
        assert_eq!(Index::decode(&greedy), Err("index holds too many skins"));
    }

    #[test]
    fn a_look_is_kept_for_a_material_the_index_has_once_and_never_under_a_skin() {
        let look = Look { material: 1, stage: [7; 32], own: std::array::from_fn(|i| i as f32) };
        let mut index = sample();
        let plain = index.encode().unwrap();
        index.looks.push(look);
        let bytes = index.encode().unwrap();
        assert_eq!(Index::decode(&bytes).unwrap(), index);
        // The look is all that was added, at the end, under its flag.
        assert_eq!(bytes.len(), plain.len() + 4 + 4 + 32 + 64);
        for len in plain.len()..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut unflagged = bytes.clone();
        unflagged[28] &= !4;
        assert_eq!(Index::decode(&unflagged), Err("index has bytes left over"));
        let mut flagged = plain.clone();
        flagged[28] |= 4;
        assert_eq!(Index::decode(&flagged), Err("index is cut short"));

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = sample();
            index.looks.push(look);
            change(&mut index);
            index.encode().unwrap_err()
        };
        const LACKS: &str = "a look names a material the index lacks, or one that has a look";
        assert_eq!(refused(&|i| i.looks[0].material = 2), LACKS);
        assert_eq!(refused(&|i| i.looks.push(Look { stage: [8; 32], ..i.looks[0] })), LACKS);
        assert_eq!(refused(&|i| i.looks[0].own[15] = f32::INFINITY), "index holds a number out of range");
        assert_eq!(
            refused(&|i| {
                i.looks.push(Look { material: 0, ..i.looks[0] });
                i.looks.push(Look { material: 1, ..i.looks[0] });
            }),
            "index holds looks for materials it lacks"
        );
    }

    #[test]
    fn a_finish_is_kept_for_a_material_once_with_textures_the_index_has_and_numbers_in_range() {
        let finish = Finish {
            material: 0,
            metallic: 1.0,
            roughness: 0.35,
            measures: Some(0),
            normal: Some(0),
            normal_scale: -0.5,
            occlusion: None,
            occlusion_strength: 0.75,
            emissive: [2.0, 0.5, 0.0],
            emissive_texture: Some(0),
            opacity: 1.0,
            alpha: Alpha::Opaque,
        };
        let look = Look { material: 1, stage: [7; 32], own: [0.0; 16] };
        let mut index = sample();
        index.looks.push(look);
        let plain = index.encode().unwrap();
        index.finishes.push(finish);
        let bytes = index.encode().unwrap();
        assert_eq!(Index::decode(&bytes).unwrap(), index);
        // The finish is all that was added, at the end, under its flag.
        assert_eq!(bytes.len(), plain.len() + 4 + 48);
        // Its alpha, where it says anything of it, is sixteen bytes more
        // under a flag of its own, and comes back as written.
        for (opacity, alpha) in [(0.5, Alpha::Blended), (1.0, Alpha::Cut(0.25)), (0.75, Alpha::Opaque)] {
            let mut sheer = index.clone();
            sheer.finishes[0].opacity = opacity;
            sheer.finishes[0].alpha = alpha;
            let with = sheer.encode().unwrap();
            assert_eq!(with.len(), bytes.len() + 4 + 16);
            assert_eq!(Index::decode(&with).unwrap(), sheer);
            for len in bytes.len()..with.len() {
                assert!(Index::decode(&with[..len]).is_err(), "{len} bytes of an alpha were read");
            }
        }
        let alpha_refused = |change: &dyn Fn(&mut Index)| {
            let mut other = index.clone();
            other.finishes[0].opacity = 0.5;
            other.finishes[0].alpha = Alpha::Cut(0.5);
            change(&mut other);
            other.encode().unwrap_err()
        };
        assert_eq!(alpha_refused(&|i| i.finishes[0].opacity = 1.5), "a finish is out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].opacity = f32::NAN), "index holds a number out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].alpha = Alpha::Cut(-0.5)), "a finish is out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].alpha = Alpha::Cut(1.5)), "a finish is out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].opacity = -0.0001), "a finish is out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].alpha = Alpha::Cut(f32::NAN)), "index holds a number out of range");
        assert_eq!(alpha_refused(&|i| i.finishes[0].opacity = f32::INFINITY), "index holds a number out of range");
        // The same of bytes no writer of ours made: the alpha's four
        // numbers are the index's last sixteen bytes.
        let good = {
            let mut sheer = index.clone();
            sheer.finishes[0].opacity = 0.5;
            sheer.finishes[0].alpha = Alpha::Cut(0.5);
            sheer.encode().unwrap()
        };
        let patched = |at: usize, word: [u8; 4]| {
            let mut bytes = good.clone();
            let from = bytes.len() - 16 + at;
            bytes[from..from + 4].copy_from_slice(&word);
            Index::decode(&bytes).unwrap_err()
        };
        assert_eq!(patched(4, 2.0f32.to_le_bytes()), "a finish is out of range");
        assert_eq!(patched(4, f32::NAN.to_le_bytes()), "index holds a number out of range");
        assert_eq!(patched(12, (-1.0f32).to_le_bytes()), "a finish is out of range");
        assert_eq!(patched(12, f32::INFINITY.to_le_bytes()), "index holds a number out of range");
        assert_eq!(patched(8, 3u32.to_le_bytes()), "a finish is out of range");
        assert_eq!(patched(0, 99u32.to_le_bytes()), "an alpha names a material with no finish");
        for len in plain.len()..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut unflagged = bytes.clone();
        unflagged[28] &= !8;
        assert_eq!(Index::decode(&unflagged), Err("index has bytes left over"));
        let mut flagged = plain.clone();
        flagged[28] |= 8;
        assert_eq!(Index::decode(&flagged), Err("index is cut short"));

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = sample();
            index.looks.push(look);
            index.finishes.push(finish);
            change(&mut index);
            index.encode().unwrap_err()
        };
        const LACKS: &str = "a finish names a material the index lacks, or one that has a finish or a look";
        assert_eq!(refused(&|i| i.finishes[0].material = 2), LACKS);
        assert_eq!(refused(&|i| i.finishes[0].material = 1), LACKS);
        assert_eq!(refused(&|i| i.finishes.push(i.finishes[0])), LACKS);
        const TEXTURE: &str = "a finish names a texture the index lacks";
        assert_eq!(refused(&|i| i.finishes[0].measures = Some(1)), TEXTURE);
        assert_eq!(refused(&|i| i.finishes[0].normal = Some(7)), TEXTURE);
        assert_eq!(refused(&|i| i.finishes[0].occlusion = Some(1)), TEXTURE);
        assert_eq!(refused(&|i| i.finishes[0].emissive_texture = Some(NONE - 1)), TEXTURE);
        const RANGE: &str = "a finish is out of range";
        assert_eq!(refused(&|i| i.finishes[0].metallic = 1.5), RANGE);
        assert_eq!(refused(&|i| i.finishes[0].roughness = -0.1), RANGE);
        assert_eq!(refused(&|i| i.finishes[0].normal_scale = 16.5), RANGE);
        assert_eq!(refused(&|i| i.finishes[0].occlusion_strength = 2.0), RANGE);
        assert_eq!(refused(&|i| i.finishes[0].emissive[1] = -1.0), RANGE);
        assert_eq!(refused(&|i| i.finishes[0].emissive[0] = f32::NAN), "index holds a number out of range");
        assert_eq!(
            refused(&|i| {
                i.finishes.push(Finish { material: 1, ..i.finishes[0] });
                i.finishes.push(Finish { material: 0, ..i.finishes[0] });
            }),
            "index holds finishes for materials it lacks"
        );
    }

    #[test]
    fn an_indexs_lights_read_back_as_written_and_none_out_of_range_is_taken() {
        use fresco_3d::LightParams;
        let point = LightParams {
            position: [1.0, 2.0, 3.0],
            power: [40.0, 30.0, 20.0],
            range: 8.0,
            spot: 0,
            direction: [0.0; 3],
            cone: [0.0; 2],
            shadow: 0,
        };
        let spot = LightParams { spot: 1, direction: [0.0, -1.0, 0.0], cone: [0.2, 0.5], ..point.clone() };
        let plain = sample().encode().unwrap();
        let mut index = sample();
        index.lights = vec![point.clone(), spot.clone()];
        let bytes = index.encode().unwrap();
        assert_eq!(bytes.len(), plain.len() + 4 + 2 * LIGHT_BYTES);
        assert_eq!(Index::decode(&bytes).unwrap(), index);

        // Each number of the second light, changed in the file itself.
        let second = plain.len() + 4 + LIGHT_BYTES;
        let patched = |at: usize, value: [u8; 4]| {
            let mut bytes = bytes.clone();
            bytes[second + at..second + at + 4].copy_from_slice(&value);
            Index::decode(&bytes).unwrap_err()
        };
        const RANGE: &str = "a light is out of range";
        const NUMBER: &str = "index holds a number out of range";
        assert_eq!(patched(0, 2e6f32.to_le_bytes()), NUMBER);
        assert_eq!(patched(12, (-1.0f32).to_le_bytes()), RANGE);
        assert_eq!(patched(16, 2e9f32.to_le_bytes()), NUMBER);
        assert_eq!(patched(24, 0.0f32.to_le_bytes()), RANGE);
        assert_eq!(patched(24, 2e4f32.to_le_bytes()), RANGE);
        assert_eq!(patched(28, 2u32.to_le_bytes()), RANGE);
        // A spot's direction is at length one in a file; a point light has none.
        assert_eq!(patched(36, (-2.0f32).to_le_bytes()), RANGE);
        assert_eq!(patched(28, 0u32.to_le_bytes()), RANGE);
        assert_eq!(patched(44, 0.6f32.to_le_bytes()), RANGE);
        assert_eq!(patched(48, 1.6f32.to_le_bytes()), RANGE);
        assert_eq!(patched(48, 0.0f32.to_le_bytes()), RANGE);
        // Only 0 and 1 say whether it casts shadows, and a spot that
        // does is no wider than its map.
        assert_eq!(patched(52, 2u32.to_le_bytes()), RANGE);
        let mut wide = bytes.clone();
        wide[second + 44..second + 52].copy_from_slice(&[1.25f32.to_le_bytes(), 1.3f32.to_le_bytes()].concat());
        assert_eq!(Index::decode(&wide).unwrap().lights[1].cone, [1.25, 1.3]);
        wide[second + 52] = 1;
        assert_eq!(Index::decode(&wide), Err(RANGE));
        assert_eq!(patched(24, f32::NAN.to_le_bytes()), NUMBER);

        // The count is held to a scene's and to the bytes that follow it.
        let counted = |count: u32| {
            let mut bytes = bytes.clone();
            bytes[plain.len()..plain.len() + 4].copy_from_slice(&count.to_le_bytes());
            Index::decode(&bytes).unwrap_err()
        };
        const COUNT: &str = "index holds more lights than a scene, or none under their flag";
        assert_eq!(counted(0), COUNT);
        assert_eq!(counted(3), COUNT);
        assert_eq!(counted(u32::MAX), COUNT);
        assert_eq!(counted(1), "index has bytes left over");
        for len in plain.len()..bytes.len() {
            assert!(Index::decode(&bytes[..len]).is_err(), "cut at {len}");
        }
        let mut unflagged = bytes.clone();
        unflagged[28] &= !32;
        assert_eq!(Index::decode(&unflagged), Err("index has bytes left over"));

        let refused = |change: &dyn Fn(&mut Index)| {
            let mut index = sample();
            index.lights = vec![point.clone(), spot.clone()];
            change(&mut index);
            index.encode().unwrap_err()
        };
        assert_eq!(refused(&|i| i.lights[0].range = -1.0), RANGE);
        assert_eq!(refused(&|i| i.lights[1].direction = [0.0, -3.0, 0.0]), RANGE);
        assert_eq!(refused(&|i| i.lights = vec![point.clone(); fresco_3d::MAX_LIGHTS + 1]), COUNT);
        // Four spots cast shadows and no fifth; a point light none.
        let casting = LightParams { shadow: 1, ..spot.clone() };
        let mut four = sample();
        four.lights = vec![casting.clone(); fresco_3d::MAX_SHADOWED];
        four.lights.push(spot.clone());
        assert_eq!(Index::decode(&four.encode().unwrap()).unwrap(), four);
        four.lights.push(casting);
        assert_eq!(four.encode(), Err("index holds more spots that cast shadows than a scene"));
        assert_eq!(refused(&|i| i.lights[0].shadow = 1), RANGE);
        let mut full = sample();
        full.lights = vec![spot.clone(); fresco_3d::MAX_LIGHTS];
        assert_eq!(Index::decode(&full.encode().unwrap()).unwrap().lights.len(), fresco_3d::MAX_LIGHTS);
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
        other[8] = 3;
        assert_eq!(Index::decode(&other), Err("scene index format is not known"));
    }
}
