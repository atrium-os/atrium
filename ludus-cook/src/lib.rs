//! The Ludus cooker (docs/spec/ludus.md §4.4). It runs where a game is
//! built, reads a glTF scene and its images, and writes:
//!
//! - `assets/<sha-256 in hex>`: one cooked blob per distinct geometry and
//!   texture, in the formats the scene worker loads (`LUDUSGEO`, `LUDUSTEX`);
//! - `scene.ludus`: the scene index a game reads (`ludus_scene::index`).
//!
//! The same input gives the same bytes. What a scene holds that Ludus does
//! not draw yet is named in the report and never guessed at; what cannot be
//! cooked faithfully (a sheared placement, a texture too large) is refused.
//!
//! Conventions are glTF's: right-handed, +y up, metres, counter-clockwise
//! fronts, UV (0,0) at the top left. A directional light's lux become
//! irradiance at 683 lumens a watt.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use fresco_3d::{cook_geometry, cook_texture, MAX_GEOMETRY_TRIANGLES, MAX_TEXTURE_SIDE};
use glam::{Mat4, Quat, Vec3};
use gltf::khr_lights_punctual::Kind;
use ludus_scene::index::{Body, Camera, Index, Material, Model, Shape, Sun, MAX_NAME};

/// The largest scene file, buffer or image the cooker will read.
const MAX_INPUT_BYTES: u64 = 1 << 30;
const LUMENS_PER_WATT: f32 = 683.0;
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
}
impl Default for Options {
    fn default() -> Self {
        Self { environment: [0.25, 0.3, 0.4] }
    }
}

/// What a cook made.
#[derive(Debug)]
pub struct Report {
    pub index: Index,
    pub geometry_bytes: u64,
    pub texture_bytes: u64,
    /// Things the scene holds that were left out, one line each, in order.
    pub notes: Vec<String>,
}

/// `{"ludus": {"body": "fixed" | "dynamic", "shape": "box" | "ball"}}` in a
/// node's `extras`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Extras {
    ludus: Option<Physics>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Physics {
    body: String,
    shape: String,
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

struct Cook<'a> {
    out: &'a Path,
    buffers: Vec<Vec<u8>>,
    base: &'a Path,
    index: Index,
    /// Hash to its place in the index, so identical content is stored once.
    geometries: BTreeMap<[u8; 32], u32>,
    textures: BTreeMap<[u8; 32], u32>,
    /// glTF image index to texture index, so an image is decoded once.
    images: BTreeMap<usize, u32>,
    /// glTF material index (or none) to material index.
    materials: BTreeMap<Option<usize>, u32>,
    geometry_bytes: u64,
    texture_bytes: u64,
    notes: Vec<String>,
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
        if let Some(known) = self.images.get(&image.index()) {
            return Ok(*known);
        }
        let encoded = match image.source() {
            gltf::image::Source::Uri { uri, .. } => resolve(self.base, uri)?,
            gltf::image::Source::View { view, .. } => {
                let buffer = self.buffers.get(view.buffer().index());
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
        self.images.insert(image.index(), at);
        Ok(at)
    }

    fn material(&mut self, material: &gltf::Material<'_>) -> Result<u32> {
        if let Some(known) = self.materials.get(&material.index()) {
            return Ok(*known);
        }
        let which = material.name().map_or("a material".to_owned(), |n| format!("material {n}"));
        let pbr = material.pbr_metallic_roughness();
        let [r, g, b, a] = pbr.base_color_factor();
        let texture = match pbr.base_color_texture() {
            Some(info) if info.tex_coord() != 0 => {
                return refuse(format!("{which}: its texture uses a second UV set, which is not cooked"));
            }
            Some(info) => Some(self.texture(&info.texture())?),
            None => None,
        };
        if pbr.metallic_factor() != 0.0 || pbr.metallic_roughness_texture().is_some() {
            self.note(format!("{which}: metalness and roughness are not drawn yet; it is drawn matt"));
        }
        if material.normal_texture().is_some() || material.occlusion_texture().is_some() {
            self.note(format!("{which}: normal and occlusion textures are not drawn yet"));
        }
        if material.emissive_factor() != [0.0; 3] || material.emissive_texture().is_some() {
            self.note(format!("{which}: emission is not drawn yet"));
        }
        if a != 1.0 || material.alpha_mode() != gltf::material::AlphaMode::Opaque {
            self.note(format!("{which}: transparency is not drawn yet; it is drawn opaque"));
        }
        if !material.double_sided() {
            self.note("single-sided materials are drawn on both sides".into());
        }
        let at = entry(self.index.materials.len())?;
        self.index.materials.push(Material {
            base_colour: [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)],
            texture,
        });
        self.materials.insert(material.index(), at);
        Ok(at)
    }

    /// Cook one primitive. Returns its geometry's place in the index, and
    /// the box around its positions.
    fn geometry(&mut self, which: &str, primitive: &gltf::Primitive<'_>, textured: bool) -> Result<(u32, [Vec3; 2])> {
        if primitive.mode() != gltf::mesh::Mode::Triangles {
            return refuse(format!("{which}: only triangle lists are cooked"));
        }
        let buffers = &self.buffers;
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
        if reader.read_colors(0).is_some() {
            self.note(format!("{which}: vertex colours are not cooked"));
        }
        if primitive.morph_targets().len() != 0 {
            self.note(format!("{which}: morph targets are not cooked"));
        }
        let blob = cook_geometry(&positions, &triangles, normals.as_deref(), uvs.as_deref())
            .map_err(|e| Error(format!("{which}: {e}")))?;
        let (mut low, mut high) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        for p in &positions {
            low = low.min(Vec3::from(*p));
            high = high.max(Vec3::from(*p));
        }
        let hash = self.store(&blob)?;
        let at = match self.geometries.get(&hash) {
            Some(at) => *at,
            None => {
                let at = entry(self.index.geometries.len())?;
                self.index.geometries.push(hash);
                self.geometries.insert(hash, at);
                self.geometry_bytes += blob.len() as u64;
                at
            }
        };
        Ok((at, [low, high]))
    }

    fn node(&mut self, node: &gltf::Node<'_>, parent: Mat4, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return refuse("the node tree is deeper than 64");
        }
        let world = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
        let which = node.name().map_or(format!("node {}", node.index()), str::to_owned);
        let name = node.name().unwrap_or("");
        if name.len() > MAX_NAME {
            return refuse(format!("{which}: a name may be at most {MAX_NAME} bytes"));
        }
        // glam gives a mirrored placement a negative x scale, so the three
        // parts multiply back to the matrix unless it shears.
        let (scale, rotation, translation) = world.to_scale_rotation_translation();
        let rebuilt = Mat4::from_scale_rotation_translation(scale, rotation, translation);
        let size = world.to_cols_array().iter().fold(1.0f32, |m, x| m.max(x.abs()));
        let sheared = !world.is_finite() || !rebuilt.abs_diff_eq(world, 1e-4 * size);

        let physics = match node.extras() {
            Some(raw) => serde_json::from_str::<Extras>(raw.get())
                .map_err(|e| Error(format!("{which}: extras: {e}")))?
                .ludus,
            None => None,
        };

        if let Some(mesh) = node.mesh() {
            if sheared {
                return refuse(format!("{which}: its placement shears, which a model cannot hold"));
            }
            if node.skin().is_some() {
                self.note(format!("{which}: skins are not cooked; it is drawn in its rest pose"));
            }
            let primitives: Vec<_> = mesh.primitives().collect();
            if physics.is_some() && primitives.len() != 1 {
                return refuse(format!("{which}: a body needs a mesh of one primitive"));
            }
            for primitive in &primitives {
                let material = primitive.material();
                let textured = material.pbr_metallic_roughness().base_color_texture().is_some();
                let material = self.material(&material)?;
                let (geometry, [low, high]) = self.geometry(&which, primitive, textured)?;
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
                self.index.models.push(Model {
                    name: name.to_owned(),
                    geometry,
                    material,
                    translation: translation.into(),
                    rotation: rotation.normalize().into(),
                    scale: scale.into(),
                    body,
                    shape,
                });
            }
        } else if physics.is_some() {
            return refuse(format!("{which}: a body needs a mesh"));
        }

        if let Some(camera) = node.camera() {
            match camera.projection() {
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
            if matches!(light.kind(), Kind::Directional) && self.index.sun.is_none() {
                let [r, g, b] = light.color();
                let watts = light.intensity() / LUMENS_PER_WATT;
                self.index.sun = Some(Sun {
                    // A glTF light shines along its own -z.
                    direction: (rotation.normalize() * Vec3::Z).normalize().into(),
                    irradiance: [r * watts, g * watts, b * watts],
                });
            } else {
                self.note(format!("{which}: Ludus draws one directional light; this light is left out"));
            }
        }
        for child in node.children() {
            self.node(&child, world, depth + 1)?;
        }
        Ok(())
    }
}

