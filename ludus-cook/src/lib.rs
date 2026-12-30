//! The Ludus cooker (docs/spec/ludus.md §4.4). It runs where a game is
//! built, reads a glTF scene and its images, and writes:
//!
//! - `assets/<sha-256 in hex>`: one cooked blob per distinct geometry and
//!   texture, in the formats the scene worker loads (`LUDUSGEO`, `LUDUSTEX`);
//! - `assets/<sha-256 in hex>` too for the morph targets of a mesh
//!   (`LUDUSMOR`), and for each animation of a cooked skin or of a mesh's
//!   targets: a clip the game reads (`ludus_scene::clip`, `LUDUSCLP`);
//! - `scene.ludus`: the scene index a game reads (`ludus_scene::index`).
//!
//! The same input gives the same bytes. What a scene holds that Ludus does
//! not draw yet is named in the report and never guessed at; what cannot be
//! cooked faithfully (a sheared placement, a texture too large) is refused.
//!
//! Conventions are glTF's: right-handed, +y up, metres, counter-clockwise
//! fronts, UV (0,0) at the top left. A directional light's lux become
//! irradiance at 683 lumens a watt.

mod art;
pub use art::{art, Art, Node, Size};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use fresco_3d::{
    cook_skinned_geometry, cook_targets, cook_texture, Target, MAX_GEOMETRY_TRIANGLES, MAX_TARGETS, MAX_TEXTURE_SIDE, MAX_WEIGHT,
};
use glam::{Mat4, Quat, Vec3};
use gltf::khr_lights_punctual::Kind;
use ludus_level::{Change, Level, Piece, Surface, Surfaces, SURFACES};
use ludus_scene::clip::{self, Clip, Track};
use ludus_scene::index::{
    Body, Camera, ClipRef, Finish, Index, Joint, Look, Material, Model, Morph, MorphClip, Morphs, Setting, Shape, Skin, Sun,
    MAX_JOINTS, MAX_NAME,
};

/// The largest scene file, buffer or image the cooker will read.
const MAX_INPUT_BYTES: u64 = 1 << 30;
const LUMENS_PER_WATT: f32 = 683.0;
/// What a light with no range of its own gives a surface facing it where
/// its reach is made to end, in watts a square metre.
const LIGHT_FLOOR: f32 = 0.002;
const MAX_DEPTH: usize = 64;

#[derive(Debug)]
pub struct Error(String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
fn refuse<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error(why.into()))
}
type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Options {
    /// What a ray that leaves the scene sees. glTF has no word for it.
    pub environment: [f32; 3],
    /// The GLSL compiler a surface stage is built with: `glslangValidator`
    /// by name or by path. Run only for a scene with a stage.
    pub glslang: PathBuf,
    /// The folder a level's files are named from: without one, the folder
    /// the level is in.
    pub beside: Option<PathBuf>,
}
impl Default for Options {
    fn default() -> Self {
        Self { environment: [0.25, 0.3, 0.4], glslang: "glslangValidator".into(), beside: None }
    }
}

/// The system's fragment stage, which a title's surface function is
/// compiled into. A worker whose own differs in what a stage may touch
/// refuses the result by its interface number.
const SYSTEM_STAGE: &str = include_str!("../../ludus-render/shaders/scene.frag");
/// The longest surface function, in bytes of GLSL.
const MAX_SURFACE_SOURCE: usize = 64 * 1024;

/// What a cook made.
#[derive(Debug)]
pub struct Report {
    pub index: Index,
    pub geometry_bytes: u64,
    pub texture_bytes: u64,
    pub clip_bytes: u64,
    /// The stages of the title's own, cooked.
    pub stages: u32,
    pub stage_bytes: u64,
    /// Things the scene holds that were left out, one line each, in order.
    pub notes: Vec<String>,
}

/// What a mesh's `extras` say of its morph targets.
#[derive(serde::Deserialize)]
struct MeshExtras {
    #[serde(default, rename = "targetNames")]
    target_names: Vec<String>,
}

/// `{"ludus": {"body": "fixed" | "dynamic", "shape": "box" | "ball"}}` in a
/// node's `extras` gives its mesh a body, the two together; and
/// `{"ludus": {"shadow": true}}` makes its spot light cast shadows.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Extras {
    ludus: Option<NodeExtras>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeExtras {
    body: Option<String>,
    shape: Option<String>,
    shadow: Option<bool>,
}
struct Physics {
    body: String,
    shape: String,
}
impl Physics {
    fn of(body: &str, shape: ludus_level::Shape) -> Self {
        let shape = match shape {
            ludus_level::Shape::Box => "box",
            ludus_level::Shape::Ball => "ball",
        };
        Self { body: body.to_owned(), shape: shape.to_owned() }
    }
}

/// `{"ludus": {"stage": "toon.surface.glsl", "own": [3, 1.2]}}` in a
/// material's `extras`: the material is drawn by the surface function in
/// that file, beside the scene, which reads `own` (at most sixteen
/// numbers; the rest are zero).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MaterialExtras {
    ludus: Option<Staged>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    stage: String,
    #[serde(default)]
    own: Vec<f32>,
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).map_err(|e| Error(format!("{}: {e}", path.display())))?;
    if meta.len() > MAX_INPUT_BYTES {
        return refuse(format!("{}: too large", path.display()));
    }
    fs::read(path).map_err(|e| Error(format!("{}: {e}", path.display())))
}

/// The bytes a glTF URI names: a `data:` URI's payload, or a file beside the
/// scene. A path that climbs out of the scene's directory is refused.
fn resolve(base: &Path, uri: &str) -> Result<Vec<u8>> {
    if let Some(data) = uri.strip_prefix("data:") {
        let Some((_, payload)) = data.split_once(";base64,") else {
            return refuse("a data URI is not base64");
        };
        return base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|_| Error("a data URI is not base64".into()));
    }
    if uri.contains(':') || uri.contains('%') {
        return refuse(format!("{uri}: only data URIs and plain relative paths are read"));
    }
    let relative = Path::new(uri);
    if !relative.components().all(|c| matches!(c, Component::Normal(_))) {
        return refuse(format!("{uri}: a path must stay inside the scene's directory"));
    }
    read(&base.join(relative))
}

/// A glTF file being cooked from.
struct File {
    buffers: Vec<Vec<u8>>,
    base: PathBuf,
    /// glTF image index to texture index, so an image is decoded once.
    images: BTreeMap<usize, u32>,
    /// glTF material index (or none), and what a piece changes of it, to
    /// material index.
    materials: BTreeMap<Option<usize>, Vec<(Change, u32)>>,
    /// A primitive, by its mesh, its place there and the skin it is under,
    /// to what it was cooked to.
    meshes: BTreeMap<(usize, usize, Option<usize>), Cooked>,
    /// Each glTF node's parent, and its placement relative to it.
    parents: Vec<Option<usize>>,
    locals: Vec<Mat4>,
}

/// What a primitive was cooked to.
#[derive(Clone, Copy)]
struct Cooked {
    geometry: u32,
    /// The box around its positions, no target added.
    bounds: [Vec3; 2],
    /// Its targets' place among the index's morphs.
    morph: Option<u32>,
}

/// The targets of a geometry: their cooked hash and their names.
type Named = ([u8; 32], Vec<String>);

/// The piece of a level being cooked. A plain scene is cooked without one.
struct Placing<'a> {
    piece: &'a Piece,
    /// The node it names; none for a file's whole scene.
    top: Option<usize>,
    /// The materials whose change was used.
    changed: BTreeSet<&'a str>,
}

struct Cook<'a> {
    out: &'a Path,
    file: File,
    /// What the nodes being cooked stand in.
    place: Mat4,
    placing: Option<Placing<'a>>,
    index: Index,
    /// Hash to its place in the index, so identical content is stored once.
    /// A geometry with targets is another than the same without.
    geometries: BTreeMap<([u8; 32], Option<Named>), u32>,
    textures: BTreeMap<[u8; 32], u32>,
    /// A surface function's file to its cooked stage's hash.
    stages: BTreeMap<PathBuf, [u8; 32]>,
    stage_bytes: u64,
    glslang: &'a Path,
    /// glTF skin index to skin index, and for each joint of the glTF skin
    /// its number in the cooked one.
    skins: BTreeMap<usize, (u32, Vec<u8>)>,
    /// For a glTF node that is a joint of a cooked skin: each such skin,
    /// the joint's number in it, and the placement of the nodes folded
    /// into the joint from above.
    joints: BTreeMap<usize, Vec<(u32, u8, Mat4)>>,
    /// For a glTF node whose mesh has targets: the morph of each of its
    /// primitives.
    morphs: BTreeMap<usize, Vec<u32>>,
    clip_bytes: u64,
    geometry_bytes: u64,
    texture_bytes: u64,
    notes: Vec<String>,
    /// The materials of a level's pieces, a piece's one after another.
    surfaces: Surfaces,
}

