//! A cooked level, out of a workspace and into the editor's own folder.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ludus::prelude::*;
use ludus::Index;
use ludus_level::{Surfaces, SURFACES};
use ludus_scene::index::MAX_INDEX_BYTES;

/// The most bytes of assets a level may bring: what a scene may hold.
const MAX_ASSETS: u64 = fresco_3d::MAX_SCENE_BYTES as u64;

/// A box along the axes: its least corner and its greatest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub low: Vec3,
    pub high: Vec3,
}

impl Bounds {
    /// The box round every point, if there is one and all are finite.
    pub fn round(points: impl IntoIterator<Item = Vec3>) -> Option<Self> {
        let (low, high) = points
            .into_iter()
            .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(low, high), p| (low.min(p), high.max(p)));
        (low.is_finite() && high.is_finite()).then_some(Self { low, high })
    }
    pub fn corners(&self) -> [Vec3; 8] {
        std::array::from_fn(|i| {
            let side = |bit: usize, low: f32, high: f32| if i >> bit & 1 == 1 { high } else { low };
            Vec3::new(side(0, self.low.x, self.high.x), side(1, self.low.y, self.high.y), side(2, self.low.z, self.high.z))
        })
    }
    pub fn with(self, other: Self) -> Self {
        Self { low: self.low.min(other.low), high: self.high.max(other.high) }
    }
    pub fn centre(&self) -> Vec3 {
        (self.low + self.high) / 2.0
    }
    /// From its centre to a corner.
    pub fn radius(&self) -> f32 {
        (self.high - self.low).length() / 2.0
    }
}

/// A cooked level in the editor's own folder.
pub struct Taken {
    pub index: Index,
    /// The folder of its assets, for the scene's worker.
    pub assets: PathBuf,
    /// Each of the index's geometries, as its mesh was made.
    pub(crate) shapes: Vec<Option<Bounds>>,
    pub(crate) tools: Tools,
    /// The materials of the level's pieces, as the cooker tells of them.
    pub surfaces: Surfaces,
}

fn name(hash: &[u8; 32]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// A folder of a workspace, open. What is read of it is opened beneath it,
/// one name at a time and no link followed, so nothing the workspace puts
/// there leads anywhere else.
pub struct Folder {
    dir: File,
    /// For what is said of it.
    path: PathBuf,
}

/// Gives `file`'s group the bits `more` beside what its mode has.
fn shared(file: &File, more: u32) -> std::io::Result<()> {
    let mode = file.metadata()?.permissions().mode();
    file.set_permissions(Permissions::from_mode(mode | more))
}

impl Folder {
    /// The folder `names`, one in the other, beneath `root`, which is the
    /// system's to choose and may be reached by links.
    pub fn open<'a>(root: &Path, names: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)
            .map_err(|e| format!("{}: {e}", root.display()))?;
        names.into_iter().try_fold(Self { dir, path: root.to_path_buf() }, |at, name| at.folder(name))
    }

    /// The folder `name` in this one.
    pub fn folder(&self, name: &str) -> Result<Self, String> {
        Ok(Self { dir: self.at(name, libc::O_DIRECTORY)?, path: self.path.join(name) })
    }

    fn at(&self, name: &str, flags: i32) -> Result<File, String> {
        let say = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.join(name).display());
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(say(&"not a name in a folder"));
        }
        let c = std::ffi::CString::new(name).map_err(|e| say(&e))?;
        let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `dir` is an open descriptor and `c` a C string, and both
        // outlive the call.
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), c.as_ptr(), flags, 0o666) };
        if fd < 0 {
            return Err(say(&std::io::Error::last_os_error()));
        }
        // SAFETY: openat just made this descriptor, and nothing else has it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// The folder `name` in this one, made if there is none, for the
    /// workspace's group to write in as in every folder of its own.
    pub fn make(&self, name: &str) -> Result<Self, String> {
        let say = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.join(name).display());
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(say(&"not a name in a folder"));
        }
        let c = std::ffi::CString::new(name).map_err(|e| say(&e))?;
        // SAFETY: `dir` is an open descriptor and `c` a C string, and both
        // outlive the call.
        if unsafe { libc::mkdirat(self.dir.as_raw_fd(), c.as_ptr(), 0o777) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != ErrorKind::AlreadyExists {
                return Err(say(&e));
            }
            return self.folder(name);
        }
        let made = self.folder(name)?;
        shared(&made.dir, 0o070).map_err(|e| say(&e))?;
        Ok(made)
    }

    /// Write `bytes` to the file `name` in it, which is not there yet: what
    /// is, a link as well, is left as it is and refused. The workspace's
    /// group may write it, too.
    pub fn write_new(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let mut file = self.at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        file.write_all(bytes).and_then(|()| shared(&file, 0o060)).map_err(|e| {
            // By its name: whoever else has the folder may have put another
            // there meanwhile, which was theirs to lose.
            if let Ok(c) = std::ffi::CString::new(name) {
                // SAFETY: as in `at`; the file is the one just made.
                unsafe { libc::unlinkat(self.dir.as_raw_fd(), c.as_ptr(), 0) };
            }
            format!("{}: {e}", self.path.join(name).display())
        })
    }

    /// The bytes of the plain file `name` in it, at most `limit`. Nothing
    /// in that place can hold the reader up.
    pub fn read(&self, name: &str, limit: u64) -> Result<Vec<u8>, String> {
        bytes(self.at(name, 0)?, limit).map_err(|e| format!("{}: {e}", self.path.join(name).display()))
    }
}