/// Cook the glTF scene at `source` (`.gltf` or `.glb`) into `out`, which
/// must not exist yet or be empty.
pub fn cook(source: &Path, out: &Path, options: &Options) -> Result<Report> {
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

    fs::create_dir_all(out.join("assets")).map_err(|e| Error(format!("{}: {e}", out.display())))?;
    let occupied = |dir: &Path| fs::read_dir(dir).map(|mut d| d.next().is_some()).unwrap_or(true);
    if occupied(&out.join("assets")) || out.join("scene.ludus").exists() {
        return refuse(format!("{}: already holds a cooked scene", out.display()));
    }

    let mut cook = Cook {
        out,
        buffers,
        base: &base,
        index: Index {
            environment: options.environment,
            camera: None,
            sun: None,
            geometries: Vec::new(),
            textures: Vec::new(),
            materials: Vec::new(),
            models: Vec::new(),
        },
        geometries: BTreeMap::new(),
        textures: BTreeMap::new(),
        images: BTreeMap::new(),
        materials: BTreeMap::new(),
        geometry_bytes: 0,
        texture_bytes: 0,
        notes: Vec::new(),
    };
    let scene = match document.default_scene().or_else(|| document.scenes().next()) {
        Some(scene) => scene,
        None => return refuse("the file holds no scene"),
    };
    if document.scenes().len() > 1 {
        cook.note("the file holds more than one scene; the default one is cooked".into());
    }
    if document.animations().len() != 0 {
        cook.note("animations are not cooked yet".into());
    }
    for node in scene.nodes() {
        cook.node(&node, Mat4::IDENTITY, 0)?;
    }
    // Keep the camera's and sun's turns exact unit quaternions on disk.
    if let Some(camera) = &mut cook.index.camera {
        camera.rotation = Quat::from_array(camera.rotation).normalize().into();
    }
    let encoded = cook.index.encode().map_err(|e| Error(format!("scene index: {e}")))?;
    let path = out.join("scene.ludus");
    fs::write(&path, encoded).map_err(|e| Error(format!("{}: {e}", path.display())))?;
    Ok(Report {
        index: cook.index,
        geometry_bytes: cook.geometry_bytes,
        texture_bytes: cook.texture_bytes,
        notes: cook.notes,
    })
}