/// One vertex's skin as it is cooked: four joints of the cooked skin and
/// weights that sum to 255, the largest first. `joints` gives each glTF
/// joint's cooked number.
fn held_by(held: [u16; 4], weights: [f32; 4], joints: &[u8]) -> Result<[u8; 8], &'static str> {
    if weights.iter().any(|w| !w.is_finite() || *w < 0.0) {
        return Err("a joint's weight is not a share");
    }
    let total: f32 = weights.iter().sum();
    if !(total > 1e-6 && total.is_finite()) {
        return Err("a vertex is held by no joint");
    }
    // Whole 255ths, rounded down; what is left over goes one each to the
    // largest remainders, so the bytes sum to 255 exactly.
    let exact = weights.map(|w| w / total * 255.0);
    let mut bytes = exact.map(|x| x.floor().clamp(0.0, 255.0) as u8);
    let mut order = [0usize, 1, 2, 3];
    order.sort_by(|a, b| (exact[*b] - exact[*b].floor()).total_cmp(&(exact[*a] - exact[*a].floor())).then(a.cmp(b)));
    let mut short = 255u32.saturating_sub(bytes.iter().map(|b| u32::from(*b)).sum());
    for at in order.iter().cycle().take(8) {
        if short == 0 {
            break;
        }
        bytes[*at] = bytes[*at].saturating_add(1);
        short -= 1;
    }
    if bytes.iter().map(|b| u32::from(*b)).sum::<u32>() != 255 {
        return Err("a vertex's weights do not sum");
    }
    let mut pairs = [(0u8, 0u8); 4];
    for (slot, (joint, weight)) in pairs.iter_mut().zip(held.iter().zip(bytes)) {
        // A joint without a weight is not named: joint 0 stands in.
        *slot = match weight {
            0 => (0, 0),
            weight => (*joints.get(usize::from(*joint)).ok_or("a vertex names a joint its skin lacks")?, weight),
        };
    }
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok([pairs[0].0, pairs[1].0, pairs[2].0, pairs[3].0, pairs[0].1, pairs[1].1, pairs[2].1, pairs[3].1])
}

/// How often a cubic-spline channel is sampled, a second.
const RESAMPLE_RATE: u32 = 60;

/// A cubic-spline channel (glTF: for each key an in-tangent, a value and
/// an out-tangent, `width` numbers each) as keys every 60th of a second
/// from its first key to its last, both included. `None` if that is more
/// keys than a track holds.
fn resample(times: &[f32], values: &[f32], width: usize) -> Option<(Vec<f32>, Vec<f32>)> {
    let (first, last) = (*times.first()?, *times.last()?);
    let steps = ((last - first) * RESAMPLE_RATE as f32).ceil();
    if !(steps >= 0.0 && steps < clip::MAX_KEYS as f32) {
        return None;
    }
    let steps = steps as usize;
    let part = |key: usize, which: usize| values.get((key * 3 + which) * width..(key * 3 + which + 1) * width);
    let (mut out_times, mut out) = (Vec::with_capacity(steps + 1), Vec::with_capacity((steps + 1) * width));
    for step in 0..=steps {
        let time = if step == steps { last } else { first + step as f32 / RESAMPLE_RATE as f32 };
        // The last sample before the end may fall on it.
        if out_times.last().is_some_and(|before| *before >= time) {
            continue;
        }
        let next = times.partition_point(|t| *t <= time).clamp(1, times.len().max(2) - 1);
        let (a, b) = (next - 1, next.min(times.len() - 1));
        let span = times[b] - times[a];
        let s = if span > 0.0 { ((time - times[a]) / span).clamp(0.0, 1.0) } else { 0.0 };
        let (s2, s3) = (s * s, s * s * s);
        let (v0, out0, in1, v1) = (part(a, 1)?, part(a, 2)?, part(b, 0)?, part(b, 1)?);
        for i in 0..width {
            out.push(
                (2.0 * s3 - 3.0 * s2 + 1.0) * v0[i]
                    + (s3 - 2.0 * s2 + s) * span * out0[i]
                    + (-2.0 * s3 + 3.0 * s2) * v1[i]
                    + (s3 - s2) * span * in1[i],
            );
        }
        out_times.push(time);
    }
    Some((out_times, out))
}

fn entry(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error("the scene holds too many entries".into()))
}