/// The bytes of a plain file, at most `limit`.
fn bytes(file: File, limit: u64) -> Result<Vec<u8>, String> {
    let say = |e: &dyn std::fmt::Display| e.to_string();
    if !file.metadata().map_err(|e| say(&e))?.is_file() {
        return Err(say(&"not a plain file"));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| say(&e))?;
    match u64::try_from(bytes.len()) {
        Ok(n) if n <= limit => Ok(bytes),
        _ => Err(say(&"too large")),
    }
}

/// Put `bytes` in `dir` under their hash, whole or not at all. Cut short it
/// leaves `.half`, which the next [`take`] writes over or removes.
fn keep(dir: &Path, hash: &[u8; 32], bytes: &[u8]) -> Result<(), String> {
    let (path, half) = (dir.join(name(hash)), dir.join(".half"));
    let say = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = File::create(&half).map_err(say)?;
    file.write_all(bytes).map_err(say)?;
    std::fs::rename(&half, &path).map_err(say)
}

/// A cooked geometry's points, and three numbers of them for each triangle.
pub(crate) type Mesh = (Vec<Vec3>, Vec<[u32; 3]>);

/// The mesh of a cooked geometry.
fn mesh(cooked: &[u8]) -> Option<Mesh> {
    let word = |at: usize| usize::try_from(u32::from_le_bytes(cooked.get(at..at + 4)?.try_into().ok()?)).ok();
    let points = points(cooked)?;
    let start = fresco_3d::COOKED_GEOMETRY_HEADER + points.len() * 12;
    let rest = cooked.get(start..)?.get(..word(16)?.checked_mul(12)?)?.as_chunks::<12>().0;
    let triangles = rest.iter().map(|t| {
        let [a, b, c, d, e, f, g, h, i, j, k, l] = *t;
        [u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes([e, f, g, h]), u32::from_le_bytes([i, j, k, l])]
    });
    Some((points, triangles.collect()))
}

/// The box round a cooked geometry's positions.
fn shape(cooked: &[u8]) -> Option<Bounds> {
    Bounds::round(points(cooked)?)
}

fn points(cooked: &[u8]) -> Option<Vec<Vec3>> {
    let (head, body) = cooked.split_at_checked(fresco_3d::COOKED_GEOMETRY_HEADER)?;
    if !head.starts_with(&fresco_3d::COOKED_GEOMETRY_MAGIC) {
        return None;
    }
    let vertices = usize::try_from(u32::from_le_bytes(head.get(12..16)?.try_into().ok()?)).ok()?;
    let positions = body.get(..vertices.checked_mul(12)?)?.as_chunks::<12>().0;
    let points = positions.iter().map(|p| {
        let [a, b, c, d, e, f, g, h, i, j, k, l] = *p;
        Vec3::new(f32::from_le_bytes([a, b, c, d]), f32::from_le_bytes([e, f, g, h]), f32::from_le_bytes([i, j, k, l]))
    });
    Some(points.collect())
}

/// The mesh `hash` of the editor's own folder.
pub(crate) fn mesh_of(own: &Path, hash: &[u8; 32]) -> Result<Mesh, String> {
    let bytes = Folder::open(own, [])?.read(&name(hash), MAX_ASSETS)?;
    let whole = Some(bytes).filter(|bytes| aqueduct::cas::verify(bytes, hash));
    whole.and_then(|bytes| mesh(&bytes)).ok_or_else(|| format!("{}: no mesh", own.join(name(hash)).display()))
}

/// The editor's own shapes, by their hashes in [`Taken::assets`].
#[derive(Clone, Copy, Debug)]
pub struct Tools {
    /// Of side one about the origin.
    pub cube: [u8; 32],
    /// From -1/2 to its tip at 1/2 along z, its foot one across.
    pub cone: [u8; 32],
    /// Of radius one about z, as thick as [`RING`].
    pub ring: [u8; 32],
}
/// How thick a ring of radius one is.
pub const RING: f32 = 0.02;

fn made(what: &str, positions: &[Vec3], triangles: &[[u32; 3]]) -> Result<Vec<u8>, String> {
    let positions: Vec<[f32; 3]> = positions.iter().map(Vec3::to_array).collect();
    fresco_3d::cook_geometry(&positions, triangles, None, None).map_err(|e| format!("the editor's {what}: {e}"))
}

fn cone() -> Result<Vec<u8>, String> {
    const ROUND: u32 = 20;
    let mut points = vec![Vec3::new(0.0, 0.0, 0.5), Vec3::new(0.0, 0.0, -0.5)];
    let mut triangles = Vec::new();
    for i in 0..ROUND {
        let angle = i as f32 / ROUND as f32 * std::f32::consts::TAU;
        points.push(Vec3::new(angle.cos() / 2.0, angle.sin() / 2.0, -0.5));
        let (here, next) = (2 + i, 2 + (i + 1) % ROUND);
        triangles.extend([[0, here, next], [1, next, here]]);
    }
    made("cone", &points, &triangles)
}

