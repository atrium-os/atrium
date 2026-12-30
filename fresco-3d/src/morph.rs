//! Morph targets: a mesh that changes shape by weights.
//!
//! A mesh's targets are a blob in the title's asset store. For each target
//! it holds the vertices the target moves, how far, and how their normals
//! change. A [`MORPH`] record names a geometry, its targets and a number of
//! weights; a model, a skinned model or a batch may name the morph where it
//! would name the geometry. What it then draws is the published rule
//! ([`Targets::applied`]): each position is the geometry's plus, over the
//! targets in their order, the weight times the target's change, and each
//! normal likewise. A pose moves the result, as it would the geometry.

use super::*;

/// The targets of a mesh, named in the title's asset store by the SHA-256
/// of their cooked bytes: [`TargetsAssetParams`].
pub const TARGETS_ASSET: u32 = 0x101c;
/// A geometry with its targets, each at a weight: [`MorphParams`]. The
/// weights arrive in [`DATA`] records, stream [`STREAM_ROWS`], and a
/// [`ROWS`] record replaces weights it already has.
pub const MORPH: u32 = 0x101d;
pub const MORPH_WEIGHT_BYTES: usize = 4;
/// Targets one mesh may have.
pub const MAX_TARGETS: u32 = 128;
/// The most a weight may be, either way.
pub const MAX_WEIGHT: f32 = 16.0;
/// Changed vertices one scene's morphs may hold, counting every target of
/// each morph: what a commit that changes every weight has to add up.
pub const MAX_SCENE_DELTAS: usize = 1 << 22;

/// Cooked targets, little-endian and with nothing after:
///
/// ```text
/// "LUDUSMOR"  u32 format (1)  u32 vertices  u32 targets  u32 streams
/// targets × { u32 count, count × u32 vertex (rising),
///             count × 3×f32 change of position,
///             count × 3×f32 change of normal (if HAS_NORMALS) }
/// ```
pub const COOKED_TARGETS_MAGIC: [u8; 8] = *b"LUDUSMOR";
pub const COOKED_TARGETS_HEADER: usize = 24;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TargetsAssetParams {
    pub hash: [u8; 32],
}

/// What a [`MORPH`] record carries: a geometry node, a targets node, and
/// how many weights follow, one for each target.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MorphParams {
    pub geometry: u32,
    pub targets: u32,
    pub weights: u32,
}

/// One target: the vertices it moves, in rising order, and their changes
/// at a weight of one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Target {
    pub vertices: Vec<u32>,
    pub positions: Vec<[f32; 3]>,
    /// As many as `vertices`, or none if the targets change no normals.
    pub normals: Vec<[f32; 3]>,
}

/// The targets of a mesh of `vertices` vertices.
#[derive(Clone, Debug)]
pub struct Targets {
    pub asset: [u8; 32],
    pub vertices: u32,
    /// Whether they change normals.
    pub normals: bool,
    pub targets: Vec<Target>,
}

/// Write the cooked form of a mesh's targets. `Err` if a reader would
/// refuse it.
pub fn cook_targets(vertices: u32, targets: &[Target], normals: bool) -> Result<Vec<u8>, &'static str> {
    let mut out = COOKED_TARGETS_MAGIC.to_vec();
    let count = u32::try_from(targets.len()).map_err(|_| "capacity")?;
    for word in [1, vertices, count, u32::from(if normals { HAS_NORMALS } else { 0 })] {
        out.extend(word.to_le_bytes());
    }
    for target in targets {
        let moved = target.vertices.len();
        if target.positions.len() != moved || target.normals.len() != if normals { moved } else { 0 } {
            return Err("invalid");
        }
        out.extend(u32::try_from(moved).map_err(|_| "capacity")?.to_le_bytes());
        out.extend(target.vertices.iter().flat_map(|v| v.to_le_bytes()));
        out.extend(target.positions.iter().chain(&target.normals).flatten().flat_map(|v| v.to_le_bytes()));
    }
    Targets::from_cooked(&out, [0; 32])?;
    Ok(out)
}