impl Cook<'_> {
    fn note(&mut self, line: String) {
        if !self.notes.contains(&line) {
            self.notes.push(line);
        }
    }

    fn store(&self, blob: &[u8]) -> Result<[u8; 32]> {
        let hash = aqueduct::cas::hash(blob);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let path = self.out.join("assets").join(name);
        fs::write(&path, blob).map_err(|e| Error(format!("{}: {e}", path.display())))?;
        Ok(hash)
    }

    fn texture(&mut self, texture: &gltf::Texture<'_>) -> Result<u32> {
        use gltf::texture::WrappingMode::Repeat;
        let sampler = texture.sampler();
        if sampler.wrap_s() != Repeat || sampler.wrap_t() != Repeat {
            self.note("a texture asks not to repeat; Ludus repeats every texture".into());
        }
        let image = texture.source();
        if let Some(known) = self.file.images.get(&image.index()) {
            return Ok(*known);
        }
        let encoded = match image.source() {
            gltf::image::Source::Uri { uri, .. } => resolve(&self.file.base, uri)?,
            gltf::image::Source::View { view, .. } => {
                let buffer = self.file.buffers.get(view.buffer().index());
                let end = view.offset().checked_add(view.length());
                match (buffer, end) {
                    (Some(buffer), Some(end)) => buffer
                        .get(view.offset()..end)
                        .ok_or(Error("an image lies outside its buffer".into()))?
                        .to_vec(),
                    _ => return refuse("an image lies outside its buffer"),
                }
            }
        };
        let which = image.name().map_or(format!("image {}", image.index()), str::to_owned);
        let mut reader = image::ImageReader::new(std::io::Cursor::new(encoded))
            .with_guessed_format()
            .map_err(|e| Error(format!("{which}: {e}")))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_TEXTURE_SIDE);
        limits.max_image_height = Some(MAX_TEXTURE_SIDE);
        reader.limits(limits);
        let decoded = reader
            .decode()
            .map_err(|e| Error(format!("{which}: {e} (a side may be at most {MAX_TEXTURE_SIDE})")))?
            .into_rgba8();
        let blob = cook_texture(decoded.width(), decoded.height(), decoded.as_raw())
            .map_err(|e| Error(format!("{which}: {e}")))?;
        let hash = self.store(&blob)?;
        let at = match self.textures.get(&hash) {
            Some(at) => *at,
            None => {
                let at = entry(self.index.textures.len())?;
                self.index.textures.push(hash);
                self.textures.insert(hash, at);
                self.texture_bytes += blob.len() as u64;
                at
            }
        };
        self.file.images.insert(image.index(), at);
        Ok(at)
    }

    /// Compile the surface function in `file` into the system's fragment
    /// stage, and keep the result if a worker would admit it. Returns its
    /// hash.
    fn stage(&mut self, which: &str, file: &str) -> Result<[u8; 32]> {
        let path = self.file.base.join(file);
        if let Some(known) = self.stages.get(&path) {
            return Ok(*known);
        }
        let surface = resolve(&self.file.base, file)?;
        if surface.len() > MAX_SURFACE_SOURCE {
            return refuse(format!("{which}: {file}: a surface function may be at most {MAX_SURFACE_SOURCE} bytes"));
        }
        let surface = String::from_utf8(surface).map_err(|_| Error(format!("{which}: {file}: not text")))?;
        // In the cook's own directory, which nothing else writes.
        let work = self.out.join("stage.tmp");
        fs::create_dir(&work).map_err(|e| Error(format!("{}: {e}", work.display())))?;
        let built = (|| {
            let (source, module) = (work.join("stage.frag"), work.join("stage.spv"));
            // What the compiler says of the title's lines, it says by their
            // own numbers.
            fs::write(&source, format!("{SYSTEM_STAGE}\n#line 1\n{surface}"))
                .map_err(|e| Error(format!("{}: {e}", source.display())))?;
            let ran = std::process::Command::new(&self.glslang)
                .args(["--quiet", "-V", "--target-env", "vulkan1.0", "-DSURFACE", "-o"])
                .arg(&module)
                .arg(&source)
                .output()
                .map_err(|e| Error(format!("{which}: {file}: {}: {e}", self.glslang.display())))?;
            if !ran.status.success() {
                let said = String::from_utf8_lossy(&ran.stdout).into_owned() + &String::from_utf8_lossy(&ran.stderr);
                return refuse(format!("{which}: {file}: it does not compile:\n{}", said.trim_end()));
            }
            read(&module)
        })();
        fs::remove_dir_all(&work).map_err(|e| Error(format!("{}: {e}", work.display())))?;
        let built = built?;
        // The worker's own check: what it would refuse is refused here,
        // where the title's author reads why.
        if let Err(why) = fresco_3d::admit_stage(&built) {
            return refuse(format!("{which}: {file}: no worker would run it: {why}"));
        }
        let hash = self.store(&built)?;
        if !self.stages.values().any(|known| *known == hash) {
            self.stage_bytes += built.len() as u64;
        }
        self.stages.insert(path, hash);
        Ok(hash)
    }

    fn material(&mut self, material: &gltf::Material<'_>) -> Result<u32> {
        let change = match (&mut self.placing, material.name()) {
            (Some(placing), Some(name)) => match placing.piece.materials.get_key_value(name) {
                Some((name, change)) => {
                    placing.changed.insert(name);
                    change.clone()
                }
                None => Change::default(),
            },
            _ => Change::default(),
        };
        let known = self.file.materials.get(&material.index()).and_then(|made| made.iter().find(|(with, _)| *with == change));
        if let Some(at) = known.map(|(_, at)| *at) {
            self.surface(material, at);
            return Ok(at);
        }
        let which = material.name().map_or("a material".to_owned(), |n| format!("material {n}"));
        let pbr = material.pbr_metallic_roughness();
        let [r, g, b, a] = pbr.base_color_factor();
        let [r, g, b] = change.colour.unwrap_or([r, g, b]);
        let a = match change.opacity {
            Some(_) if material.alpha_mode() == gltf::material::AlphaMode::Opaque => {
                return refuse(format!("{which}: it is opaque in its file, so its opacity cannot be changed"));
            }
            Some(opacity) => opacity,
            None => a,
        };
        let texture = match pbr.base_color_texture() {
            Some(info) if info.tex_coord() != 0 => {
                return refuse(format!("{which}: its texture uses a second UV set, which is not cooked"));
            }
            Some(info) => Some(self.texture(&info.texture())?),
            None => None,
        };
        // The finish, by glTF's own defaults where the file says nothing
        // (all metal, all rough). The file is not trusted to keep to
        // glTF's ranges: a number that is none is refused, the rest are
        // brought into range, and each texture is one the file has, at
        // the mesh's first coordinates.
        let sampled = |cook: &mut Self, what: &str, set: u32, texture: gltf::Texture<'_>| {
            if set != 0 {
                return refuse(format!("{which}: its {what} texture uses a second UV set, which is not cooked"));
            }
            cook.texture(&texture).map(Some)
        };
        let measures = match pbr.metallic_roughness_texture() {
            Some(info) => sampled(self, "metal and roughness", info.tex_coord(), info.texture())?,
            None => None,
        };
        let (normal, normal_scale) = match material.normal_texture() {
            Some(info) => (sampled(self, "normal", info.tex_coord(), info.texture())?, info.scale()),
            None => (None, 1.0),
        };
        let (occlusion, occlusion_strength) = match material.occlusion_texture() {
            Some(info) => (sampled(self, "occlusion", info.tex_coord(), info.texture())?, info.strength()),
            None => (None, 1.0),
        };
        let emissive_texture = match material.emissive_texture() {
            Some(info) => sampled(self, "emissive", info.tex_coord(), info.texture())?,
            None => None,
        };
        let (metallic, roughness, emissive) = (
            change.metallic.unwrap_or(pbr.metallic_factor()),
            change.roughness.unwrap_or(pbr.roughness_factor()),
            change.emissive.unwrap_or(material.emissive_factor()),
        );
        let numbers = [metallic, roughness, normal_scale, occlusion_strength, emissive[0], emissive[1], emissive[2]];
        if numbers.iter().any(|x| !x.is_finite()) || normal_scale.abs() > ludus_scene::index::MAX_NORMAL_SCALE {
            return refuse(format!(
                "{which}: a number of its finish is not finite, or its normal texture is scaled past {}",
                ludus_scene::index::MAX_NORMAL_SCALE
            ));
        }
        let finish = Finish {
            material: 0,
            metallic: metallic.clamp(0.0, 1.0),
            roughness: roughness.clamp(0.0, 1.0),
            measures,
            normal,
            normal_scale,
            occlusion,
            occlusion_strength: occlusion_strength.clamp(0.0, 1.0),
            emissive: emissive.map(|x| x.clamp(0.0, 1.0)),
            emissive_texture,
            // glTF: an opaque material's alpha is not read at all.
            opacity: match material.alpha_mode() {
                gltf::material::AlphaMode::Opaque => 1.0,
                _ if a.is_finite() => a.clamp(0.0, 1.0),
                _ => return refuse(format!("{which}: its alpha is not a finite number")),
            },
            alpha: match material.alpha_mode() {
                gltf::material::AlphaMode::Opaque => ludus_scene::index::Alpha::Opaque,
                gltf::material::AlphaMode::Blend => ludus_scene::index::Alpha::Blended,
                gltf::material::AlphaMode::Mask => match material.alpha_cutoff().unwrap_or(0.5) {
                    cutoff if cutoff.is_finite() => ludus_scene::index::Alpha::Cut(cutoff.clamp(0.0, 1.0)),
                    _ => return refuse(format!("{which}: its alpha cutoff is not a finite number")),
                },
            },
        };
        if !material.double_sided() {
            self.note("single-sided materials are drawn on both sides".into());
        }
        let at = entry(self.index.materials.len())?;
        self.index.materials.push(Material {
            base_colour: [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)],
            texture,
        });
        let staged = match material.extras() {
            Some(raw) => serde_json::from_str::<MaterialExtras>(raw.get())
                .map_err(|e| Error(format!("{which}: extras: {e}")))?
                .ludus,
            None => None,
        };
        if let Some(mut staged) = staged {
            if change.metallic.is_some() || change.roughness.is_some() || change.emissive.is_some() || change.opacity.is_some() {
                return refuse(format!("{which}: a surface stage draws it, which reads its colour and `own` alone"));
            }
            if let Some(own) = &change.own {
                staged.own.clone_from(own);
            }
            let mut own = [0.0f32; 16];
            if staged.own.len() > own.len() || staged.own.iter().any(|x| !x.is_finite()) {
                return refuse(format!("{which}: a stage reads at most sixteen numbers, each a finite one"));
            }
            own[..staged.own.len()].copy_from_slice(&staged.own);
            let stage = self.stage(&which, &staged.stage)?;
            self.index.looks.push(Look { material: at, stage, own });
        } else if change.own.is_some() {
            return refuse(format!("{which}: no surface stage draws it, so nothing reads `own`"));
        } else {
            // A stage draws its material itself; every other material
            // has its finish.
            self.index.finishes.push(Finish { material: at, ..finish });
        }
        self.file.materials.entry(material.index()).or_default().push((change, at));
        self.surface(material, at);
        Ok(at)
    }

    /// Keep for an editor that the piece being cooked has `material`, which
    /// is the index's number `at`, and what its file says of it.
    fn surface(&mut self, material: &gltf::Material<'_>, at: u32) {
        let (Some(placing), Some(name)) = (&self.placing, material.name()) else { return };
        let piece = &placing.piece.name;
        let mut said = self.surfaces.all.iter().rev().take_while(|one| one.piece == *piece);
        if said.any(|one| one.at == at && one.material == name) {
            return;
        }
        let pbr = material.pbr_metallic_roughness();
        let kept = |x: f32| x.is_finite().then(|| x.clamp(0.0, 1.0));
        let colour = |[r, g, b]: [f32; 3]| Some([kept(r)?, kept(g)?, kept(b)?]);
        let [r, g, b, a] = pbr.base_color_factor();
        let staged = material.extras().as_ref().and_then(|raw| serde_json::from_str::<MaterialExtras>(raw.get()).ok()?.ludus);
        let file = Change {
            colour: colour([r, g, b]),
            metallic: kept(pbr.metallic_factor()),
            roughness: kept(pbr.roughness_factor()),
            emissive: colour(material.emissive_factor()),
            opacity: if material.alpha_mode() == gltf::material::AlphaMode::Opaque { None } else { kept(a) },
            own: staged.map(|staged| staged.own),
        };
        self.surfaces.tell(Surface { piece: piece.clone(), material: name.to_owned(), at, file });
    }

    /// Cook one primitive. Returns its geometry's place in the index, and
    /// the box around its positions.
    ///
    /// With `joints`, the cooked number of each joint of the node's skin,
    /// the primitive is cooked with its skin: four joints a vertex, their
    /// weights as bytes that sum to 255.
    ///
    /// Its morph targets are cooked beside it: for each, the vertices it
    /// moves. `names` are theirs, as far as the mesh names them.
    fn geometry(
        &mut self,
        which: &str,
        primitive: &gltf::Primitive<'_>,
        textured: bool,
        joints: Option<&[u8]>,
        names: &[String],
    ) -> Result<Cooked> {
        if primitive.mode() != gltf::mesh::Mode::Triangles {
            return refuse(format!("{which}: only triangle lists are cooked"));
        }
        let buffers = &self.file.buffers;
        let reader = primitive.reader(|buffer| buffers.get(buffer.index()).map(Vec::as_slice));
        let positions: Vec<[f32; 3]> = match reader.read_positions() {
            Some(positions) => positions.collect(),
            None => return refuse(format!("{which}: a primitive has no positions")),
        };
        let flat: Vec<u32> = match reader.read_indices() {
            Some(indices) => indices.into_u32().collect(),
            None => (0..entry(positions.len())?).collect(),
        };
        if flat.len() % 3 != 0 || flat.len() / 3 > MAX_GEOMETRY_TRIANGLES as usize {
            return refuse(format!(
                "{which}: {} indices; a geometry holds whole triangles, at most {MAX_GEOMETRY_TRIANGLES}",
                flat.len()
            ));
        }
        let triangles: Vec<[u32; 3]> = flat.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
        let normals: Option<Vec<[f32; 3]>> = reader.read_normals().map(Iterator::collect);
        let uvs: Option<Vec<[f32; 2]>> = reader.read_tex_coords(0).map(|uv| uv.into_f32().collect());
        if textured && uvs.is_none() {
            return refuse(format!("{which}: its material has a texture and the mesh has no UVs"));
        }
        // Said once the reader, which borrows the buffers, is done with.
        let mut notes = Vec::new();
        if reader.read_colors(0).is_some() {
            notes.push(format!("{which}: vertex colours are not cooked"));
        }
        let count = primitive.morph_targets().len();
        if count > MAX_TARGETS as usize {
            return refuse(format!("{which}: {count} morph targets; a mesh holds at most {MAX_TARGETS}"));
        }
        let (mut targets, mut leaning) = (Vec::with_capacity(count), false);
        for (at, (moved, turned, tangents)) in reader.read_morph_targets().enumerate() {
            let moved: Option<Vec<[f32; 3]>> = moved.map(Iterator::collect);
            let turned: Option<Vec<[f32; 3]>> = turned.map(Iterator::collect);
            if [&moved, &turned].into_iter().flatten().any(|changes| changes.len() != positions.len()) {
                return refuse(format!("{which}: morph target {at} and its positions differ in length"));
            }
            if tangents.is_some() {
                notes.push(format!("{which}: a morph target's tangents are not cooked"));
            }
            if turned.is_some() && normals.is_none() {
                notes.push(format!("{which}: a morph target's normals are left out, for the mesh has none"));
            }
            let turned = turned.filter(|_| normals.is_some());
            leaning |= turned.is_some();
            targets.push((moved, turned));
        }
        // Only the vertices a target changes are kept.
        let targets: Vec<Target> = targets
            .into_iter()
            .map(|(moved, turned)| {
                let mut target = Target::default();
                for vertex in 0..positions.len() {
                    let of = |changes: &Option<Vec<[f32; 3]>>| {
                        changes.as_ref().and_then(|changes| changes.get(vertex)).copied().unwrap_or([0.0; 3])
                    };
                    let (moved, turned) = (of(&moved), of(&turned));
                    if moved != [0.0; 3] || turned != [0.0; 3] {
                        target.vertices.push(entry(vertex)?);
                        target.positions.push(moved);
                        if leaning {
                            target.normals.push(turned);
                        }
                    }
                }
                Ok(target)
            })
            .collect::<Result<_>>()?;
        let skin = match joints {
            None => None,
            Some(joints) => {
                let (Some(held), Some(weights)) = (reader.read_joints(0), reader.read_weights(0)) else {
                    return refuse(format!("{which}: it has a skin and its mesh names no joints or no weights"));
                };
                if reader.read_joints(1).is_some() {
                    notes.push(format!("{which}: a vertex is held by its first four joints; the rest are left out"));
                }
                let skin = held
                    .into_u16()
                    .zip(weights.into_f32())
                    .map(|(held, weights)| held_by(held, weights, joints))
                    .collect::<Result<Vec<[u8; 8]>, &'static str>>()
                    .map_err(|e| Error(format!("{which}: {e}")))?;
                if skin.len() != positions.len() {
                    return refuse(format!("{which}: its skin and its positions differ in length"));
                }
                Some(skin)
            }
        };
        for note in notes {
            self.note(note);
        }
        let blob = cook_skinned_geometry(&positions, &triangles, normals.as_deref(), uvs.as_deref(), skin.as_deref())
            .map_err(|e| Error(format!("{which}: {e}")))?;
        let (mut low, mut high) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        for p in &positions {
            low = low.min(Vec3::from(*p));
            high = high.max(Vec3::from(*p));
        }
        let hash = self.store(&blob)?;
        let morph = if targets.is_empty() {
            None
        } else {
            let bytes = cook_targets(entry(positions.len())?, &targets, leaning)
                .map_err(|e| Error(format!("{which}: its morph targets: {e}")))?;
            let names = (0..targets.len()).map(|at| names.get(at).cloned().unwrap_or_default()).collect();
            Some((bytes.len(), (self.store(&bytes)?, names)))
        };
        let (bytes, named) = morph.unzip();
        let key = (hash, named);
        let at = match self.geometries.get(&key) {
            Some(at) => *at,
            None => {
                let at = entry(self.index.geometries.len())?;
                self.index.geometries.push(hash);
                self.geometry_bytes += (blob.len() + bytes.unwrap_or(0)) as u64;
                if let Some((targets, names)) = key.1.clone() {
                    self.index.morphs.morphs.push(Morph { geometry: at, targets, names });
                }
                self.geometries.insert(key, at);
                at
            }
        };
        Ok(Cooked { geometry: at, bounds: [low, high], morph: self.index.morph_of(at).map(|(morph, _)| morph) })
    }

    /// Cook a skin: its joints with each one's parent before it, placed
    /// relative to that parent, or in the scene for a joint without one.
    /// Returns the skin's place in the index and each glTF joint's number
    /// in it.
    fn skin(&mut self, which: &str, skin: &gltf::Skin<'_>) -> Result<(u32, Vec<u8>)> {
        if let Some(known) = self.skins.get(&skin.index()) {
            return Ok(known.clone());
        }
        let nodes: Vec<gltf::Node<'_>> = skin.joints().collect();
        if nodes.is_empty() || nodes.len() > MAX_JOINTS as usize {
            return refuse(format!("{which}: its skin has {} joints; a skin holds from 1 to {MAX_JOINTS}", nodes.len()));
        }
        // glTF joint numbers by node.
        let mut numbered = BTreeMap::new();
        for (at, node) in nodes.iter().enumerate() {
            if numbered.insert(node.index(), at).is_some() {
                return refuse(format!("{which}: its skin names a joint twice"));
            }
        }
        let buffers = &self.file.buffers;
        let reader = skin.reader(|buffer| buffers.get(buffer.index()).map(Vec::as_slice));
        let binds: Vec<Mat4> = match reader.read_inverse_bind_matrices() {
            Some(binds) => binds.map(|m| Mat4::from_cols_array_2d(&m)).collect(),
            None => vec![Mat4::IDENTITY; nodes.len()],
        };
        if binds.len() != nodes.len() {
            return refuse(format!("{which}: its skin has {} joints and {} inverse binds", nodes.len(), binds.len()));
        }

        // Each joint's nearest ancestor that is a joint of this skin, and
        // its placement relative to that one: the nodes between the two
        // are folded in.
        let mut placed = Vec::with_capacity(nodes.len());
        let mut folds = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let who = node.name().map_or(format!("joint node {}", node.index()), str::to_owned);
            if who.len() > MAX_NAME {
                return refuse(format!("{who}: a name may be at most {MAX_NAME} bytes"));
            }
            let own = *self.file.locals.get(node.index()).ok_or(Error("a joint is not a node".into()))?;
            let top = self.placing.as_ref().and_then(|placing| placing.top);
            if top == Some(node.index()) {
                return refuse(format!("{who}: a joint is no piece; name the node that holds the skeleton and its mesh"));
            }
            let mut highest = node.index();
            // What the nodes folded in from above come to, without the joint.
            let mut folded = Mat4::IDENTITY;
            let mut above = self.file.parents.get(node.index()).copied().flatten();
            let mut parent = None;
            let mut steps = 0;
            while let Some(node) = above {
                if let Some(joint) = numbered.get(&node) {
                    parent = Some(*joint);
                    break;
                }
                steps += 1;
                if steps > MAX_DEPTH {
                    return refuse("the node tree is deeper than 64");
                }
                folded = *self.file.locals.get(node).ok_or(Error("a joint's parent is not a node".into()))? * folded;
                highest = node;
                above = self.file.parents.get(node).copied().flatten();
            }
            if parent.is_none() {
                if top.is_some_and(|top| top != highest) {
                    return refuse(format!("{who}: this joint stands outside the piece; name the node that holds the skeleton and its mesh"));
                }
                folded = self.place * folded;
            }
            let local = folded * own;
            let (scale, rotation, translation) = local.to_scale_rotation_translation();
            let rebuilt = Mat4::from_scale_rotation_translation(scale, rotation, translation);
            let size = local.to_cols_array().iter().fold(1.0f32, |m, x| m.max(x.abs()));
            if !local.is_finite() || !rebuilt.abs_diff_eq(local, 1e-4 * size) {
                return refuse(format!("{who}: its placement shears, which a joint cannot hold"));
            }
            placed.push((node.name().unwrap_or("").to_owned(), parent, scale, rotation.normalize(), translation));
            folds.push(folded);
        }
        // How many joints stand above each one. A joint is deeper than its
        // parent, so sorted by depth every parent comes first.
        let mut depths = Vec::with_capacity(nodes.len());
        for at in 0..nodes.len() {
            let (mut depth, mut above) = (0usize, placed[at].1);
            while let Some(parent) = above {
                depth += 1;
                if depth > nodes.len() {
                    return refuse(format!("{which}: its skin's joints form a ring"));
                }
                above = placed[parent].1;
            }
            depths.push(depth);
        }
        let mut order: Vec<usize> = (0..nodes.len()).collect();
        order.sort_by_key(|at| (depths[*at], *at));
        let mut cooked = vec![0u8; nodes.len()];
        for (new, old) in order.iter().enumerate() {
            cooked[*old] = u8::try_from(new).map_err(|_| Error("a skin holds at most 256 joints".into()))?;
        }
        let mut joints = Vec::with_capacity(nodes.len());
        for old in order {
            let (name, parent, scale, rotation, translation) = placed[old].clone();
            let bind = binds[old];
            let last = bind.row(3);
            if !bind.is_finite() || !last.abs_diff_eq(glam::Vec4::W, 1e-4) {
                return refuse(format!("{which}: an inverse bind is not a placement"));
            }
            joints.push(Joint {
                name,
                parent: parent.map(|p| u32::from(cooked[p])),
                translation: translation.into(),
                rotation: rotation.into(),
                scale: scale.into(),
                inverse_bind: [bind.row(0).into(), bind.row(1).into(), bind.row(2).into()],
            });
        }
        let at = entry(self.index.skins.len())?;
        for ((node, number), folded) in nodes.iter().zip(&cooked).zip(&folds) {
            self.joints.entry(node.index()).or_default().push((at, *number, *folded));
        }
        self.index.skins.push(Skin { joints });
        self.skins.insert(skin.index(), (at, cooked.clone()));
        Ok((at, cooked))
    }

    /// A channel's key times, its values as straight runs or steps, and
    /// which: `width` numbers a key.
    fn keys(
        which: &str,
        times: Vec<f32>,
        values: Vec<f32>,
        width: usize,
        interpolation: gltf::animation::Interpolation,
        notes: &mut Vec<String>,
    ) -> Result<(Vec<f32>, Vec<f32>, clip::Mode)> {
        use gltf::animation::Interpolation;
        if times.is_empty() || times.len() > clip::MAX_KEYS as usize {
            return refuse(format!("{which}: a channel holds {} keys; from 1 to {}", times.len(), clip::MAX_KEYS));
        }
        if !times.iter().all(|t| t.is_finite() && *t >= 0.0) || times.windows(2).any(|pair| pair[0] >= pair[1]) {
            return refuse(format!("{which}: a channel's key times do not rise from zero or later"));
        }
        let per_key = if interpolation == Interpolation::CubicSpline { 3 * width } else { width };
        if values.len() != times.len() * per_key || values.iter().any(|v| !v.is_finite()) {
            return refuse(format!("{which}: a channel's keys and values differ in number, or a value is no number"));
        }
        Ok(match interpolation {
            Interpolation::Step => (times, values, clip::Mode::Step),
            Interpolation::Linear => (times, values, clip::Mode::Linear),
            Interpolation::CubicSpline => {
                notes.push(format!("{which}: cubic-spline keys are resampled {RESAMPLE_RATE} times a second, as straight runs"));
                let (times, values) = resample(&times, &values, width)
                    .ok_or(Error(format!("{which}: a cubic-spline channel resamples to more than {} keys", clip::MAX_KEYS)))?;
                (times, values, clip::Mode::Linear)
            }
        })
    }

    /// The tracks of a clip, in a clip's order, cooked and stored.
    fn clip(&mut self, which: &str, joints: usize, mut tracks: Vec<Track>) -> Result<[u8; 32]> {
        tracks.sort_by_key(|track| (track.joint, track.path));
        if tracks.windows(2).any(|pair| (pair[0].joint, pair[0].path) == (pair[1].joint, pair[1].path)) {
            return refuse(format!("{which}: two channels move the same thing"));
        }
        let last = tracks.iter().filter_map(|t| t.times.last()).fold(0.0f32, |m, t| m.max(*t));
        // A clip of one moment still lasts a step.
        let cooked = Clip { joints: entry(joints)?, duration: last.max(1.0 / RESAMPLE_RATE as f32), tracks };
        let blob = cooked.encode().map_err(|e| Error(format!("{which}: {e}")))?;
        self.clip_bytes += blob.len() as u64;
        self.store(&blob)
    }

    /// Cook one animation: a clip for each cooked skin it moves a joint of,
    /// and one for each morph it weighs.
    fn animation(&mut self, animation: &gltf::Animation<'_>) -> Result<()> {
        use gltf::animation::util::ReadOutputs;
        use gltf::animation::Property;
        let which = animation.name().map_or(format!("animation {}", animation.index()), str::to_owned);
        if which.len() > MAX_NAME {
            return refuse(format!("{which}: a name may be at most {MAX_NAME} bytes"));
        }
        let mut notes = Vec::new();
        let mut by_skin: BTreeMap<u32, Vec<Track>> = BTreeMap::new();
        // By the node whose weights they are, then by morph.
        let mut by_morph: BTreeMap<(usize, u32), Vec<Track>> = BTreeMap::new();
        for channel in animation.channels() {
            let node = channel.target().node();
            let path = match channel.target().property() {
                Property::Translation => clip::Path::Translation,
                Property::Rotation => clip::Path::Rotation,
                Property::Scale => clip::Path::Scale,
                Property::MorphTargetWeights => {
                    let Some(morphs) = self.morphs.get(&node.index()) else {
                        let named = node.name().map_or(format!("node {}", node.index()), str::to_owned);
                        notes.push(format!("{which}: it weighs the morph targets of {named}, of which none are cooked; that is left out"));
                        continue;
                    };
                    let buffers = &self.file.buffers;
                    let reader = channel.reader(|buffer| buffers.get(buffer.index()).map(Vec::as_slice));
                    let (Some(times), Some(ReadOutputs::MorphTargetWeights(values))) =
                        (reader.read_inputs(), reader.read_outputs())
                    else {
                        return refuse(format!("{which}: a channel's values do not fit what it moves"));
                    };
                    let (times, values): (Vec<f32>, Vec<f32>) = (times.collect(), values.into_f32().collect());
                    let first = morphs.first().and_then(|morph| self.index.morphs.morphs.get(*morph as usize));
                    let width = first.map_or(0, |morph| morph.names.len());
                    let (times, values, mode) =
                        Self::keys(&which, times, values, width, channel.sampler().interpolation(), &mut notes)?;
                    for morph in morphs {
                        let tracks = by_morph.entry((node.index(), *morph)).or_default();
                        for target in 0..width {
                            tracks.push(Track {
                                joint: u16::try_from(target).map_err(|_| Error(format!("{which}: too many targets")))?,
                                path: clip::Path::Weight,
                                mode,
                                times: times.clone(),
                                values: values.iter().skip(target).step_by(width).copied().collect(),
                            });
                        }
                    }
                    continue;
                }
            };
            let Some(targets) = self.joints.get(&node.index()) else {
                let named = node.name().map_or(format!("node {}", node.index()), str::to_owned);
                notes.push(format!("{which}: it moves {named}, which is no joint of a cooked skin; that is left out"));
                continue;
            };
            let buffers = &self.file.buffers;
            let reader = channel.reader(|buffer| buffers.get(buffer.index()).map(Vec::as_slice));
            let Some(times) = reader.read_inputs() else {
                return refuse(format!("{which}: a channel has no key times"));
            };
            let times: Vec<f32> = times.collect();
            let width = if path == clip::Path::Rotation { 4 } else { 3 };
            let values: Vec<f32> = match reader.read_outputs() {
                Some(ReadOutputs::Translations(v)) if path == clip::Path::Translation => v.flatten().collect(),
                Some(ReadOutputs::Scales(v)) if path == clip::Path::Scale => v.flatten().collect(),
                Some(ReadOutputs::Rotations(v)) if path == clip::Path::Rotation => v.into_f32().flatten().collect(),
                _ => return refuse(format!("{which}: a channel's values do not fit what it moves")),
            };
            let (times, mut values, mode) =
                Self::keys(&which, times, values, width, channel.sampler().interpolation(), &mut notes)?;
            if path == clip::Path::Rotation {
                for q in values.chunks_exact_mut(4) {
                    let length = q.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if !(length > 1e-3) {
                        return refuse(format!("{which}: a rotation key has no direction"));
                    }
                    q.iter_mut().for_each(|x| *x /= length);
                }
            }
            for (skin, joint, folded) in targets {
                // The joint's keys are relative to its glTF parent; the
                // cooked joint also holds the nodes folded in above it.
                let mut values = values.clone();
                if !folded.abs_diff_eq(Mat4::IDENTITY, 1e-6) {
                    let (scale, rotation, _) = folded.to_scale_rotation_translation();
                    let even = (scale.max_element() - scale.min_element()).abs() <= 1e-4 * scale.max_element().abs();
                    if !even || !folded.is_finite() {
                        return refuse(format!(
                            "{which}: it moves a joint under a node that is scaled unevenly, which keys cannot hold"
                        ));
                    }
                    match path {
                        clip::Path::Translation => values.chunks_exact_mut(3).for_each(|t| {
                            t.copy_from_slice(&folded.transform_point3(Vec3::from_slice(t)).to_array());
                        }),
                        clip::Path::Rotation => values.chunks_exact_mut(4).for_each(|q| {
                            q.copy_from_slice(&(rotation * Quat::from_slice(q)).normalize().to_array());
                        }),
                        clip::Path::Scale => values.iter_mut().for_each(|s| *s *= scale.x),
                        // A joint has none; weights are cooked above.
                        clip::Path::Weight => (),
                    }
                }
                by_skin.entry(*skin).or_default().push(Track {
                    joint: u16::from(*joint),
                    path,
                    mode,
                    times: times.clone(),
                    values,
                });
            }
        }
        for note in notes {
            self.note(note);
        }
        for (skin, tracks) in by_skin {
            let joints = self.index.skins.get(skin as usize).map_or(0, |s| s.joints.len());
            let hash = self.clip(&which, joints, tracks)?;
            self.index.clips.push(ClipRef { name: animation.name().unwrap_or("").to_owned(), skin, hash });
        }
        for ((_, morph), tracks) in by_morph {
            let targets = self.index.morphs.morphs.get(morph as usize).map_or(0, |m| m.names.len());
            let hash = self.clip(&which, targets, tracks)?;
            let clip = MorphClip { name: animation.name().unwrap_or("").to_owned(), morph, hash };
            // Models of one mesh share its morph, so one that is animated
            // otherwise than another has no clip of its own to hold it.
            match self.index.morphs.clips.iter().find(|held| (&held.name, held.morph) == (&clip.name, morph)) {
                None => self.index.morphs.clips.push(clip),
                Some(held) if held.hash == hash => (),
                Some(_) => self.note(format!("{which}: it weighs one mesh's targets in two ways; the first is kept")),
            }
        }
        Ok(())
    }

    /// The names a mesh gives its morph targets (`extras.targetNames`, as
    /// Blender and others write them), an empty one where it gives none.
    fn target_names(&mut self, which: &str, mesh: &gltf::Mesh<'_>, targets: usize) -> Result<Vec<String>> {
        let given = mesh.extras().as_ref().map(|raw| serde_json::from_str::<MeshExtras>(raw.get()));
        let mut names = match given {
            Some(Ok(extras)) => extras.target_names,
            Some(Err(_)) => {
                self.note(format!("{which}: its mesh's extras name no morph targets that can be read"));
                Vec::new()
            }
            None => Vec::new(),
        };
        if let Some(long) = names.iter().find(|name| name.len() > MAX_NAME) {
            return refuse(format!("{which}: morph target \"{long}\": a name may be at most {MAX_NAME} bytes"));
        }
        if names.len() != targets && !names.is_empty() {
            self.note(format!("{which}: it names {} morph targets and has {targets}", names.len()));
        }
        names.resize(targets, String::new());
        Ok(names)
    }

    fn node(&mut self, node: &gltf::Node<'_>, parent: Mat4, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return refuse("the node tree is deeper than 64");
        }
        let local = self.file.locals.get(node.index()).ok_or(Error("a child is not a node".into()))?;
        let world = parent * *local;
        let which = node.name().map_or(format!("node {}", node.index()), str::to_owned);
        let own_name = node.name().unwrap_or("");
        // Whether this is the node a piece names, and what a game knows it by.
        let piece = self.placing.as_ref().map(|placing| (placing.piece, placing.top == Some(node.index())));
        let (which, name) = match piece {
            None => (which, own_name.to_owned()),
            Some((piece, true)) => (piece.name.clone(), piece.name.clone()),
            Some((piece, false)) => (
                format!("{}/{which}", piece.name),
                if own_name.is_empty() { String::new() } else { format!("{}/{own_name}", piece.name) },
            ),
        };
        if name.len() > MAX_NAME {
            return refuse(format!("{which}: a name may be at most {MAX_NAME} bytes"));
        }
        // glam gives a mirrored placement a negative x scale, so the three
        // parts multiply back to the matrix unless it shears.
        let (scale, rotation, translation) = world.to_scale_rotation_translation();
        let rebuilt = Mat4::from_scale_rotation_translation(scale, rotation, translation);
        let size = world.to_cols_array().iter().fold(1.0f32, |m, x| m.max(x.abs()));
        let sheared = !world.is_finite() || !rebuilt.abs_diff_eq(world, 1e-4 * size);

        let extras = match node.extras() {
            Some(raw) => serde_json::from_str::<Extras>(raw.get())
                .map_err(|e| Error(format!("{which}: extras: {e}")))?
                .ludus,
            None => None,
        };
        let casts = extras.as_ref().and_then(|extras| extras.shadow) == Some(true);
        let physics = match extras.map(|extras| (extras.body, extras.shape)) {
            Some((Some(body), Some(shape))) => Some(Physics { body, shape }),
            Some((None, None)) | None => None,
            Some(_) => return refuse(format!("{which}: extras: a body is a body and a shape together")),
        };
        // What the level says of the piece's own body goes before the file.
        let physics = match piece {
            Some((Piece { body: Some(body), shape, .. }, true)) => match (body, shape) {
                (ludus_level::Body::Fixed, Some(shape)) => Some(Physics::of("fixed", *shape)),
                (ludus_level::Body::Dynamic, Some(shape)) => Some(Physics::of("dynamic", *shape)),
                _ => None,
            },
            _ => physics,
        };
        if casts && !node.light().is_some_and(|light| matches!(light.kind(), Kind::Spot { .. })) {
            return refuse(format!("{which}: only a spot light casts shadows"));
        }

        if let Some(mesh) = node.mesh() {
            // A mesh with a skin is placed by its joints alone: glTF has its
            // own node's placement count for nothing.
            let skin = match node.skin() {
                Some(skin) => Some(self.skin(&which, &skin)?),
                None => None,
            };
            if skin.is_some() && physics.is_some() {
                return refuse(format!("{which}: a model under a skin has no body"));
            }
            if sheared && skin.is_none() {
                return refuse(format!("{which}: its placement shears, which a model cannot hold"));
            }
            let (scale, rotation, translation) = match skin {
                Some(_) => (Vec3::ONE, Quat::IDENTITY, Vec3::ZERO),
                None => (scale, rotation, translation),
            };
            let primitives: Vec<_> = mesh.primitives().collect();
            if physics.is_some() && primitives.len() != 1 {
                return refuse(format!("{which}: a body needs a mesh of one primitive"));
            }
            let targets = primitives.iter().map(|primitive| primitive.morph_targets().len()).max().unwrap_or(0);
            if primitives.iter().any(|primitive| primitive.morph_targets().len() != targets) {
                return refuse(format!("{which}: the parts of its mesh have different numbers of morph targets"));
            }
            let names = if targets == 0 { Vec::new() } else { self.target_names(&which, &mesh, targets)? };
            let weights = match node.weights().or(mesh.weights()) {
                Some(weights) if weights.len() != targets => {
                    return refuse(format!("{which}: it has {targets} morph targets and {} weights", weights.len()));
                }
                Some(weights) if weights.iter().any(|w| !(w.abs() <= MAX_WEIGHT)) => {
                    return refuse(format!("{which}: a morph target's weight is at most {MAX_WEIGHT}, either way"));
                }
                Some(weights) => weights,
                None => &[],
            };
            for primitive in &primitives {
                let material = primitive.material();
                let textured = material.pbr_metallic_roughness().base_color_texture().is_some()
                    || material.pbr_metallic_roughness().metallic_roughness_texture().is_some()
                    || material.normal_texture().is_some()
                    || material.occlusion_texture().is_some()
                    || material.emissive_texture().is_some();
                let material = self.material(&material)?;
                let joints = skin.as_ref().map(|(_, joints)| joints.as_slice());
                let key = (mesh.index(), primitive.index(), node.skin().map(|skin| skin.index()));
                let Cooked { geometry, bounds: [low, high], morph } = match self.file.meshes.get(&key) {
                    Some(known) => *known,
                    None => {
                        let made = self.geometry(&which, primitive, textured, joints, &names)?;
                        self.file.meshes.insert(key, made);
                        made
                    }
                };
                let (body, shape) = match &physics {
                    None => (Body::None, Shape::None),
                    Some(p) => {
                        let body = match p.body.as_str() {
                            "fixed" => Body::Fixed,
                            "dynamic" => Body::Dynamic,
                            other => return refuse(format!("{which}: body \"{other}\" is not known")),
                        };
                        let centre = (low + high) / 2.0;
                        let shape = match p.shape.as_str() {
                            // A flat mesh still gets a box a millimetre thick.
                            "box" => Shape::Box {
                                centre: centre.into(),
                                half: ((high - low) / 2.0).max(Vec3::splat(5e-4)).into(),
                            },
                            "ball" => {
                                let s = scale.abs();
                                if (s.max_element() - s.min_element()) > 1e-3 * s.max_element() {
                                    return refuse(format!("{which}: a ball needs the same scale on each axis"));
                                }
                                Shape::Ball { centre: centre.into(), radius: ((high - low) / 2.0).max_element() }
                            }
                            other => return refuse(format!("{which}: shape \"{other}\" is not known")),
                        };
                        (body, shape)
                    }
                };
                if let Some(morph) = morph {
                    self.morphs.entry(node.index()).or_default().push(morph);
                    if weights.iter().any(|weight| *weight != 0.0) {
                        self.index.morphs.standing.push((entry(self.index.models.len())?, weights.to_vec()));
                    }
                }
                self.index.models.push(Model {
                    name: name.clone(),
                    geometry,
                    material,
                    translation: translation.into(),
                    rotation: rotation.normalize().into(),
                    scale: scale.into(),
                    body,
                    shape,
                    skin: skin.as_ref().map(|(at, _)| *at),
                });
            }
        } else if physics.is_some() {
            return refuse(format!("{which}: a body needs a mesh"));
        }

        if let Some(camera) = node.camera() {
            match camera.projection() {
                _ if piece.is_some() => self.note(format!("{which}: the view is the level's; this camera is left out")),
                gltf::camera::Projection::Perspective(p) if self.index.camera.is_none() => {
                    self.index.camera = Some(Camera {
                        origin: translation.into(),
                        rotation: rotation.normalize().into(),
                        field_of_view: p.yfov(),
                        aspect: p.aspect_ratio().unwrap_or(16.0 / 9.0),
                    });
                }
                gltf::camera::Projection::Perspective(_) => {
                    self.note(format!("{which}: a second camera is left out"));
                }
                gltf::camera::Projection::Orthographic(_) => {
                    self.note(format!("{which}: orthographic cameras are not cooked"));
                }
            }
        }
        if let Some(light) = node.light() {
            if matches!(light.kind(), Kind::Directional) && piece.is_some() {
                self.note(format!("{which}: the sun is the level's; this light is left out"));
            } else if matches!(light.kind(), Kind::Directional) && self.index.sun.is_none() {
                let [r, g, b] = light.color();
                let watts = light.intensity() / LUMENS_PER_WATT;
                self.index.sun = Some(Sun {
                    // A glTF light shines along its own -z.
                    direction: (rotation.normalize() * Vec3::Z).normalize().into(),
                    irradiance: [r * watts, g * watts, b * watts],
                });
            } else if matches!(light.kind(), Kind::Directional) {
                self.note(format!("{which}: Ludus draws one directional light; this light is left out"));
            } else if self.index.lights.len() >= fresco_3d::MAX_LIGHTS {
                self.note(format!("{which}: a scene holds {} lights; this light is left out", fresco_3d::MAX_LIGHTS));
            } else {
                // glTF gives a point light's and a spot's strength in
                // candela: lumens a steradian, whatever the spot's cone.
                // Ours is the power of a light as strong every way.
                let watts = light.intensity() / LUMENS_PER_WATT * 4.0 * std::f32::consts::PI;
                // The index holds no number over MAX_NUMBER, below the record's own limit.
                let most = ludus_scene::index::MAX_NUMBER;
                let asked = light.color().map(|c| c * watts);
                if asked.iter().any(|x| !x.is_finite()) {
                    return refuse(format!("{which}: its light's strength is not a number"));
                }
                if asked.iter().any(|x| *x > most) {
                    self.note(format!("{which}: this light is stronger than a scene file holds; it is cooked at {most} W"));
                }
                let power = asked.map(|x| x.clamp(0.0, most));
                // A light with no range reaches, in glTF, for ever: ours
                // ends where the brightest channel would give a surface
                // facing it LIGHT_FLOOR watts a square metre.
                let range = match light.range() {
                    Some(range) => range,
                    None => {
                        let strongest = power.iter().fold(0.0f32, |a, b| a.max(*b)) / (4.0 * std::f32::consts::PI);
                        let range = (strongest / LIGHT_FLOOR).sqrt().clamp(0.5, 200.0);
                        self.note(format!("{which}: this light gives no range; it reaches {range:.1} m"));
                        range
                    }
                };
                let (spot, direction, cone) = match light.kind() {
                    Kind::Spot { inner_cone_angle, outer_cone_angle } => {
                        let outer = outer_cone_angle.clamp(1e-3, std::f32::consts::FRAC_PI_2);
                        // A glTF light shines along its own -z.
                        (1, (rotation.normalize() * -Vec3::Z).normalize().into(), [inner_cone_angle.clamp(0.0, outer), outer])
                    }
                    _ => (0, [0.0; 3], [0.0; 2]),
                };
                // A scene holds so many spots that cast shadows; one
                // more shines through everything, and is named.
                let held = self.index.lights.iter().filter(|light| light.shadow == 1).count();
                let shadow = match casts {
                    true if cone[1] > fresco_3d::MAX_SHADOW_CONE => {
                        return refuse(format!(
                            "{which}: a spot that casts shadows has a cone of at most {} radians from its axis",
                            fresco_3d::MAX_SHADOW_CONE
                        ));
                    }
                    true if held >= fresco_3d::MAX_SHADOWED => {
                        self.note(format!("{which}: a scene holds {} spots that cast shadows; this one casts none", fresco_3d::MAX_SHADOWED));
                        0
                    }
                    casts => u32::from(casts),
                };
                let cooked = fresco_3d::LightParams {
                    position: translation.into(),
                    power,
                    range: range.clamp(1e-3, fresco_3d::MAX_LIGHT_RANGE),
                    spot,
                    direction,
                    cone,
                    shadow,
                };
                if !cooked.valid() {
                    return refuse(format!("{which}: its light is out of range"));
                }
                self.index.lights.push(cooked);
            }
        }
        for child in node.children() {
            self.node(&child, world, depth + 1)?;
        }
        Ok(())
    }
}