fn ring() -> Result<Vec<u8>, String> {
    const ROUND: u32 = 64;
    const THICK: u32 = 6;
    let turn = |i: u32, of: u32| (i as f32 / of as f32 * std::f32::consts::TAU).sin_cos();
    let (mut points, mut triangles) = (Vec::new(), Vec::new());
    for i in 0..ROUND {
        for k in 0..THICK {
            let ((sin, cos), (up, out)) = (turn(i, ROUND), turn(k, THICK));
            let radius = 1.0 + RING / 2.0 * out;
            points.push(Vec3::new(cos * radius, sin * radius, RING / 2.0 * up));
            let at = |i: u32, k: u32| (i % ROUND) * THICK + k % THICK;
            let [a, b, c, d] = [at(i, k), at(i + 1, k), at(i + 1, k + 1), at(i, k + 1)];
            triangles.extend([[a, b, c], [a, c, d]]);
        }
    }
    made("ring", &points, &triangles)
}

/// A cube of side one about the origin.
fn cube() -> Result<Vec<u8>, String> {
    let half = Bounds { low: Vec3::splat(-0.5), high: Vec3::splat(0.5) };
    let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
    let triangles: Vec<[u32; 3]> = quads.iter().flat_map(|q| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]]).collect();
    made("cube", &half.corners(), &triangles)
}

/// Take the level cooked into `cooked` (its `scene.ludus` and `assets/`)
/// into `own`, a folder nothing else writes. A workspace's programs write
/// `cooked`, now and while this reads, so every file is bounded and held to
/// the hash it is named by, and the worker is only ever given `own`. What
/// `own` already has is not copied again; what the level does not name is
/// removed from it.
pub fn take(cooked: &Folder, own: &Path) -> Result<Taken, String> {
    let limit = u64::try_from(MAX_INDEX_BYTES).map_err(|e| e.to_string())?;
    let index = Index::decode(&cooked.read("scene.ludus", limit)?).map_err(|e| format!("the cooked level: {e}"))?;
    let say = |e: std::io::Error| format!("{}: {e}", own.display());
    std::fs::create_dir_all(own).map_err(say)?;

    let (blobs, mine) = (cooked.folder("assets")?, Folder::open(own, [])?);
    let own_shapes = [cube()?, cone()?, ring()?];
    let own_names = own_shapes.each_ref().map(|shape| aqueduct::cas::hash(shape));
    let [cube, cone, ring] = own_names;
    // Clips move a game's figures and are not read by a scene.
    let named: BTreeSet<[u8; 32]> =
        (index.geometries.iter().chain(&index.textures))
            .chain(index.looks.iter().map(|look| &look.stage))
            .chain(index.morphs.morphs.iter().map(|morph| &morph.targets))
            .copied()
            .collect();
    let mut left = MAX_ASSETS;
    let mut shapes = std::collections::BTreeMap::new();
    let solid: BTreeSet<&[u8; 32]> = index.geometries.iter().collect();
    for hash in &named {
        let had = match mine.read(&name(hash), left) {
            Ok(bytes) if aqueduct::cas::verify(&bytes, hash) => Some(bytes),
            _ => None,
        };
        let bytes = match had {
            Some(bytes) => bytes,
            None => {
                let bytes = blobs.read(&name(hash), left)?;
                if !aqueduct::cas::verify(&bytes, hash) {
                    return Err(format!("{}: not what its name says", blobs.path.join(name(hash)).display()));
                }
                keep(own, hash, &bytes)?;
                bytes
            }
        };
        left = left.saturating_sub(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if solid.contains(hash) {
            shapes.insert(*hash, shape(&bytes));
        }
    }
    for (hash, shape) in own_names.iter().zip(&own_shapes) {
        keep(own, hash, shape)?;
    }
    let kept: BTreeSet<String> = named.iter().chain(&own_names).map(name).collect();
    for entry in std::fs::read_dir(own).map_err(say)? {
        let entry = entry.map_err(say)?;
        if !entry.file_name().to_str().is_some_and(|n| kept.contains(n)) {
            match std::fs::remove_file(entry.path()) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(format!("{}: {e}", entry.path().display())),
                _ => (),
            }
        }
    }
    let shapes = index.geometries.iter().map(|hash| shapes.get(hash).copied().flatten()).collect();
    // A cooker of before this file wrote none, and then no finish is known.
    let limit = u64::try_from(ludus_level::MAX_BYTES).map_err(|e| e.to_string())?;
    let surfaces = match cooked.read(SURFACES, limit) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| format!("{SURFACES}: not text"))?;
            Surfaces::read(&text).map_err(|e| format!("{SURFACES}: {e}"))?
        }
        Err(_) => Surfaces::default(),
    };
    Ok(Taken { index, assets: own.to_path_buf(), shapes, tools: Tools { cube, cone, ring }, surfaces })
}