fn floats(bytes: &[u8], bound: f32) -> Result<Vec<[f32; 3]>, &'static str> {
    let mut out = Vec::with_capacity(bytes.len() / 12);
    for element in bytes.chunks_exact(12) {
        let mut row = [0f32; 3];
        for (slot, chunk) in row.iter_mut().zip(element.chunks_exact(4)) {
            let value = f32::from_le_bytes(chunk.try_into().map_err(|_| "invalid")?);
            // `abs() <= bound` is false for a NaN.
            if !(value.abs() <= bound) {
                return Err("invalid");
            }
            *slot = value;
        }
        out.push(row);
    }
    Ok(out)
}

impl Targets {
    /// Check and take cooked targets whose bytes already matched `hash`.
    pub fn from_cooked(bytes: &[u8], hash: [u8; 32]) -> Result<Self, &'static str> {
        let mut rest = bytes;
        let mut take = |n: usize| -> Result<&[u8], &'static str> {
            let (head, tail) = rest.split_at_checked(n).ok_or("invalid")?;
            rest = tail;
            Ok(head)
        };
        let word = |bytes: &[u8]| bytes.try_into().map(u32::from_le_bytes).map_err(|_| "invalid");
        if take(8)? != COOKED_TARGETS_MAGIC || word(take(4)?)? != 1 {
            return Err("invalid");
        }
        let (vertices, count, streams) = (word(take(4)?)?, word(take(4)?)?, word(take(4)?)?);
        let normals = match streams {
            0 => false,
            s if s == u32::from(HAS_NORMALS) => true,
            _ => return Err("invalid"),
        };
        if vertices < 3 || !(1..=MAX_TARGETS).contains(&count) {
            return Err("invalid");
        }
        let mut targets = Vec::new();
        for _ in 0..count {
            let moved = usize::try_from(word(take(4)?)?).map_err(|_| "invalid")?;
            // What is left of the bytes bounds each read before it allocates.
            let wide = moved.checked_mul(12).ok_or("invalid")?;
            let numbers = take(moved.checked_mul(4).ok_or("invalid")?)?;
            let mut held = Vec::with_capacity(moved);
            for chunk in numbers.chunks_exact(4) {
                let vertex = word(chunk)?;
                if vertex >= vertices || held.last().is_some_and(|last| *last >= vertex) {
                    return Err("invalid");
                }
                held.push(vertex);
            }
            targets.push(Target {
                vertices: held,
                positions: floats(take(wide)?, 1e6)?,
                normals: if normals { floats(take(wide)?, MAX_NORMAL)? } else { Vec::new() },
            });
        }
        if !rest.is_empty() {
            return Err("invalid");
        }
        Ok(Self { asset: hash, vertices, normals, targets })
    }

    /// The changed vertices of all its targets.
    pub fn deltas(&self) -> usize {
        self.targets.iter().map(|target| target.vertices.len()).sum()
    }

    pub(crate) fn charge(&self) -> usize {
        let each = if self.normals { 28 } else { 16 };
        128usize
            .saturating_add(self.targets.len().saturating_mul(128))
            .saturating_add(self.deltas().saturating_mul(each))
    }

    /// Whether these are targets of a mesh like `geometry`.
    pub(crate) fn fit(&self, geometry: &Geometry) -> bool {
        self.vertices == geometry.declared.vertices
            && (!self.normals || geometry.declared.streams & HAS_NORMALS != 0)
    }

    /// `geometry` with each target added at its weight, in the targets'
    /// order. A part of a position further out than a mesh's may be is
    /// brought back to that bound, and a part of a normal likewise. `None`
    /// if the targets are not this mesh's.
    pub fn applied(&self, geometry: &Geometry, weights: &[f32]) -> Option<Geometry> {
        if !self.fit(geometry) || weights.len() != self.targets.len() {
            return None;
        }
        let mut out = Geometry { asset: None, ..geometry.clone() };
        for (target, &weight) in self.targets.iter().zip(weights) {
            if weight == 0.0 {
                continue;
            }
            for (into, changes) in [(&mut out.positions, &target.positions), (&mut out.normals, &target.normals)] {
                for (&vertex, change) in target.vertices.iter().zip(changes) {
                    let held = into.get_mut(usize::try_from(vertex).ok()?)?;
                    for (part, change) in held.iter_mut().zip(change) {
                        *part += weight * change;
                    }
                }
            }
        }
        for (held, bound) in [(&mut out.positions, 1e6), (&mut out.normals, MAX_NORMAL)] {
            held.iter_mut().flatten().for_each(|part| *part = part.clamp(-bound, bound));
        }
        Some(out)
    }
}