/// Read a glTF file and what its buffers name.
fn open(source: &Path) -> Result<(gltf::Document, File)> {
    let base: PathBuf = source.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let gltf::Gltf { document, blob } =
        gltf::Gltf::from_slice(&read(source)?).map_err(|e| Error(format!("{}: {e}", source.display())))?;

    let mut buffers = Vec::new();
    let mut blob = blob;
    for buffer in document.buffers() {
        let bytes = match buffer.source() {
            gltf::buffer::Source::Bin => blob.take().ok_or(Error("the scene names a binary part it lacks".into()))?,
            gltf::buffer::Source::Uri(uri) => resolve(&base, uri)?,
        };
        if bytes.len() < buffer.length() {
            return refuse(format!("buffer {} is shorter than the scene says", buffer.index()));
        }
        buffers.push(bytes);
    }

    let mut parents = vec![None; document.nodes().len()];
    let mut locals = Vec::with_capacity(parents.len());
    for node in document.nodes() {
        locals.push(Mat4::from_cols_array_2d(&node.transform().matrix()));
        for child in node.children() {
            if let Some(parent) = parents.get_mut(child.index()) {
                *parent = Some(node.index());
            }
        }
    }
    let file = File {
        buffers,
        base,
        images: BTreeMap::new(),
        materials: BTreeMap::new(),
        meshes: BTreeMap::new(),
        parents,
        locals,
    };
    Ok((document, file))
}

/// The scene a glTF file shows.
fn shown<'a>(document: &'a gltf::Document) -> Result<gltf::Scene<'a>> {
    match document.default_scene().or_else(|| document.scenes().next()) {
        Some(scene) => Ok(scene),
        None => refuse("the file holds no scene"),
    }
}

/// Make `out` ready to take a cook.
fn empty(out: &Path) -> Result<()> {
    fs::create_dir_all(out.join("assets")).map_err(|e| Error(format!("{}: {e}", out.display())))?;
    let occupied = |dir: &Path| fs::read_dir(dir).map(|mut d| d.next().is_some()).unwrap_or(true);
    if occupied(&out.join("assets")) || out.join("scene.ludus").exists() {
        return refuse(format!("{}: already holds a cooked scene", out.display()));
    }
    Ok(())
}

impl<'a> Cook<'a> {
    fn new(out: &'a Path, glslang: &'a Path, environment: [f32; 3], file: File) -> Self {
        Self {
            out,
            file,
            place: Mat4::IDENTITY,
            placing: None,
            index: Index {
                environment,
                camera: None,
                sun: None,
                geometries: Vec::new(),
                textures: Vec::new(),
                materials: Vec::new(),
                skins: Vec::new(),
                clips: Vec::new(),
                looks: Vec::new(),
                finishes: Vec::new(),
                lights: Vec::new(),
                settings: Vec::new(),
                morphs: Morphs::default(),
                models: Vec::new(),
            },
            geometries: BTreeMap::new(),
            textures: BTreeMap::new(),
            skins: BTreeMap::new(),
            joints: BTreeMap::new(),
            morphs: BTreeMap::new(),
            clip_bytes: 0,
            stages: BTreeMap::new(),
            stage_bytes: 0,
            glslang,
            geometry_bytes: 0,
            texture_bytes: 0,
            notes: Vec::new(),
            surfaces: Surfaces::default(),
        }
    }