/// What a morph last came to: the geometry and the targets it was made
/// from, and the mesh.
type Made = (Arc<Geometry>, Arc<Targets>, Arc<Geometry>);

/// A retained morph: its declaration and the weights received so far.
#[derive(Debug)]
pub struct Morph {
    pub declared: MorphParams,
    pub weights: Vec<f32>,
    /// Kept so that one set of weights is added up once, however many
    /// models draw it and however often its scene is resolved.
    made: std::sync::Mutex<Option<Made>>,
}

impl Morph {
    pub(crate) fn declare(declared: MorphParams) -> Result<Self, &'static str> {
        if !(1..=MAX_TARGETS).contains(&declared.weights) {
            return Err("invalid");
        }
        Ok(Self { declared, weights: Vec::new(), made: Default::default() })
    }

    /// The same morph for new weights to be written to.
    pub(crate) fn edited(&self) -> Self {
        Self { declared: self.declared.clone(), weights: self.weights.clone(), made: Default::default() }
    }

    /// Its own bytes. The mesh it makes is counted by [`Session`], which
    /// knows the geometry.
    pub(crate) fn charge(&self) -> usize {
        128usize.saturating_add((self.declared.weights as usize).saturating_mul(MORPH_WEIGHT_BYTES))
    }

    pub(crate) fn complete(&self) -> bool {
        self.weights.len() == self.declared.weights as usize
    }

    fn parse(bytes: &[u8]) -> Result<Vec<f32>, &'static str> {
        if bytes.is_empty() || bytes.len() % MORPH_WEIGHT_BYTES != 0 {
            return Err("invalid");
        }
        bytes
            .chunks_exact(MORPH_WEIGHT_BYTES)
            .map(|chunk| {
                let weight = f32::from_le_bytes(chunk.try_into().map_err(|_| "invalid")?);
                // False for a NaN.
                if weight.abs() <= MAX_WEIGHT { Ok(weight) } else { Err("invalid") }
            })
            .collect()
    }

    /// Append weights, in order, up to the declared count.
    pub(crate) fn append(&mut self, stream: u8, bytes: &[u8]) -> Result<(), &'static str> {
        let weights = Self::parse(bytes)?;
        let left = (self.declared.weights as usize).saturating_sub(self.weights.len());
        if stream != STREAM_ROWS || weights.len() > left {
            return Err("invalid");
        }
        self.weights.extend(weights);
        self.made = Default::default();
        Ok(())
    }

    /// Replace weights from `first`, all of which it already has.
    pub(crate) fn write(&mut self, first: u32, bytes: &[u8]) -> Result<(), &'static str> {
        let weights = Self::parse(bytes)?;
        let first = usize::try_from(first).map_err(|_| "invalid")?;
        let end = first.checked_add(weights.len()).ok_or("invalid")?;
        self.weights.get_mut(first..end).ok_or("invalid")?.copy_from_slice(&weights);
        self.made = Default::default();
        Ok(())
    }

    pub(crate) fn to_wire(&self) -> Vec<u8> {
        self.weights.iter().flat_map(|weight| weight.to_le_bytes()).collect()
    }

    /// The mesh these weights make of `geometry`: itself while every
    /// weight is zero, and otherwise one that stays the same `Arc` until a
    /// weight, the geometry or the targets change.
    pub(crate) fn mesh(&self, geometry: &Arc<Geometry>, targets: &Arc<Targets>) -> Result<Arc<Geometry>, &'static str> {
        if !self.complete() || !targets.fit(geometry) || self.weights.len() != targets.targets.len() {
            return Err("invalid");
        }
        if self.weights.iter().all(|weight| *weight == 0.0) {
            return Ok(geometry.clone());
        }
        let mut made = self.made.lock().map_err(|_| "unavailable")?;
        if let Some((from, by, mesh)) = made.as_ref() {
            if Arc::ptr_eq(from, geometry) && Arc::ptr_eq(by, targets) {
                return Ok(mesh.clone());
            }
        }
        let mesh = Arc::new(targets.applied(geometry, &self.weights).ok_or("invalid")?);
        *made = Some((geometry.clone(), targets.clone(), mesh.clone()));
        Ok(mesh)
    }
}