    /// Write the index.
    fn finish(mut self) -> Result<Report> {
        // Keep the camera's turn an exact unit quaternion on disk.
        if let Some(camera) = &mut self.index.camera {
            camera.rotation = Quat::from_array(camera.rotation).normalize().into();
        }
        let encoded = self.index.encode().map_err(|e| Error(format!("scene index: {e}")))?;
        let path = self.out.join("scene.ludus");
        fs::write(&path, encoded).map_err(|e| Error(format!("{}: {e}", path.display())))?;
        if !self.surfaces.all.is_empty() {
            let path = self.out.join(SURFACES);
            let text = self.surfaces.write().map_err(|e| Error(e.to_string()))?;
            fs::write(&path, text).map_err(|e| Error(format!("{}: {e}", path.display())))?;
        }
        Ok(Report {
            index: self.index,
            geometry_bytes: self.geometry_bytes,
            texture_bytes: self.texture_bytes,
            clip_bytes: self.clip_bytes,
            stages: {
                let mut distinct: Vec<_> = self.stages.values().collect();
                distinct.sort_unstable();
                distinct.dedup();
                entry(distinct.len())?
            },
            stage_bytes: self.stage_bytes,
            notes: self.notes,
        })
    }

    /// Cook one piece of a level out of the file that is open.
    fn piece(&mut self, piece: &'a Piece, document: &gltf::Document) -> Result<()> {
        let [x, y, z] = piece.turn.map(f32::to_radians);
        let turn = Quat::from_euler(glam::EulerRot::YXZ, y, x, z);
        self.place = Mat4::from_scale_rotation_translation(piece.scale.each().into(), turn, piece.at.into());
        // A skin holds where its piece stands, so each piece has its own.
        self.skins.clear();
        self.joints.clear();
        self.morphs.clear();

        let mut top = None;
        if let Some(name) = &piece.node {
            let mut named = document.nodes().filter(|node| node.name() == Some(name));
            let node = match (named.next(), named.next()) {
                (Some(node), None) => node,
                (None, _) => return refuse(format!("{} has no node \"{name}\"", piece.file)),
                (Some(_), Some(_)) => return refuse(format!("{} has more than one node \"{name}\"", piece.file)),
            };
            top = Some(node);
        }
        self.placing = Some(Placing { piece, top: top.as_ref().map(gltf::Node::index), changed: BTreeSet::new() });
        match top {
            Some(node) => {
                // The node is cut from what it stands under and from where
                // it stands, for as long as this piece is cooked.
                const LACKS: &str = "the node is not in its own file";
                let at = node.index();
                let local = self.file.locals.get_mut(at).ok_or(Error(LACKS.into()))?;
                let was = *local;
                local.w_axis = glam::Vec4::W;
                let above = self.file.parents.get_mut(at).ok_or(Error(LACKS.into()))?.take();
                self.parts(&[node], document)?;
                if let (Some(local), Some(parent)) = (self.file.locals.get_mut(at), self.file.parents.get_mut(at)) {
                    (*local, *parent) = (was, above);
                }
            }
            None => self.parts(&shown(document)?.nodes().collect::<Vec<_>>(), document)?,
        }
        let changed = self.placing.take().map(|placing| placing.changed).unwrap_or_default();
        if let Some(name) = piece.materials.keys().find(|name| !changed.contains(name.as_str())) {
            return refuse(format!("nothing in it has a material \"{name}\""));
        }
        Ok(())
    }

    /// Cook `nodes` and what is under them, then the animations of the
    /// skins and morphs they brought in.
    fn parts(&mut self, nodes: &[gltf::Node<'_>], document: &gltf::Document) -> Result<()> {
        for node in nodes {
            self.node(node, self.place, 0)?;
        }
        if self.skins.is_empty() && self.morphs.is_empty() && self.placing.is_some() {
            return Ok(());
        }
        for animation in document.animations() {
            self.animation(&animation)?;
        }
        Ok(())
    }
}

/// Cook the glTF scene at `source` (`.gltf` or `.glb`) into `out`, which
/// must not exist yet or be empty.
pub fn cook(source: &Path, out: &Path, options: &Options) -> Result<Report> {
    let (document, file) = open(source)?;
    empty(out)?;
    let mut cook = Cook::new(out, &options.glslang, options.environment, file);
    let scene = shown(&document)?;
    if document.scenes().len() > 1 {
        cook.note("the file holds more than one scene; the default one is cooked".into());
    }
    cook.parts(&scene.nodes().collect::<Vec<_>>(), &document)?;
    cook.finish()
}

/// Cook the level at `source` (`level.toml`, `ludus_level`) into `out`,
/// which must not exist yet or be empty. The files its pieces come from are
/// beside it, or in `options.beside`. The level says its own sky: `options.environment` is not
/// read.
pub fn cook_level(source: &Path, out: &Path, options: &Options) -> Result<Report> {
    let text = String::from_utf8(read(source)?).map_err(|_| Error(format!("{}: not text", source.display())))?;
    let level = Level::parse(&text).map_err(|e| Error(format!("{}: {e}", source.display())))?;
    let its = || source.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let base = options.beside.clone().unwrap_or_else(its);

    // Every file is read once, before anything is written.
    let mut files: BTreeMap<&str, (gltf::Document, File)> = BTreeMap::new();
    for piece in &level.pieces {
        if !files.contains_key(piece.file.as_str()) {
            let opened = open(&base.join(&piece.file)).map_err(|e| Error(format!("piece \"{}\": {e}", piece.name)))?;
            files.insert(&piece.file, opened);
        }
    }
    empty(out)?;
    let none = File {
        buffers: Vec::new(),
        base,
        images: BTreeMap::new(),
        materials: BTreeMap::new(),
        meshes: BTreeMap::new(),
        parents: Vec::new(),
        locals: Vec::new(),
    };
    let mut cook = Cook::new(out, &options.glslang, level.sky, none);
    for piece in &level.pieces {
        let Some((document, file)) = files.get_mut(piece.file.as_str()) else {
            return refuse(format!("piece \"{}\": its file was not read", piece.name));
        };
        std::mem::swap(&mut cook.file, file);
        cook.piece(piece, document).map_err(|e| Error(format!("piece \"{}\": {e}", piece.name)))?;
        std::mem::swap(&mut cook.file, file);
    }

    if let Some(view) = &level.view {
        let (at, to) = (Vec3::from(view.at), Vec3::from(view.look_at));
        let back = (at - to).normalize();
        // Level with the ground; straight up or down, with -z at the top.
        let up = if back.y.abs() > 0.9999 { Vec3::NEG_Z } else { Vec3::Y };
        let right = up.cross(back).normalize();
        let turn = Quat::from_mat3(&glam::Mat3::from_cols(right, back.cross(right), back));
        cook.index.camera = Some(Camera {
            origin: view.at,
            rotation: turn.normalize().into(),
            field_of_view: view.field_of_view.to_radians(),
            aspect: view.aspect,
        });
    }
    if let Some(sun) = &level.sun {
        cook.index.sun = Some(Sun { direction: Vec3::from(sun.from).normalize().into(), irradiance: sun.irradiance });
    }
    for light in &level.lights {
        let which = format!("light \"{}\"", light.name);
        if cook.index.lights.len() >= fresco_3d::MAX_LIGHTS {
            return refuse(format!("{which}: a scene holds {} lights, those in its pieces with them", fresco_3d::MAX_LIGHTS));
        }
        let shadowed = cook.index.lights.iter().filter(|light| light.shadow == 1).count();
        let (spot, direction, cone, shadow) = match &light.spot {
            None => (0, [0.0; 3], [0.0; 2], 0),
            Some(spot) => (1, Vec3::from(spot.towards).normalize().into(), spot.cone.map(f32::to_radians), u32::from(spot.shadow)),
        };
        if shadow == 1 && shadowed >= fresco_3d::MAX_SHADOWED {
            return refuse(format!("{which}: a scene holds {} spots that cast shadows", fresco_3d::MAX_SHADOWED));
        }
        if shadow == 1 && cone[1] > fresco_3d::MAX_SHADOW_CONE {
            return refuse(format!(
                "{which}: a spot that casts shadows has a cone of at most {:.1} degrees from its middle",
                fresco_3d::MAX_SHADOW_CONE.to_degrees()
            ));
        }
        let cooked =
            fresco_3d::LightParams { position: light.at, power: light.power, range: light.range, spot, direction, cone, shadow };
        if !cooked.valid() {
            return refuse(format!("{which}: out of range; a light reaches at most {} m", fresco_3d::MAX_LIGHT_RANGE));
        }
        cook.index.lights.push(cooked);
    }
    for (name, value) in level.values {
        let value = match value {
            ludus_level::Value::Number(x) => Setting::Number(x),
            ludus_level::Value::Flag(x) => Setting::Flag(x),
            ludus_level::Value::Text(x) => Setting::Text(x),
            ludus_level::Value::Numbers(x) => Setting::Numbers(x),
        };
        cook.index.settings.push((name, value));
    }
    cook.finish()
}
