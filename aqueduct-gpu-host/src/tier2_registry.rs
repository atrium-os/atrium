//! Tier-2 shader registry.
//!
//! Bridges the wire protocol's per-session shader-upload
//! flow to atrium-spv-loader's AOT compile + dlopen
//! pipeline. When the eventual `Tier2Backend` lands
//! (Phase 2 v5d+), each session will own one of these
//! and call [`Tier2Registry::register`] inside its
//! `handle_shader_upload` path; the resulting
//! `Tier2ShaderId` becomes the daemon-side resource id
//! that pipeline + draw ops look up to find the actual
//! compiled `atrium_fs_main` / `atrium_vs_main` function
//! pointers.
//!
//! This commit lands the registry as a standalone
//! primitive that exercises the full atrium-spv pipeline
//! end-to-end inside the aqueduct-gpu-host crate
//! (frontend → backend → loader → dlopen → call). The
//! plumbing into `Session::handle_shader_upload` lands
//! in a follow-up step once the wire ops for "give me
//! a Tier-2-compiled shader" are finalised.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use atrium_spv_loader::{LoadError, LoaderConfig, LoadedShader, ShaderCache};
use atrium_spv_runtime::{TexDesc, UNIFORMS_DESC_BASE};
use rayon::prelude::*;
use crate::tier2_backend::TargetKind;

/// Rasterizer tile size in pixels (R.6+).  8x8 tiles fit 64
/// pixels per tile, comfortably in L1 even with depth +
/// varying + colour state; matches common software-
/// rasterizer choices (Mesa llvmpipe, WARP).  Also the
/// per-stripe height used by R.7's per-stripe parallelism.
const TILE_SIZE: i32 = 8;

/// Daemon-side id for a registered Tier-2 shader.
///
/// Newtype around a `u64` so we never confuse it with
/// the wire-protocol's `ResourceId` (which is namespaced
/// to the ICD runtime). The registry's internal counter
/// is opaque to callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tier2ShaderId(pub u64);

/// Registry of Tier-2-compiled shaders, keyed by content
/// hash. Internally wraps an atrium-spv-loader
/// [`ShaderCache`] (which does the SHA-256 keyed
/// .dylib/.so caching to disk).
pub struct Tier2Registry {
    cache: Arc<ShaderCache>,
    /// hash → assigned Tier2ShaderId. Lets repeat uploads
    /// of the same SPIR-V map to the same id without
    /// re-invoking the compiler.
    by_hash: Mutex<HashMap<String, Tier2ShaderId>>,
    /// Tier2ShaderId → loaded shader. Strong references
    /// keep the dlopened library alive for the registry's
    /// lifetime.
    by_id: Mutex<HashMap<Tier2ShaderId, Arc<LoadedShader>>>,
    /// Tier2ShaderId → raw SPIR-V bytes that produced it.
    /// Used by the daemon to re-compile with
    /// `VkSpecializationInfo`-style overrides at pipeline-
    /// create time without re-uploading the module.
    spirv_by_id: Mutex<HashMap<Tier2ShaderId, Arc<Vec<u8>>>>,
    /// Per-shader varying-output byte total, derived from the SPIR-V (the
    /// frontend's authoritative count, not a client-supplied value).
    /// Computed lazily on first query and cached. For a VS this is the
    /// per-vertex interpolant stride the rasterizer must size `in_varyings`
    /// to; `None` once computed-and-found-to-be-0 is stored as `Some(0)`.
    varying_bytes_by_id: Mutex<HashMap<Tier2ShaderId, u32>>,
    /// Per-shader "pixel-invariant FS" flag (lazy, cached): true when the FS
    /// output is the same for every pixel of a draw — no varying inputs, no
    /// `LoadBuiltin` (FragCoord / FrontFacing / PrimitiveId / …), no
    /// derivatives. Such an FS depends only on uniforms/push (per-draw
    /// constant), so the rasterizer can call it ONCE per draw and reuse the
    /// colour instead of per pixel — the const-fill fast path.
    pixel_invariant_by_id: Mutex<HashMap<Tier2ShaderId, bool>>,
    /// Per-shader "texture-blit FS" classification (lazy, cached): `Some(B)`
    /// when the FS is a pure passthrough sample — output == the result of one
    /// `ImageSample` of binding `B` at the sole input UV varying, with no
    /// modulation (no arithmetic / swizzle / builtins). Such a draw is a
    /// glyph/sprite blit; the textured-rect fast path inlines the sample.
    texblit_by_id: Mutex<HashMap<Tier2ShaderId, bool>>,
    /// Per-FS `discard` use (lazy, cached): see [`Self::fs_discards`].
    discards_by_id: Mutex<HashMap<Tier2ShaderId, bool>>,
    /// Per-shader use of the fragment descriptor table (lazy, cached),
    /// read from the SPIR-V: see [`FsTableUse`].
    fs_table_by_id: Mutex<HashMap<Tier2ShaderId, Option<FsTableUse>>>,
    /// Per-shader colour attachments a fragment shader writes (lazy,
    /// cached): bit L for an output at Location L.
    fs_color_slots_by_id: Mutex<HashMap<Tier2ShaderId, u8>>,
    /// Per-FS `Flat` input lanes (lazy, cached): see [`Self::fs_flat_lanes`].
    fs_input_bytes_by_id: Mutex<HashMap<Tier2ShaderId, u32>>,
    fs_flat_lanes_by_id: Mutex<HashMap<Tier2ShaderId, Arc<[usize]>>>,
    /// Per-shader varying places (lazy, cached): see [`Self::varying_places`].
    varying_places_by_id: Mutex<HashMap<Tier2ShaderId, VaryingPlaces>>,
    /// Per-FS image slots (lazy, cached): see [`Self::fs_image_slots`].
    fs_image_slots_by_id: Mutex<HashMap<Tier2ShaderId, Option<Arc<atrium_spv_ir::ImageSlots>>>>,
    /// Per-VS input records (lazy, cached): see [`Self::vs_inputs`].
    vs_inputs_by_id: Mutex<HashMap<Tier2ShaderId, Option<Arc<[VsInput]>>>>,
    /// Per shader id: each graphics stage's uniform blocks in the order
    /// its code reads them (see [`Tier2Registry::uniform_blocks`]).
    uniform_blocks_by_id: Mutex<HashMap<Tier2ShaderId, Arc<StageUniformBlocks>>>,
    /// Monotonic id allocator.
    next_id: Mutex<u64>,
}

/// Most bytes of Location varyings between the stages: a vertex shader's
/// outputs and the reach of a fragment shader's inputs (the driver's
/// `maxVertexOutputComponents` and `maxFragmentInputComponents`, 64 each).
/// The rasterizer's per-vertex capture holds this much.
pub const MAX_VARYING_BYTES: u32 = 256;

/// Where a shader keeps each of its varyings: location, byte offset and
/// bytes. `None` when that can't be told by location.
type VaryingPlaces = Option<Arc<[(u32, usize, usize)]>>;

/// The Location outputs of a vertex shader or inputs of a fragment shader.
/// `None` for a module of several stages, whose lists are mixed, and for
/// one with two varyings at one location (`component`).
fn varying_places_of(m: &atrium_spv_ir::Module) -> VaryingPlaces {
    let [entry] = m.entry_points.as_slice() else { return None };
    let mut places: Vec<(u32, usize, usize)> = match entry.stage {
        atrium_spv_ir::ShaderStage::Vertex => m.varyings.iter()
            .map(|v| (v.location, v.offset as usize, ir_type_bytes(&v.ty) as usize))
            .collect(),
        atrium_spv_ir::ShaderStage::Fragment => m.vertex_inputs.iter()
            .map(|v| (v.location, v.offset as usize, ir_type_bytes(&v.ty) as usize))
            .collect(),
        _ => return None,
    };
    places.sort_unstable();
    if places.windows(2).any(|w| w[0].0 == w[1].0) {
        return None;
    }
    Some(places.into())
}

/// Puts one vertex's varyings where the fragment shader reads them. Each
/// shader packs its own varyings in location order, so where the fragment
/// shader leaves out one the vertex shader writes, the later ones stand at
/// other offsets. An input the vertex shader doesn't write reads zeros.
fn place_varyings(vs: &VaryingPlaces, fs: &VaryingPlaces, block: &mut [u8]) {
    let (Some(vs), Some(fs)) = (vs, fs) else { return };
    let written = |location: u32| vs.iter().find(|v| v.0 == location);
    if fs.iter().all(|f| written(f.0).is_some_and(|v| v.1 == f.1 && v.2 >= f.2)) {
        return;
    }
    let mut placed = [0u8; MAX_VARYING_BYTES as usize];
    for &(location, to, bytes) in fs.iter() {
        let Some(&(_, from, has)) = written(location) else { continue };
        let bytes = bytes.min(has);
        // Registration bounds both offsets to `MAX_VARYING_BYTES`, and a
        // block holds what both shaders name.
        let (to, from) = (placed.get_mut(to..to + bytes), block.get(from..from + bytes));
        debug_assert!(to.is_some() && from.is_some(), "a varying past its block");
        if let (Some(to), Some(from)) = (to, from) {
            to.copy_from_slice(from);
        }
    }
    block.fill(0);
    let n = block.len().min(placed.len());
    block[..n].copy_from_slice(&placed[..n]);
}

/// Each graphics stage's uniform blocks, in the order its code reads them.
#[derive(Debug, Default)]
pub struct StageUniformBlocks(Vec<(atrium_spv_ir::ShaderStage, Vec<(u32, u32)>)>);

fn stage_uniform_blocks(m: &atrium_spv_ir::Module) -> StageUniformBlocks {
    StageUniformBlocks(m.entry_points.iter()
        .filter(|e| matches!(e.stage,
            atrium_spv_ir::ShaderStage::Vertex | atrium_spv_ir::ShaderStage::Fragment))
        .filter_map(|e| m.functions.get(e.function_index)
            .map(|f| (e.stage, f.uniform_block_order())))
        .collect())
}

/// Bytes a fragment shader's Location inputs reach (offset + size of the
/// furthest), from its module; 0 for a module with no fragment entry.
fn fs_input_reach(m: &atrium_spv_ir::Module) -> u32 {
    if !m.entry_points.iter().any(|e| e.stage == atrium_spv_ir::ShaderStage::Fragment) {
        return 0;
    }
    m.vertex_inputs.iter()
        .map(|v| v.offset.saturating_add(ir_type_bytes(&v.ty)))
        .max()
        .unwrap_or(0)
}

/// Most descriptor-table slots (highest image binding + 1) a fragment
/// shader may read.
pub(crate) const FS_TABLE_MAX_SLOTS: u32 = 1024;

/// [`Tier2Registry::fs_table_use`] for a module: `None` when its fragment
/// `uniforms` argument is a plain uniform block. A module that does not
/// translate counts as taking derivatives with no slots, which still gets
/// it a table of valid helper pointers (it would not compile either).
fn fs_table_use_of(spirv: &[u8]) -> Option<FsTableUse> {
    let Ok(mut m) = atrium_spv_frontend::translate(spirv) else {
        return Some(FsTableUse { derivatives: true, slots: 0 });
    };
    // Slots as the compiled code numbers them (`fs_image_slots`); a module
    // the pass refuses was not compiled and draws nothing.
    let _ = atrium_spv_ir::assign_cpu_image_slots(&mut m);
    let mut table = false;
    let mut derivatives = false;
    let mut slots = 0u32;
    for f in &m.functions {
        table |= f.fs_uniforms_is_descriptor_table();
        for i in f.blocks.values().flat_map(|b| &b.insts) {
            match i.op {
                atrium_spv_ir::Op::Derivative { .. } => derivatives = true,
                atrium_spv_ir::Op::ImageHandle { binding, .. }
                | atrium_spv_ir::Op::ImageHandleIndexed { binding, .. } => {
                    slots = slots.max(binding.saturating_add(1));
                }
                _ => {}
            }
        }
    }
    table.then_some(FsTableUse { derivatives, slots })
}

/// What a fragment shader reads through its descriptor table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsTableUse {
    /// It takes screen-space derivatives (quad re-execution, helper 9).
    pub derivatives: bool,
    /// Highest image binding it reads, plus one: the slots the table must
    /// hold valid descriptors for.
    pub slots: u32,
}

impl Tier2Registry {
    /// Construct a registry backed by the given loader
    /// config. The config supplies the on-disk cache
    /// directory and the path to the `atrium-spv-compile`
    /// helper binary.
    pub fn new(config: LoaderConfig) -> Self {
        Self {
            cache: Arc::new(ShaderCache::new(config)),
            by_hash: Mutex::new(HashMap::new()),
            by_id: Mutex::new(HashMap::new()),
            spirv_by_id: Mutex::new(HashMap::new()),
            varying_bytes_by_id: Mutex::new(HashMap::new()),
            pixel_invariant_by_id: Mutex::new(HashMap::new()),
            texblit_by_id: Mutex::new(HashMap::new()),
            discards_by_id: Mutex::new(HashMap::new()),
            fs_table_by_id: Mutex::new(HashMap::new()),
            fs_color_slots_by_id: Mutex::new(HashMap::new()),
            fs_flat_lanes_by_id: Mutex::new(HashMap::new()),
            varying_places_by_id: Mutex::new(HashMap::new()),
            fs_image_slots_by_id: Mutex::new(HashMap::new()),
            vs_inputs_by_id: Mutex::new(HashMap::new()),
            uniform_blocks_by_id: Mutex::new(HashMap::new()),
            fs_input_bytes_by_id: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
        }
    }

    /// Register a SPIR-V module. Compiles it via the
    /// underlying loader (cache miss → spawn the compiler
    /// subprocess), dlopens the result, and returns an
    /// opaque id usable for later lookups.
    ///
    /// Idempotent: re-registering the same bytes returns
    /// the same id without recompiling.
    pub fn register(&self, spirv: &[u8]) -> Result<Tier2ShaderId, LoadError> {
        self.register_with_spec_overrides(spirv, &[])
    }

    /// Register a SPIR-V module specialised by `overrides`
    /// (the `VkSpecializationInfo`-style host substitutions
    /// for `OpSpecConstant`s).  Same (spirv, overrides)
    /// returns the same id; different override sets get
    /// distinct ids backed by distinct compiled artifacts.
    pub fn register_with_spec_overrides(
        &self,
        spirv: &[u8],
        overrides: &[(u32, u32)],
    ) -> Result<Tier2ShaderId, LoadError> {
        let hash = ShaderCache::hash_with_spec_overrides(spirv, overrides);
        if let Some(id) = self.by_hash.lock().unwrap_or_else(PoisonError::into_inner).get(&hash).copied() {
            return Ok(id);
        }
        // The daemon builds a descriptor table of this many slots for each
        // draw: a module asking for more is refused here, before any draw.
        let table = fs_table_use_of(spirv);
        if let Some(u) = table.filter(|u| u.slots > FS_TABLE_MAX_SLOTS) {
            return Err(LoadError::Unsupported(format!(
                "fragment shader reads image binding {} (at most {} slots)",
                u.slots - 1, FS_TABLE_MAX_SLOTS)));
        }
        // The varyings must fit the rasterizer's per-vertex capture and the
        // block it hands the fragment shader.
        // A module these checks can't read is refused: an unread bound is
        // not a met one.
        {
            let m = atrium_spv_frontend::translate(spirv).map_err(|e|
                LoadError::Unsupported(format!("shader not readable: {e}")))?;
            let out = m.functions.first().map_or(0, |f| f.varying_output_bytes);
            let fragment = m.entry_points.iter()
                .any(|e| e.stage == atrium_spv_ir::ShaderStage::Fragment);
            if !fragment && out > MAX_VARYING_BYTES {
                return Err(LoadError::Unsupported(format!(
                    "vertex outputs of {out} bytes (at most {MAX_VARYING_BYTES})")));
            }
            for (stage, blocks) in stage_uniform_blocks(&m).0 {
                if blocks.len() > atrium_spv_ir::MAX_STAGE_UNIFORM_BLOCKS as usize {
                    return Err(LoadError::Unsupported(format!(
                        "{stage:?} stage reads {} uniform blocks (at most {})",
                        blocks.len(), atrium_spv_ir::MAX_STAGE_UNIFORM_BLOCKS)));
                }
            }
            if m.entry_points.len() == 1 && varying_places_of(&m).is_none()
                && m.entry_points[0].stage != atrium_spv_ir::ShaderStage::Compute
            {
                log::warn!("a shader has two varyings at one location: they reach the next \
                            stage only if both stages pack theirs alike");
            }
            let reach = fs_input_reach(&m);
            if reach > MAX_VARYING_BYTES {
                return Err(LoadError::Unsupported(format!(
                    "fragment inputs reaching {reach} bytes (at most {MAX_VARYING_BYTES})")));
            }
        }
        let loaded = self.cache
            .load_or_compile_with_spec_overrides(spirv, overrides)?;
        let id = {
            let mut n = self.next_id.lock().unwrap_or_else(PoisonError::into_inner);
            let id = Tier2ShaderId(*n);
            *n += 1;
            id
        };
        self.by_hash.lock().unwrap_or_else(PoisonError::into_inner).insert(hash, id);
        self.by_id.lock().unwrap_or_else(PoisonError::into_inner).insert(id, loaded);
        self.spirv_by_id.lock().unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::new(spirv.to_vec()));
        self.fs_table_by_id.lock().unwrap_or_else(PoisonError::into_inner).insert(id, table);
        Ok(id)
    }

    /// Retrieve the SPIR-V bytes that produced this shader
    /// id, if still registered.  Used by the daemon at
    /// pipeline-create time to specialise an already-uploaded
    /// shader against host-supplied spec-constant overrides
    /// without the ICD re-sending the module.
    pub fn get_spirv(&self, id: Tier2ShaderId) -> Option<Arc<Vec<u8>>> {
        self.spirv_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id).cloned()
    }

    /// The total bytes of Location-decorated `Output` varyings this shader
    /// writes — derived from the SPIR-V itself, so it is authoritative and
    /// does not depend on a client-supplied count. For a VS this is the
    /// per-vertex interpolant stride; the daemon uses it to size the FS's
    /// `in_varyings` (and to decide the null-varying fast path). Computed
    /// lazily and cached. `None` if the id was never registered or its SPIR-V
    /// no longer fails to translate.
    pub fn vs_varying_bytes(&self, id: Tier2ShaderId) -> Option<u32> {
        if let Some(&b) = self.varying_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return Some(b);
        }
        let spirv = self.get_spirv(id)?;
        // Re-run the frontend (cheap vs. the full compile; one-time per
        // shader) purely to read its reflected varying total. A shader that
        // failed to translate would never have compiled either, so treat a
        // translate error as 0 varyings rather than propagating it here.
        let bytes = atrium_spv_frontend::translate(&spirv)
            .ok()
            .and_then(|m| m.functions.into_iter().next())
            .map(|f| f.varying_output_bytes)
            .unwrap_or(0);
        self.cache_if_held(&self.varying_bytes_by_id, id, bytes);
        Some(bytes)
    }

    /// Whether this FS is **pixel-invariant** — its output is identical for
    /// every pixel of a draw, so the rasterizer can evaluate it once and
    /// reuse the colour (the const-fill fast path) instead of calling it per
    /// pixel. True iff no function reads a varying input, a builtin
    /// (`LoadBuiltin` — FragCoord etc.), or a derivative. Lazy + cached.
    /// Conservatively `false` if the SPIR-V can't be re-translated.
    pub fn fs_pixel_invariant(&self, id: Tier2ShaderId) -> bool {
        if let Some(&b) = self.pixel_invariant_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return b;
        }
        let invariant = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .map(|m| m.functions.iter().all(|f| {
                f.input_varying_byte_offset.is_empty()
                    && f.blocks.values().all(|b| b.insts.iter().all(|i| !matches!(i.op,
                        atrium_spv_ir::Op::LoadBuiltin(_)
                        | atrium_spv_ir::Op::Derivative { .. }
                        | atrium_spv_ir::Op::DPdx(_) | atrium_spv_ir::Op::DPdy(_)
                        | atrium_spv_ir::Op::Fwidth(_))))
            }))
            .unwrap_or(false);
        self.cache_if_held(&self.pixel_invariant_by_id, id, invariant);
        invariant
    }

    /// How this FS uses its descriptor table, from its own SPIR-V: `None`
    /// when its `uniforms` argument is a plain uniform block. The daemon
    /// builds the table from this, not from what the client says, since
    /// the shader calls through the table's pointers. A module that no
    /// longer translates counts as taking derivatives with no slots, which
    /// still gets it a table of valid helper pointers.
    pub fn fs_table_use(&self, id: Tier2ShaderId) -> Option<FsTableUse> {
        if let Some(&u) = self.fs_table_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return u;
        }
        let usage = match self.get_spirv(id) {
            Some(spirv) => fs_table_use_of(&spirv),
            None => Some(FsTableUse { derivatives: true, slots: 0 }),
        };
        self.cache_if_held(&self.fs_table_by_id, id, usage);
        usage
    }

    /// The colour attachments this FS writes, from its own SPIR-V: bit L
    /// set for an output at Location L. An attachment with no output
    /// keeps what it held. All bits when the module does not translate
    /// or has no fragment entry point.
    pub fn fs_color_slots(&self, id: Tier2ShaderId) -> u8 {
        if let Some(&m) = self.fs_color_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return m;
        }
        let mask = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .filter(|m| m.entry_points.iter()
                .any(|e| e.stage == atrium_spv_ir::ShaderStage::Fragment))
            .map_or(u8::MAX, |m| m.varyings.iter()
                .filter(|v| v.location < 8)
                .fold(0u8, |acc, v| acc | (1 << v.location)));
        self.cache_if_held(&self.fs_color_slots_by_id, id, mask);
        mask
    }

    /// Bytes of interpolated varyings this FS reads: the reach of its
    /// Location inputs, from its own SPIR-V (at most [`MAX_VARYING_BYTES`],
    /// refused at registration otherwise). The daemon hands the shader at
    /// least this many, zero past what the vertex shader wrote.
    pub fn fs_input_bytes(&self, id: Tier2ShaderId) -> u32 {
        if let Some(&b) = self.fs_input_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return b;
        }
        let bytes = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .map_or(0, |m| fs_input_reach(&m))
            .min(MAX_VARYING_BYTES);
        self.cache_if_held(&self.fs_input_bytes_by_id, id, bytes);
        bytes
    }

    /// The 4-byte varying lanes this FS reads through `Flat` inputs, from
    /// its own SPIR-V. The rasterizer hands those lanes to the FS as the
    /// provoking vertex's bits, never interpolated. Empty when the module
    /// does not translate or has no fragment entry point.
    pub fn fs_flat_lanes(&self, id: Tier2ShaderId) -> Arc<[usize]> {
        if let Some(l) = self.fs_flat_lanes_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return Arc::clone(l);
        }
        let lanes: Arc<[usize]> = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .filter(|m| m.entry_points.iter()
                .any(|e| e.stage == atrium_spv_ir::ShaderStage::Fragment))
            .map(|m| {
                let mut lanes: Vec<usize> = m.vertex_inputs.iter()
                    .filter(|v| v.flat)
                    .flat_map(|v| {
                        let first = (v.offset / 4) as usize;
                        let count = (ir_type_bytes(&v.ty) as usize).div_ceil(4);
                        first..first + count
                    })
                    .collect();
                lanes.sort_unstable();
                lanes.dedup();
                lanes
            })
            .unwrap_or_default()
            .into();
        self.cache_if_held(&self.fs_flat_lanes_by_id, id, Arc::clone(&lanes));
        lanes
    }

    /// Where a vertex shader writes, or a fragment shader reads, each
    /// varying, from its own SPIR-V.
    fn varying_places(&self, id: Tier2ShaderId) -> VaryingPlaces {
        if let Some(p) = self.varying_places_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return p.clone();
        }
        let places = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .and_then(|m| varying_places_of(&m));
        self.cache_if_held(&self.varying_places_by_id, id, places.clone());
        places
    }

    /// Which bound image fills each slot of this fragment shader's
    /// descriptor table, from its own SPIR-V and the same pass the
    /// compiler ran (`atrium_spv_ir::assign_cpu_image_slots`). `None`, and
    /// the draw is refused, when the module does not translate or the
    /// pass refuses it.
    pub fn fs_image_slots(&self, id: Tier2ShaderId) -> Option<Arc<atrium_spv_ir::ImageSlots>> {
        if let Some(l) = self.fs_image_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return l.clone();
        }
        let slots = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .and_then(|mut m| atrium_spv_ir::assign_cpu_image_slots(&mut m).ok())
            .map(Arc::new);
        self.cache_if_held(&self.fs_image_slots_by_id, id, slots.clone());
        slots
    }

    /// Where a vertex shader's compiled code reads each of its Location
    /// inputs in one vertex's record, from its own SPIR-V, in Location
    /// order. Vertex assembly packs a vertex to exactly this layout, so
    /// an input the pipeline gives no attribute reads zeros, never the
    /// next input's or the next vertex's bytes. `None`, and the draw is
    /// refused, when the module does not translate, has no vertex entry
    /// point, or its inputs are not what the driver offers (see
    /// `checked_vs_inputs`). An empty layout is a vertex shader with no
    /// Location inputs.
    pub fn vs_inputs(&self, id: Tier2ShaderId) -> Option<Arc<[VsInput]>> {
        if let Some(l) = self.vs_inputs_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return l.clone();
        }
        let inputs: Option<Arc<[VsInput]>> = self.get_spirv(id)
            .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
            .filter(|m| m.entry_points.iter()
                .any(|e| e.stage == atrium_spv_ir::ShaderStage::Vertex))
            .and_then(|m| checked_vs_inputs(&m.vertex_inputs))
            .map(Into::into);
        self.cache_if_held(&self.vs_inputs_by_id, id, inputs.clone());
        inputs
    }

    /// Classify an FS as a pure texture BLIT (lazy, cached): output ==
    /// the result of exactly one `ImageSample` of the sole input UV
    /// varying (at byte offset 0), with NO modulation — only descriptor
    /// loads, the sample, and the store.  Any arithmetic, swizzle,
    /// builtin, derivative, second sample, or control flow disqualifies
    /// it (→ keep the general per-pixel path).  Recognises the glyph /
    /// sprite blit so the textured-rect fast path can inline the sample.
    /// The texture *binding* isn't taken from here — the caller uses the
    /// draw's single bound texture.
    pub fn fs_texblit(&self, id: Tier2ShaderId) -> bool {
        if let Some(&b) = self.texblit_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return b;
        }
        let result = self.compute_texblit(id);
        self.cache_if_held(&self.texblit_by_id, id, result);
        result
    }

    /// Whether this fragment shader can `discard` (`OpKill`,
    /// `OpTerminateInvocation` or `OpDemoteToHelperInvocation` in its own
    /// SPIR-V). Such a draw tests and
    /// writes depth after the shader has run, on the per-pixel path,
    /// and drops a fragment whose `out_depth` holds
    /// `FS_DISCARD_DEPTH_BITS`. A module that cannot be walked counts as
    /// discarding: that only costs the fast paths.
    pub fn fs_discards(&self, id: Tier2ShaderId) -> bool {
        if let Some(&b) = self.discards_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            return b;
        }
        let result = self.get_spirv(id).is_none_or(|s| spirv_has_discard(&s));
        self.cache_if_held(&self.discards_by_id, id, result);
        result
    }

    fn compute_texblit(&self, id: Tier2ShaderId) -> bool {
        use atrium_spv_ir::Op;
        let m = match self.get_spirv(id)
            .and_then(|s| atrium_spv_frontend::translate(&s).ok())
        {
            Some(m) => m,
            None => return false,
        };
        let mut n_sample = 0usize;
        let mut n_invarying = 0usize;
        for f in &m.functions {
            n_invarying += f.input_varying_byte_offset.len();
            // The sole input varying must be the UV at byte offset 0
            // (so the rasterizer reads it from the first interpolant).
            if f.input_varying_byte_offset.values().any(|&o| o != 0) {
                return false;
            }
            for blk in f.blocks.values() {
                for inst in &blk.insts {
                    let allowed = matches!(inst.op,
                        Op::Load(_) | Op::Store { .. } | Op::AccessChain { .. }
                        | Op::ImageHandle { .. } | Op::CombineSampledImage { .. }
                        | Op::ImageSampleImplicitLod { .. }
                        | Op::Return | Op::ReturnValue(_));
                    if !allowed { return false; }
                    if matches!(inst.op, Op::ImageSampleImplicitLod { .. }) {
                        n_sample += 1;
                    }
                }
            }
        }
        n_sample == 1 && n_invarying == 1
    }

    /// Look up a registered shader. `None` if the id has
    /// never been issued (or was forgotten).
    pub fn get(&self, id: Tier2ShaderId) -> Option<Arc<LoadedShader>> {
        self.by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id).cloned()
    }

    /// Forget a registered shader. The dlopened library
    /// stays alive as long as any other Arc clones exist.
    /// Subsequent `register` of the same bytes will
    /// re-issue a fresh id.
    pub fn forget(&self, id: Tier2ShaderId) {
        if let Some(_loaded) = self.by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id) {
            // Drop the by_hash mapping too (linear search
            // because we don't index the other direction).
            let mut by_hash = self.by_hash.lock().unwrap_or_else(PoisonError::into_inner);
            by_hash.retain(|_h, v| *v != id);
            self.spirv_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.varying_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.pixel_invariant_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.fs_table_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.fs_color_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.fs_input_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.fs_flat_lanes_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.varying_places_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.fs_image_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.vs_inputs_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.texblit_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.discards_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            self.uniform_blocks_by_id.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
        }
    }

    /// How many answers about shaders the registry keeps cached, over all
    /// its per-shader maps (for tests of their bounds).
    #[doc(hidden)]
    pub fn cached_answer_count(&self) -> usize {
        self.varying_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.pixel_invariant_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.fs_table_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.fs_color_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.fs_input_bytes_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.fs_flat_lanes_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.varying_places_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.fs_image_slots_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.vs_inputs_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.texblit_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.discards_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
            + self.uniform_blocks_by_id.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// The uniform blocks `stage` of shader `id` reads, as `(set, binding)`
    /// in the order its compiled code places them (block `k` at `k` times
    /// `UNIFORM_BLOCK_RANGE` in its `uniforms` argument, past the
    /// descriptor table when it has one), from its own SPIR-V. Empty for an
    /// unknown id or a stage the module doesn't have.
    pub fn uniform_blocks(&self, id: Tier2ShaderId, stage: atrium_spv_ir::ShaderStage)
        -> Vec<(u32, u32)>
    {
        let cached = self.uniform_blocks_by_id.lock().unwrap_or_else(PoisonError::into_inner).get(&id).cloned();
        let blocks = match cached {
            Some(b) => b,
            None => {
                let b = Arc::new(self.get_spirv(id)
                    .and_then(|spirv| atrium_spv_frontend::translate(&spirv).ok())
                    .map(|m| stage_uniform_blocks(&m))
                    .unwrap_or_default());
                self.cache_if_held(&self.uniform_blocks_by_id, id, Arc::clone(&b));
                b
            }
        };
        blocks.0.iter().find(|(s, _)| *s == stage).map(|(_, b)| b.clone()).unwrap_or_default()
    }

    /// Caches an answer about `id` only while the registry holds `id`, so
    /// asking about unknown or unregistered ids grows no map. The SPIR-V
    /// map's lock is held across the insert: an unregister that removed
    /// the SPIR-V first finds no entry left behind, and one that comes
    /// after removes this one.
    fn cache_if_held<V>(&self, map: &Mutex<HashMap<Tier2ShaderId, V>>,
                        id: Tier2ShaderId, value: V) {
        let spirv = self.spirv_by_id.lock().unwrap_or_else(PoisonError::into_inner);
        if spirv.contains_key(&id) {
            map.lock().unwrap_or_else(PoisonError::into_inner).insert(id, value);
        }
    }

    /// Render a fragment shader into a flat RGBA8 image
    /// buffer.
    ///
    /// Walks every pixel of a `width × height` image,
    /// invoking `atrium_fs_main` once per pixel with the
    /// supplied push-constant + uniform buffers. The
    /// shader's output `vec4` is converted from float
    /// `[0, 1]` to `u8` (saturating cast) and written into
    /// `pixels` as RGBA bytes in row-major order.
    ///
    /// `pixels.len()` must equal `width * height * 4`.
    ///
    /// This is the simplest possible Tier-2 execution
    /// primitive: no geometry, no interpolated varyings,
    /// no depth. It corresponds exactly to drawing a full-
    /// screen quad with a constant-vertex fragment shader.
    /// Real submit_frame integration with rasterised
    /// geometry lands in a follow-up step.
    pub fn fill_image_fragment(
        &self,
        shader_id: Tier2ShaderId,
        push_constants: &[u8],
        uniforms: &[u8],
        width: u32,
        height: u32,
        pixels: &mut [u8],
    ) -> Result<(), Tier2ExecError> {
        let expected_len = (width as usize) * (height as usize) * 4;
        if pixels.len() != expected_len {
            return Err(Tier2ExecError::BadPixelsLen {
                expected: expected_len, got: pixels.len(),
            });
        }
        let loaded = self.get(shader_id)
            .ok_or(Tier2ExecError::UnknownShader(shader_id))?;
        let fs_main = loaded.entry_points.fs_main
            .ok_or(Tier2ExecError::NotAFragmentShader)?;

        for y in 0..height {
            for x in 0..width {
                let mut out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
                let mut out_depth = 0.0f32;
                // SAFETY: fs_main is a dlopened C ABI
                // function; the ShaderRecord guarantees its
                // signature matches FsMain (checked at
                // dlopen time by atrium-spv-loader). Input
                // pointers are non-null only when their
                // buffers are non-empty.
                unsafe {
                    let pc_ptr = if push_constants.is_empty() {
                        std::ptr::null()
                    } else {
                        push_constants.as_ptr()
                    };
                    let uni_ptr = if uniforms.is_empty() {
                        std::ptr::null()
                    } else {
                        uniforms.as_ptr()
                    };
                    fs_main(
                        std::ptr::null(), uni_ptr, pc_ptr,
                        x as f32 + 0.5, y as f32 + 0.5, 0.0, 1.0,
                        0,
                        out_color.as_mut_ptr(),
                        &mut out_depth,
                        1, // gl_FrontFacing: fullscreen FS fill has
                           // no primitive -> treat as front-facing.
                        0, // gl_PrimitiveID: no primitive index.
                    );
                }
                if discarded(out_depth) {
                    continue;
                }
                let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
                pixels[idx    ] = f32_to_u8(out_color[0]);
                pixels[idx + 1] = f32_to_u8(out_color[1]);
                pixels[idx + 2] = f32_to_u8(out_color[2]);
                pixels[idx + 3] = f32_to_u8(out_color[3]);
            }
        }
        Ok(())
    }

    /// Rasterise a single triangle through a VS+FS pair into
    /// the supplied RGBA8 image buffer.
    ///
    /// Tier-2 rasterizer phases R.1 (geometry → pixels) and
    /// R.2 (perspective-correct varying interpolation).  Per
    /// `docs/spec/tier2-renderer.md` §8 and `RUNBOOK.md`
    /// "Next big arc — scoped: tier-2 rasterizer":
    ///
    /// * **Vertex shading** — call `atrium_vs_main` once per
    ///   vertex with that vertex's attribute buffer; collect
    ///   3 clip-space `gl_Position`s.
    /// * **Perspective divide** — NDC = (x/w, y/w, z/w);
    ///   cache `1/w` for perspective-correct interpolation.
    /// * **Viewport mapping** — Vulkan convention (y NOT
    ///   flipped); NDC → screen.
    /// * **Pineda edge functions + bbox**.  Pixel is inside
    ///   iff all three edge values have the same sign
    ///   (handles both windings — we don't bother with a
    ///   winding convention here).
    /// * **Perspective-correct varying interpolation** —
    ///   given the caller's `varyings_per_vertex` buffers
    ///   (an array of `varying_f32_count` `f32` lanes per
    ///   vertex), compute at each inside pixel:
    ///       v(P) = Σ_i b_i * (v_i / w_i)   /   Σ_i b_i * (1 / w_i)
    ///   where `b_i` are normalised barycentric coordinates
    ///   (`edge_i / total_edge_sum`).
    /// * **Fragment shading** — call `atrium_fs_main` with
    ///   the interpolated varying buffer + `gl_FragCoord =
    ///   (cx, cy, interp_z, 1/interp_inv_w)`.
    ///
    /// R.3+ adds depth test, clipping, blending.
    ///
    /// `varyings_per_vertex` is **caller-supplied**, not
    /// captured from the VS's `out_varyings` write.  That's
    /// a temporary scaffolding: the backends today route
    /// every Vertex Output `OpStore` to `out_position`
    /// (cranelift `src/lib.rs:1648`, bespoke `src/lib.rs:2412`)
    /// because the dispatch on `BuiltIn` vs `Location`
    /// decoration is queued as "vertex phase 4+" backend
    /// work.  Once that lands, a production path will
    /// capture each VS invocation's `out_varyings` buffer
    /// and drop the caller-supplied parameter; the
    /// interpolation math here is unchanged.
    /// Run the vertex stage + clip + fan-triangulate one input
    /// triangle into a batch of per-triangle [`TriangleSetup`]s
    /// (owned), plus the FS entry point.  No framebuffer access —
    /// callers (`fill_image_triangle`, or `dispatch_draw`'s
    /// per-draw batcher) collect setups across triangles and hand
    /// them to [`Self::rasterize_setups`] in one pass-level
    /// dispatch.
    pub(crate) fn build_triangle_setups(
        &self,
        vs_shader_id: Tier2ShaderId,
        fs_shader_id: Tier2ShaderId,
        draw: &DrawTriangle<'_>,
        width: u32,
        height: u32,
    ) -> Result<(Vec<TriangleSetup>, atrium_spv_loader::FsMain), Tier2ExecError> {
        let varying_bytes = draw.varying_f32_count * 4;
        // Two modes for per-vertex varyings:
        //
        //   (a) Caller supplied non-empty buffers --
        //       varyings_per_vertex[i].len() must match the
        //       declared varying_bytes.  Polygon reads
        //       directly from these.
        //
        //   (b) Caller supplied empty buffers but
        //       varying_f32_count > 0 -- capture VS-write-
        //       through-vary_scratch mode.  fill_image_
        //       triangle below allocates per-vertex scratch
        //       buffers, hands them to vs_main, and uses the
        //       written bytes as the polygon's varyings.
        //       This is the loader-mediated graphics path
        //       since `dispatch_draw` can't allocate &mut
        //       buffers from inside DrawTriangle (no API to
        //       round-trip mut slices through &DrawTriangle).
        //
        // Mode (b) is the common case for real Vulkan apps;
        // mode (a) survives for the original direct callers
        // that pre-baked their varyings.
        let capture_from_vs = varying_bytes > 0
            && draw.varyings_per_vertex.iter().all(|v| v.is_empty());
        if !capture_from_vs {
            for i in 0..3 {
                if draw.varyings_per_vertex[i].len() != varying_bytes {
                    return Err(Tier2ExecError::BadVaryingBufferLen {
                        vertex: i,
                        expected: varying_bytes,
                        got: draw.varyings_per_vertex[i].len(),
                    });
                }
            }
        }
        let vs_loaded = self.get(vs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(vs_shader_id))?;
        let vs_main = vs_loaded.entry_points.vs_main
            .ok_or(Tier2ExecError::NotAVertexShader)?;
        let fs_loaded = self.get(fs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(fs_shader_id))?;
        let fs_main = fs_loaded.entry_points.fs_main
            .ok_or(Tier2ExecError::NotAFragmentShader)?;

        let vs_uni_slice = if draw.vs_uniforms.is_empty() {
            draw.uniforms
        } else {
            draw.vs_uniforms
        };
        let uni_ptr = if vs_uni_slice.is_empty() {
            std::ptr::null()
        } else { vs_uni_slice.as_ptr() };
        let pc_ptr = if draw.push_constants.is_empty() {
            std::ptr::null()
        } else { draw.push_constants.as_ptr() };
        // VS StorageBuffer descriptor-table base (null when the
        // VS declares no SSBO).  The backing buffers are owned by
        // the caller and outlive this call.
        let ssbo_table_ptr: *const u8 = if draw.vs_storage_table == 0 {
            std::ptr::null()
        } else { draw.vs_storage_table as *const u8 };

        // ── Step 1: vertex shading.  3 invocations.
        //
        // Per-vertex `vary_scratch` so each VS invocation
        // writes its own varyings.  When `capture_from_vs`
        // is true we read the polygon's varyings from these
        // scratch slots instead of `draw.varyings_per_vertex`.
        let mut clip_positions: [[f32; 4]; 3] = [[0.0; 4]; 3];
        let mut vary_scratch: [[u8; 256]; 3] = [[0u8; 256]; 3];
        let mut clip_dist = [0.0f32; 8];
        // `gl_VertexIndex` per polygon vertex: the caller's global
        // indices when supplied, else the legacy local 0/1/2.
        let vertex_index = draw.vertex_index.unwrap_or([0, 1, 2]);
        for i in 0..3 {
            let attr_ptr = if draw.vertex_attrs[i].is_empty() {
                std::ptr::null()
            } else { draw.vertex_attrs[i].as_ptr() };
            // SAFETY: vs_main is a dlopened C-ABI function;
            // the ShaderRecord guarantees its signature
            // matches VsMain (atrium-spv-loader checked it at
            // open time).  All pointers are valid for at least
            // the lifetime of this call.
            unsafe {
                vs_main(
                    attr_ptr,
                    std::ptr::null(),       // in_attr_strides — unused
                    uni_ptr,
                    pc_ptr,
                    vertex_index[i], draw.instance_index,
                    &mut clip_positions[i] as *mut [f32; 4],
                    vary_scratch[i].as_mut_ptr(),
                    clip_dist.as_mut_ptr(),
                    ssbo_table_ptr,
                );
            }
        }

        if capture_from_vs {
            let (vs, fs) = (self.varying_places(vs_shader_id), self.varying_places(fs_shader_id));
            for block in &mut vary_scratch {
                place_varyings(&vs, &fs, block);
            }
        }

        // ── R.4 — clip-space clipping against the near +
        // far planes BEFORE perspective divide.
        //
        // Side planes (left/right/top/bottom) are deferred to
        // R.4 v2; the screen-space bbox clamp later already
        // handles them visibly for "vertex slightly off-
        // screen, w > 0" cases.  Near + far are the
        // must-have planes because perspective divide
        // produces garbage for w ≤ 0 (behind-camera) vertices,
        // and depth-buffer values outside [0, 1] don't have
        // sensible semantics.
        //
        // Algorithm: Sutherland-Hodgman.  Walk the polygon's
        // edges; emit each inside-vertex; at every inside-
        // outside transition, emit an interpolated vertex
        // exactly on the plane.  Then triangulate by fanning
        // from vertex 0 (works for convex polygons, which
        // these always are).
        let n = draw.varying_f32_count;
        // Build initial 3-vertex polygon.  Varyings come from
        // either the per-vertex VS scratch (loader-mediated
        // `dispatch_draw` path) or the caller's pre-supplied
        // `varyings_per_vertex` (older direct callers).
        let mut polygon: Vec<ClipVertex> = (0..3).map(|i| {
            let mut varyings = vec![0.0f32; n];
            let src: &[u8] = if capture_from_vs {
                &vary_scratch[i][..varying_bytes]
            } else {
                draw.varyings_per_vertex[i]
            };
            for k in 0..n {
                let off = k * 4;
                let bytes = [
                    src[off], src[off + 1], src[off + 2], src[off + 3],
                ];
                varyings[k] = f32::from_le_bytes(bytes);
            }
            ClipVertex { pos: clip_positions[i], varyings }
        }).collect();

        // `Flat` inputs take the provoking vertex's values whatever the
        // clipper and the interpolator do to its lanes.
        let flat: Vec<(usize, u32)> = {
            let pv = &polygon[usize::from(draw.provoking_vertex.min(2))];
            self.fs_flat_lanes(fs_shader_id).iter()
                .filter(|&&k| k < n)
                .map(|&k| (k, pv.varyings[k].to_bits()))
                .collect()
        };

        // R.4 v1 — near plane: cz >= 0 (Vulkan convention).
        polygon = clip_polygon_plane(&polygon, |v| v.pos[2]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }
        // R.4 v1 — far plane: cz <= cw  ⇔  cw - cz >= 0.
        polygon = clip_polygon_plane(&polygon, |v| v.pos[3] - v.pos[2]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }

        // R.4 v2 — side planes.  Each side plane has a clip-
        // space signed-distance function vanishing on the
        // plane, positive on the visible side.  Per Vulkan's
        // [-w, w] cube convention:
        //
        //   left   plane: cx >= -cw  ⇔  cx + cw >= 0
        //   right  plane: cx <=  cw  ⇔  cw - cx >= 0
        //   bottom plane: cy >= -cw  ⇔  cy + cw >= 0
        //   top    plane: cy <=  cw  ⇔  cw - cy >= 0
        //
        // Without these the rasterizer relied on screen-space
        // bbox clamping after perspective divide, which is fine
        // for orthographic projection + on-screen geometry but
        // breaks down when a triangle straddles a side edge:
        // the perspective divide and barycentric interpolation
        // produce values outside the [0,1] interpolation range
        // on the clamped side.  R.4 v2 trims the geometry
        // before perspective divide, so every fragment the
        // rasterizer sees has barycentrics in the canonical
        // [0,1] range and per-vertex varyings interpolate
        // correctly.
        polygon = clip_polygon_plane(&polygon, |v| v.pos[0] + v.pos[3]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }
        polygon = clip_polygon_plane(&polygon, |v| v.pos[3] - v.pos[0]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }
        polygon = clip_polygon_plane(&polygon, |v| v.pos[1] + v.pos[3]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }
        polygon = clip_polygon_plane(&polygon, |v| v.pos[3] - v.pos[1]);
        if polygon.is_empty() { return Ok((Vec::new(), fs_main)); }

        // Polygon needs at least 3 vertices to triangulate.
        if polygon.len() < 3 { return Ok((Vec::new(), fs_main)); }

        // ── Per-clipped-triangle rasterization.
        // Triangulate by fanning from vertex 0: for an
        // n-vertex polygon, emit (n-2) triangles
        // (verts[0], verts[i], verts[i+1]) for i in 1..n-1.
        let fw = width as f32;
        let fh = height as f32;
        // Collect the fan's sub-triangle setups, then rasterize the
        // whole batch in ONE pass-level dispatch (rasterize_setups)
        // instead of a stripe-split + par_iter per sub-triangle.
        let mut setups: Vec<TriangleSetup> = Vec::new();
        for i in 1..polygon.len() - 1 {
            let tri_verts: [&ClipVertex; 3] = [
                &polygon[0],
                &polygon[i],
                &polygon[i + 1],
            ];

            // Step 2: perspective divide.  Each vertex's clip
            // space (cx, cy, cz, cw) -> NDC (x/w, y/w, z/w).
            // R.4 has already filtered out cw <= 0 (a behind-
            // camera vertex would have been on the outside of
            // the near plane and clipped away), so iw is
            // finite here.  We still guard against w == 0 in
            // case the clip produced an edge-on vertex.
            let mut ndc = [[0.0f32; 3]; 3];
            let mut inv_w = [0.0f32; 3];
            for j in 0..3 {
                let w = tri_verts[j].pos[3];
                let iw = if w == 0.0 { 0.0 } else { 1.0 / w };
                inv_w[j] = iw;
                ndc[j][0] = tri_verts[j].pos[0] * iw;
                ndc[j][1] = tri_verts[j].pos[1] * iw;
                ndc[j][2] = tri_verts[j].pos[2] * iw;
            }

            // Step 3: viewport mapping.  If the caller
            // supplied a viewport (`vkCmdSetViewport`), NDC
            // maps into the (vp.x, vp.y, vp.width, vp.height)
            // sub-rect of the framebuffer; otherwise NDC maps
            // to the full framebuffer (legacy behaviour).
            let (vp_x, vp_y, vp_w, vp_h) = match draw.viewport {
                Some(v) => (v.x, v.y, v.width, v.height),
                None    => (0.0,  0.0,  fw,        fh),
            };
            let snap_subpixel = |v: f32| (v * 256.0).round() * (1.0 / 256.0);
            let screen: [(f32, f32); 3] = [
                (snap_subpixel(vp_x + (ndc[0][0] + 1.0) * 0.5 * vp_w),
                 snap_subpixel(vp_y + (ndc[0][1] + 1.0) * 0.5 * vp_h)),
                (snap_subpixel(vp_x + (ndc[1][0] + 1.0) * 0.5 * vp_w),
                 snap_subpixel(vp_y + (ndc[1][1] + 1.0) * 0.5 * vp_h)),
                (snap_subpixel(vp_x + (ndc[2][0] + 1.0) * 0.5 * vp_w),
                 snap_subpixel(vp_y + (ndc[2][1] + 1.0) * 0.5 * vp_h)),
            ];

            // Step 4: each varying lane as the first vertex's value
            // and the other two's differences from it.
            let mut varying_plane: [Vec<f32>; 3] = [
                vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n],
            ];
            for k in 0..n {
                let v0 = tri_verts[0].varyings[k];
                varying_plane[0][k] = v0;
                varying_plane[1][k] = tri_verts[1].varyings[k] - v0;
                varying_plane[2][k] = tri_verts[2].varyings[k] - v0;
            }

            // Step 5: bbox, then intersect with scissor rect.
            // Scissor is in framebuffer-pixel coords and gets
            // clamped to the framebuffer itself in case the
            // app supplied an out-of-range rect.
            let (sx0, sy0, sx1, sy1) = match draw.scissor {
                Some(s) => {
                    let x0 = (s.x as i32).max(0);
                    let y0 = (s.y as i32).max(0);
                    let x1 = ((s.x as i32) + (s.width as i32)).min(width as i32);
                    let y1 = ((s.y as i32) + (s.height as i32)).min(height as i32);
                    (x0, y0, x1, y1)
                }
                None => (0, 0, width as i32, height as i32),
            };
            let min_x = screen.iter().map(|p| p.0)
                .fold(f32::INFINITY, f32::min).floor() as i32;
            let max_x = screen.iter().map(|p| p.0)
                .fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
            let min_y = screen.iter().map(|p| p.1)
                .fold(f32::INFINITY, f32::min).floor() as i32;
            let max_y = screen.iter().map(|p| p.1)
                .fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
            let min_x = min_x.max(sx0);
            let max_x = max_x.min(sx1 - 1);
            let min_y = min_y.max(sy0);
            let max_y = max_y.min(sy1 - 1);
            if min_x > max_x || min_y > max_y { continue; }

            // Step 6: edges.
            let (a, b, c) = (screen[0], screen[1], screen[2]);
            let total_edge = edge_fn(a, b, c);

            // Cull mode.  Screen-space winding sign matches
            // `edge_fn` directly: `total_edge > 0` ⇒ CCW.
            // Vulkan's default front-face is CCW; flipping
            // to CW inverts which sign counts as front.
            if total_edge != 0.0 {
                let is_front = match draw.front_face {
                    FrontFace::CounterClockwise => total_edge > 0.0,
                    FrontFace::Clockwise        => total_edge < 0.0,
                };
                let cull = match draw.cull_mode {
                    CullMode::None         => false,
                    CullMode::Front        =>  is_front,
                    CullMode::Back         => !is_front,
                    CullMode::FrontAndBack => true,
                };
                if cull { continue; }
            }

            // Tile-X range for the setup (Y range is derived from
            // the setup bbox in rasterize_setups at dispatch time).
            let tile_min_x = min_x / TILE_SIZE;
            let tile_max_x = max_x / TILE_SIZE;

            // ── R.7: stripe-level parallelism.  Pre-split
            // pixels (and optionally depth) into chunks of
            // TILE_SIZE rows; each chunk is contiguous in
            // row-major memory and disjoint from the others,
            // so `chunks_mut` gives us safe per-stripe
            // `&mut` borrows.  Wrap each chunk + its global
            // stripe index in a `StripeWork`; rayon's
            // `par_iter_mut` distributes tasks across the
            // global thread pool.
            //
            // Triangle setup (a, b, c, total_edge, ndc,
            // inv_w, varying_plane) is shared via `&`; each
            // task allocates its own `interp_buf` since
            // that's mutated per-pixel.  Function pointers
            // (`fs_main`) and slice references are Send +
            // Sync, so the closure captures them without
            // additional wrapping.
            let (depth_min, depth_max) = match draw.viewport {
                Some(v) => (v.min_depth, v.max_depth),
                None    => (0.0, 1.0),
            };
            let setup = TriangleSetup {
                a, b, c, total_edge,
                ndc, inv_w,
                varying_plane,
                flat: flat.clone(),
                n, varying_bytes,
                min_x, max_x, min_y, max_y,
                tile_min_x, tile_max_x,
                width,
                depth_write: draw.depth_write,
                depth_compare_op: draw.depth_compare_op,
                depth_bounds: draw.depth_bounds,
                depth_min, depth_max,
                depth_bias_offset: compute_depth_bias_offset(
                    draw.depth_bias,
                    // Triangle screen coords + per-vertex
                    // windowed depths.
                    &screen,
                    &[
                        depth_min + ndc[0][2] * (depth_max - depth_min),
                        depth_min + ndc[1][2] * (depth_max - depth_min),
                        depth_min + ndc[2][2] * (depth_max - depth_min),
                    ],
                    total_edge,
                ),
                stencil_face: draw.stencil.map(|s| {
                    // Triangle face = front when screen-space
                    // winding matches the active front_face
                    // convention; otherwise back.  edge_fn
                    // returns positive on CCW, negative on CW.
                    let is_front = match draw.front_face {
                        FrontFace::CounterClockwise => total_edge > 0.0,
                        FrontFace::Clockwise        => total_edge < 0.0,
                    };
                    if is_front { s.front } else { s.back }
                }),
                // gl_FrontFacing source: winding vs front_face.
                // total_edge == 0 (degenerate) never rasterizes a
                // pixel, so the arbitrary `false` is unobservable.
                front_facing: match draw.front_face {
                    FrontFace::CounterClockwise => total_edge > 0.0,
                    FrontFace::Clockwise        => total_edge < 0.0,
                },
                primitive_id: draw.primitive_id,
                fs_writes_depth: draw.fs_writes_depth,
                draw_idx: 0,
                rect: None,
                rect_uv: None,
                top_left: [
                    is_top_left_edge(b, c, total_edge > 0.0),
                    is_top_left_edge(c, a, total_edge > 0.0),
                    is_top_left_edge(a, b, total_edge > 0.0),
                ],
            };

            setups.push(setup);
        }

        Ok((setups, fs_main))
    }

    /// Rasterize one input triangle: build its setups then
    /// dispatch them in one pass-level `rasterize_setups`.  Thin
    /// wrapper preserved for the direct (single-triangle) callers;
    /// `dispatch_draw` batches across a draw's triangles instead.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_image_triangle(
        &self,
        vs_shader_id: Tier2ShaderId,
        fs_shader_id: Tier2ShaderId,
        draw: &DrawTriangle<'_>,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        mut depth_buffer: Option<&mut [f32]>,
        mut stencil_buffer: Option<&mut [u8]>,
        // MRT: secondary colour attachments (1..N).
        extra_color: &mut [&mut [u8]],
    ) -> Result<(), Tier2ExecError> {
        let expected_len = (width as usize) * (height as usize) * 4;
        if pixels.len() != expected_len {
            return Err(Tier2ExecError::BadPixelsLen {
                expected: expected_len, got: pixels.len(),
            });
        }
        let pixel_count = (width as usize) * (height as usize);
        if let Some(db) = depth_buffer.as_deref() {
            if db.len() != pixel_count {
                return Err(Tier2ExecError::BadDepthBufferLen {
                    expected: pixel_count, got: db.len(),
                });
            }
        }
        let (setups, fs_main) =
            self.build_triangle_setups(vs_shader_id, fs_shader_id, draw, width, height)?;
        self.rasterize_setups(
            &setups, draw, fs_main, width, pixels,
            depth_buffer.as_deref_mut(), stencil_buffer.as_deref_mut(),
            extra_color,
        );
        Ok(())
    }

    /// Rasterize a batch of per-triangle setups in ONE dispatch:
    /// split the framebuffer into stripes once, rayon over stripes,
    /// each stripe loops the batch's triangles (calling
    /// `rasterize_stripe` unchanged, in submission order so draw
    /// order is preserved).  Replaces the per-triangle
    /// [stripe-split + par_iter] that dominated cost (per-primitive
    /// rayon + per-primitive full-FB chunking).  Stripes outside a
    /// given triangle's y-range are no-ops inside `rasterize_stripe`;
    /// the task list is filtered to the batch's union y-range.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rasterize_setups(
        &self,
        setups: &[TriangleSetup],
        draw: &DrawTriangle<'_>,
        fs_main: atrium_spv_loader::FsMain,
        width: u32,
        pixels: &mut [u8],
        mut depth_buffer: Option<&mut [f32]>,
        mut stencil_buffer: Option<&mut [u8]>,
        extra_color: &mut [&mut [u8]],
    ) {
        if setups.is_empty() { return; }
        let tile_min_y = setups.iter().map(|s| s.min_y / TILE_SIZE).min().unwrap();
        let tile_max_y = setups.iter().map(|s| s.max_y / TILE_SIZE).max().unwrap();

        let pixel_stripe_bytes = (TILE_SIZE as usize) * (width as usize) * 4;
        let depth_stripe_elems = (TILE_SIZE as usize) * (width as usize);
        let stencil_stripe_elems = depth_stripe_elems;

        let pixel_chunks: Vec<&mut [u8]> =
            pixels.chunks_mut(pixel_stripe_bytes).collect();
        let depth_chunks: Vec<Option<&mut [f32]>> =
            match depth_buffer.as_deref_mut() {
                Some(db) => db.chunks_mut(depth_stripe_elems).map(Some).collect(),
                None => (0..pixel_chunks.len()).map(|_| None).collect(),
            };
        let stencil_chunks: Vec<Option<&mut [u8]>> =
            match stencil_buffer.as_deref_mut() {
                Some(sb) => sb.chunks_mut(stencil_stripe_elems).map(Some).collect(),
                None => (0..pixel_chunks.len()).map(|_| None).collect(),
            };
        let num_stripes = pixel_chunks.len();
        let mut extra_iters: Vec<std::slice::ChunksMut<u8>> =
            extra_color.iter_mut()
                .map(|buf| buf.chunks_mut(pixel_stripe_bytes))
                .collect();
        let mut extra_per_stripe: Vec<Vec<&mut [u8]>> =
            (0..num_stripes)
                .map(|_| extra_iters.iter_mut().filter_map(|it| it.next()).collect())
                .collect();
        let mut tasks: Vec<StripeWork> = pixel_chunks
            .into_iter()
            .zip(depth_chunks.into_iter())
            .zip(stencil_chunks.into_iter())
            .zip(extra_per_stripe.drain(..))
            .enumerate()
            .filter(|(s, _)| {
                let tile_y = *s as i32;
                tile_y >= tile_min_y && tile_y <= tile_max_y
            })
            .map(|(s, (((px, dp), st), ex))| StripeWork {
                stripe_y: s as i32,
                pixels: px,
                depth: dp,
                stencil: st,
                extra_color: ex,
                kinds: [TargetKind::Unorm8; MAX_TARGETS],
                wide: false,
            })
            .collect();

        // Parallel rasterise. Each task owns disjoint pixel/depth/
        // stencil slices; within a task, triangles are applied in
        // submission order (preserves blend/depth-equal ordering).
        tasks.par_iter_mut().for_each(|task| {
            for setup in setups {
                rasterize_stripe(task, setup, draw, fs_main, None);
            }
        });
    }

    /// P1b.2 — pass-level batched rasterize.  Like
    /// `rasterize_setups`, but every triangle in a whole render
    /// pass is rasterized in ONE dispatch: stripes are split once
    /// and `par_iter`'d once, amortizing the chunk-split + task-Vec
    /// + rayon fan-out across the entire frame instead of paying it
    /// per draw.  Each `TriangleSetup` carries a `draw_idx` into
    /// `draws` / `fs_mains` so `rasterize_stripe` reads that draw's
    /// shared state (blend / uniforms / viewport / derivatives /
    /// sample_count) and fragment entry point.
    ///
    /// Ordering: within each stripe the setups are applied in slice
    /// order, which the caller fills in submission order across all
    /// draws — so blend / depth-equal semantics match the
    /// draw-at-a-time path exactly.
    ///
    /// Damage tile gating: the stripe filter's `tile_min_y` /
    /// `tile_max_y` is the union of every setup's scissor-clamped
    /// bbox (`build_triangle_setups` already intersects each
    /// triangle's bbox with its `draw.scissor`), so a pass that only
    /// touches a dirty rect spins up only the overlapping stripes.
    ///
    /// `kinds[k]` says how colour attachment k stores a fragment and so
    /// how many bytes a texel takes there (attachment 0 is `pixels`,
    /// `TargetKind::None` with an empty `pixels` for a depth-only pass);
    /// missing entries are `Unorm8`.  `height` is the pass's height in
    /// pixels.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rasterize_pass(
        &self,
        setups: &[TriangleSetup],
        draws: &[DrawTriangle<'_>],
        fs_mains: &[atrium_spv_loader::FsMain],
        fs_spans: &[Option<atrium_spv_loader::FsSpanMain>],
        width: u32,
        height: u32,
        kinds: &[TargetKind],
        pixels: &mut [u8],
        mut depth_buffer: Option<&mut [f32]>,
        mut stencil_buffer: Option<&mut [u8]>,
        extra_color: &mut [&mut [u8]],
    ) {
        if setups.is_empty() || width == 0 || height == 0 { return; }
        let tile_min_y = setups.iter().map(|s| s.min_y / TILE_SIZE).min().unwrap();
        let tile_max_y = setups.iter().map(|s| s.max_y / TILE_SIZE).max().unwrap();
        let (kinds, wide) = target_kinds(kinds);

        let stripe_texels = (TILE_SIZE as usize) * (width as usize);
        let depth_stripe_elems = stripe_texels;
        let stencil_stripe_elems = depth_stripe_elems;
        let num_stripes = height.div_ceil(TILE_SIZE as u32) as usize;

        // Attachment 0's stripes; a depth-only pass has no colour bytes,
        // so each of its stripes is an empty slice.
        let pixel_chunks: Vec<&mut [u8]> = if kinds[0].bytes() == 0 {
            (0..num_stripes).map(|_| <&mut [u8]>::default()).collect()
        } else {
            pixels.chunks_mut(stripe_texels * kinds[0].bytes()).collect()
        };
        let depth_chunks: Vec<Option<&mut [f32]>> =
            match depth_buffer.as_deref_mut() {
                Some(db) => db.chunks_mut(depth_stripe_elems).map(Some).collect(),
                None => (0..pixel_chunks.len()).map(|_| None).collect(),
            };
        let stencil_chunks: Vec<Option<&mut [u8]>> =
            match stencil_buffer.as_deref_mut() {
                Some(sb) => sb.chunks_mut(stencil_stripe_elems).map(Some).collect(),
                None => (0..pixel_chunks.len()).map(|_| None).collect(),
            };

        // Per-stripe setup buckets.  Without this, every stripe loops
        // *every* setup in the pass and `rasterize_stripe` no-ops the
        // ones outside its y-range — on a UI frame of thousands of tiny
        // glyph triangles that's ~stripes × triangles calls, almost all
        // wasted (measured: per-tile-row overhead dominates the frame).
        // Bucket each setup into the stripes its [min_y, max_y] spans
        // (in setup/submission order, so per-stripe draw order is
        // preserved exactly — tier-equivalence intact) and visit only
        // the overlapping setups per stripe.
        let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); num_stripes];
        for (i, s) in setups.iter().enumerate() {
            let lo = (s.min_y / TILE_SIZE).max(0) as usize;
            let hi = ((s.max_y / TILE_SIZE).max(0) as usize).min(num_stripes - 1);
            for st in lo..=hi { buckets[st].push(i as u32); }
        }

        let mut extra_iters: Vec<std::slice::ChunksMut<u8>> =
            extra_color.iter_mut()
                .enumerate()
                .map(|(k, buf)| {
                    let bpt = kinds.get(k + 1).map_or(4, |t| t.bytes()).max(1);
                    buf.chunks_mut(stripe_texels * bpt)
                })
                .collect();
        let mut extra_per_stripe: Vec<Vec<&mut [u8]>> =
            (0..num_stripes)
                .map(|_| extra_iters.iter_mut().filter_map(|it| it.next()).collect())
                .collect();
        let mut tasks: Vec<(usize, StripeWork)> = pixel_chunks
            .into_iter()
            .zip(depth_chunks.into_iter())
            .zip(stencil_chunks.into_iter())
            .zip(extra_per_stripe.drain(..))
            .enumerate()
            .filter(|(s, _)| {
                let tile_y = *s as i32;
                tile_y >= tile_min_y && tile_y <= tile_max_y
                    && !buckets[*s].is_empty()
            })
            .map(|(s, (((px, dp), st), ex))| (s, StripeWork {
                stripe_y: s as i32,
                pixels: px,
                depth: dp,
                stencil: st,
                extra_color: ex,
                kinds,
                wide,
            }))
            .collect();

        tasks.par_iter_mut().for_each(|(s, task)| {
            for &i in &buckets[*s] {
                let setup = &setups[i as usize];
                let di = setup.draw_idx as usize;
                rasterize_stripe(task, setup, &draws[di], fs_mains[di], fs_spans[di]);
            }
        });
    }

    /// Rasterize a `PointList`: one 1x1 fragment per vertex.
    ///
    /// Each vertex runs the VS (capturing its `out_varyings`
    /// scratch), is perspective-divided + viewport-mapped to a
    /// window position, depth-tested, then shaded by a single FS
    /// invocation whose `gl_FragCoord` is the point centre and
    /// whose varyings are that vertex's outputs verbatim (points
    /// have no interpolation).  No 2x2 quad, MRT, stencil, or
    /// MSAA -- screen-space derivatives at a point are zero and
    /// the other features don't apply to 1-pixel primitives.
    /// `gl_FrontFacing` is reported as front (points have no
    /// winding).
    pub fn fill_image_points(
        &self,
        vs_shader_id: Tier2ShaderId,
        fs_shader_id: Tier2ShaderId,
        draw: &DrawPoints<'_>,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        mut depth_buffer: Option<&mut [f32]>,
    ) -> Result<(), Tier2ExecError> {
        let expected_len = (width as usize) * (height as usize) * 4;
        if pixels.len() != expected_len {
            return Err(Tier2ExecError::BadPixelsLen {
                expected: expected_len, got: pixels.len(),
            });
        }
        let vs_loaded = self.get(vs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(vs_shader_id))?;
        let vs_main = vs_loaded.entry_points.vs_main
            .ok_or(Tier2ExecError::NotAVertexShader)?;
        let fs_loaded = self.get(fs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(fs_shader_id))?;
        let fs_main = fs_loaded.entry_points.fs_main
            .ok_or(Tier2ExecError::NotAFragmentShader)?;

        let uni_ptr = if draw.uniforms.is_empty() {
            std::ptr::null()
        } else { draw.uniforms.as_ptr() };
        let pc_ptr = if draw.push_constants.is_empty() {
            std::ptr::null()
        } else { draw.push_constants.as_ptr() };

        let fw = width as f32;
        let fh = height as f32;
        let (vp_x, vp_y, vp_w, vp_h, depth_min, depth_max) = match draw.viewport {
            Some(v) => (v.x, v.y, v.width, v.height, v.min_depth, v.max_depth),
            None    => (0.0, 0.0, fw, fh, 0.0, 1.0),
        };
        let varying_bytes = draw.varying_f32_count * 4;

        if draw.stride == 0 { return Ok(()); }
        let vertex_count = draw.vertices.len() / draw.stride;
        let (vs_places, fs_places) = (self.varying_places(vs_shader_id), self.varying_places(fs_shader_id));

        for v in 0..vertex_count {
            let attr = &draw.vertices[v * draw.stride .. (v + 1) * draw.stride];
            let attr_ptr = if attr.is_empty() {
                std::ptr::null()
            } else { attr.as_ptr() };

            let mut clip = [0.0f32; 4];
            let mut vary = vec![0u8; varying_bytes.max(1)];
            let mut clip_dist = [0.0f32; 8];
            // SAFETY: dlopened C-ABI VS; signature checked at open.
            unsafe {
                vs_main(
                    attr_ptr, std::ptr::null(), uni_ptr, pc_ptr,
                    v as u32, draw.instance_index,
                    &mut clip as *mut [f32; 4],
                    vary.as_mut_ptr(),
                    clip_dist.as_mut_ptr(),
                    std::ptr::null(), // VS StorageBuffer table — N/A for points
                );
            }
            place_varyings(&vs_places, &fs_places, &mut vary);

            // Near/far + behind-camera clip (Vulkan: 0 <= z <= w).
            let w = clip[3];
            if w <= 0.0 { continue; }
            let iw = 1.0 / w;
            let ndc_x = clip[0] * iw;
            let ndc_y = clip[1] * iw;
            let ndc_z = clip[2] * iw;
            if ndc_z < 0.0 || ndc_z > 1.0 { continue; }

            let sx = vp_x + (ndc_x + 1.0) * 0.5 * vp_w;
            let sy = vp_y + (ndc_y + 1.0) * 0.5 * vp_h;
            let px = sx.floor() as i32;
            let py = sy.floor() as i32;
            if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                continue;
            }
            let lin = (py as usize) * (width as usize) + (px as usize);
            let window_z = depth_min + ndc_z * (depth_max - depth_min);

            // Depth test now, write once the shader has kept the fragment.
            if let Some(db) = depth_buffer.as_deref() {
                if !depth_compare(window_z, db[lin], draw.depth_compare_op) {
                    continue;
                }
            }

            let mut out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
            let mut out_depth = 0.0f32;
            let vptr = if varying_bytes == 0 {
                std::ptr::null()
            } else { vary.as_ptr() };
            // SAFETY: dlopened C-ABI FS; 11-arg signature.
            unsafe {
                fs_main(
                    vptr, uni_ptr, pc_ptr,
                    sx, sy, window_z, iw,
                    0,
                    out_color.as_mut_ptr(),
                    &mut out_depth,
                    1, // gl_FrontFacing: points are front-facing.
                    v as u32, // gl_PrimitiveID = point index.
                );
            }
            if discarded(out_depth) {
                continue;
            }
            if let (Some(db), true) = (depth_buffer.as_deref_mut(), draw.depth_write) {
                db[lin] = window_z;
            }

            let idx = lin * 4;
            if idx + 4 > pixels.len() { continue; }
            let abs = &draw.blend_state;
            let am = abs.write_mask;
            let dst = [
                decode_dst_channel(pixels[idx],     0, draw.srgb_target),
                decode_dst_channel(pixels[idx + 1], 1, draw.srgb_target),
                decode_dst_channel(pixels[idx + 2], 2, draw.srgb_target),
                pixels[idx + 3] as f32 / 255.0,
            ];
            let src = [out_color[0], out_color[1], out_color[2], out_color[3]];
            let final_color = if abs.enable {
                apply_blend(abs, src, dst)
            } else { src };
            if am.r { pixels[idx]     = encode_dst_channel(final_color[0], 0, draw.srgb_target); }
            if am.g { pixels[idx + 1] = encode_dst_channel(final_color[1], 1, draw.srgb_target); }
            if am.b { pixels[idx + 2] = encode_dst_channel(final_color[2], 2, draw.srgb_target); }
            if am.a { pixels[idx + 3] = f32_to_u8(final_color[3]); }
        }
        Ok(())
    }

    /// Rasterize a `LineList`: successive vertex pairs form
    /// independent 1px-wide line segments.
    ///
    /// Each endpoint runs the VS (capturing its `out_varyings`),
    /// is perspective-divided + viewport-mapped, then the segment
    /// is walked by DDA (one fragment per major-axis step).  Per
    /// fragment the parameter `t in [0,1]` drives perspective-
    /// correct varying interpolation (lerp of `varying/w` and of
    /// `1/w`, then divide) and linear window-depth interpolation,
    /// followed by depth-test + FS + blend.  Shares the
    /// [`DrawPoints`] parameter block.  No 2x2 quad / MRT /
    /// stencil / MSAA (a thin line has no area to sample).
    /// `gl_FrontFacing` is reported front (lines have no winding).
    pub fn fill_image_lines(
        &self,
        vs_shader_id: Tier2ShaderId,
        fs_shader_id: Tier2ShaderId,
        draw: &DrawPoints<'_>,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        mut depth_buffer: Option<&mut [f32]>,
        // `false` = LineList (independent pairs 2s,2s+1);
        // `true`  = LineStrip (connected polyline s,s+1).
        strip: bool,
    ) -> Result<(), Tier2ExecError> {
        let expected_len = (width as usize) * (height as usize) * 4;
        if pixels.len() != expected_len {
            return Err(Tier2ExecError::BadPixelsLen {
                expected: expected_len, got: pixels.len(),
            });
        }
        let vs_loaded = self.get(vs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(vs_shader_id))?;
        let vs_main = vs_loaded.entry_points.vs_main
            .ok_or(Tier2ExecError::NotAVertexShader)?;
        let fs_loaded = self.get(fs_shader_id)
            .ok_or(Tier2ExecError::UnknownShader(fs_shader_id))?;
        let fs_main = fs_loaded.entry_points.fs_main
            .ok_or(Tier2ExecError::NotAFragmentShader)?;

        let uni_ptr = if draw.uniforms.is_empty() {
            std::ptr::null()
        } else { draw.uniforms.as_ptr() };
        let pc_ptr = if draw.push_constants.is_empty() {
            std::ptr::null()
        } else { draw.push_constants.as_ptr() };

        let fw = width as f32;
        let fh = height as f32;
        let (vp_x, vp_y, vp_w, vp_h, depth_min, depth_max) = match draw.viewport {
            Some(v) => (v.x, v.y, v.width, v.height, v.min_depth, v.max_depth),
            None    => (0.0, 0.0, fw, fh, 0.0, 1.0),
        };
        let n = draw.varying_f32_count;
        let varying_bytes = n * 4;

        if draw.stride == 0 { return Ok(()); }
        let vertex_count = draw.vertices.len() / draw.stride;
        // LineList: floor(N/2) independent segments at (2s, 2s+1).
        // LineStrip: N-1 connected segments at (s, s+1).
        let seg_count = if strip {
            vertex_count.saturating_sub(1)
        } else {
            vertex_count / 2
        };

        // Run the VS for one endpoint, returning its clip-space
        // position + decoded f32 varying lanes.
        let (vs_places, fs_places) = (self.varying_places(vs_shader_id), self.varying_places(fs_shader_id));
        let run_vs = |v: usize| -> ([f32; 4], Vec<f32>) {
            let attr = &draw.vertices[v * draw.stride .. (v + 1) * draw.stride];
            let attr_ptr = if attr.is_empty() {
                std::ptr::null()
            } else { attr.as_ptr() };
            let mut clip = [0.0f32; 4];
            let mut vary = vec![0u8; varying_bytes.max(1)];
            let mut clip_dist = [0.0f32; 8];
            // SAFETY: dlopened C-ABI VS; signature checked at open.
            unsafe {
                vs_main(
                    attr_ptr, std::ptr::null(), uni_ptr, pc_ptr,
                    v as u32, draw.instance_index,
                    &mut clip as *mut [f32; 4],
                    vary.as_mut_ptr(),
                    clip_dist.as_mut_ptr(),
                    std::ptr::null(), // VS StorageBuffer table — N/A for lines
                );
            }
            place_varyings(&vs_places, &fs_places, &mut vary);
            let mut lanes = vec![0.0f32; n];
            for k in 0..n {
                lanes[k] = f32::from_le_bytes(
                    vary[k * 4..k * 4 + 4].try_into().unwrap());
            }
            (clip, lanes)
        };

        let flat_lanes = self.fs_flat_lanes(fs_shader_id);
        for s in 0..seg_count {
            let (a_idx, b_idx) = if strip { (s, s + 1) } else { (2 * s, 2 * s + 1) };
            let (c0, vary0) = run_vs(a_idx);
            let (c1, vary1) = run_vs(b_idx);
            // A line's provoking vertex is its first.
            let flat: Vec<(usize, u32)> = flat_lanes.iter()
                .filter(|&&k| k < n)
                .map(|&k| (k, vary0[k].to_bits()))
                .collect();

            // Behind-camera reject (full near-plane line clipping
            // is deferred; w<=0 endpoints don't divide sensibly).
            if c0[3] <= 0.0 || c1[3] <= 0.0 { continue; }
            let iw0 = 1.0 / c0[3];
            let iw1 = 1.0 / c1[3];
            let ndc0 = [c0[0] * iw0, c0[1] * iw0, c0[2] * iw0];
            let ndc1 = [c1[0] * iw1, c1[1] * iw1, c1[2] * iw1];

            let sx0 = vp_x + (ndc0[0] + 1.0) * 0.5 * vp_w;
            let sy0 = vp_y + (ndc0[1] + 1.0) * 0.5 * vp_h;
            let sx1 = vp_x + (ndc1[0] + 1.0) * 0.5 * vp_w;
            let sy1 = vp_y + (ndc1[1] + 1.0) * 0.5 * vp_h;
            let wz0 = depth_min + ndc0[2] * (depth_max - depth_min);
            let wz1 = depth_min + ndc1[2] * (depth_max - depth_min);

            // DDA: step along the major axis, one fragment per
            // integer step (Vulkan diamond-exit lines are not
            // modelled; this is a Bresenham-class thin line).
            let dx = sx1 - sx0;
            let dy = sy1 - sy0;
            let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;

            let mut interp = vec![0u8; varying_bytes.max(1)];
            for step in 0..=steps {
                let t = step as f32 / steps as f32;
                let sx = sx0 + dx * t;
                let sy = sy0 + dy * t;
                let px = sx.floor() as i32;
                let py = sy.floor() as i32;
                if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                    continue;
                }
                let lin = (py as usize) * (width as usize) + (px as usize);

                // Perspective-correct interpolation: 1/w is linear
                // in screen space; each varying/w is linear; the
                // attribute is (varying/w)/(1/w).
                let iw = iw0 + (iw1 - iw0) * t;
                let oiw = if iw == 0.0 { 0.0 } else { 1.0 / iw };
                for k in 0..n {
                    let a = vary0[k] * iw0;
                    let b = vary1[k] * iw1;
                    let v = (a + (b - a) * t) * oiw;
                    interp[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                write_flat_lanes(&flat, &mut interp);
                // Window depth interpolates linearly along the line.
                let window_z = wz0 + (wz1 - wz0) * t;

                // Depth test now, write once the shader has kept the fragment.
                if let Some(db) = depth_buffer.as_deref() {
                    if !depth_compare(window_z, db[lin], draw.depth_compare_op) {
                        continue;
                    }
                }

                let mut out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
                let mut out_depth = 0.0f32;
                let vptr = if varying_bytes == 0 {
                    std::ptr::null()
                } else { interp.as_ptr() };
                // SAFETY: dlopened C-ABI FS; 11-arg signature.
                unsafe {
                    fs_main(
                        vptr, uni_ptr, pc_ptr,
                        sx, sy, window_z, oiw,
                        0,
                        out_color.as_mut_ptr(),
                        &mut out_depth,
                        1, // gl_FrontFacing: lines are front-facing.
                        s as u32, // gl_PrimitiveID = segment index.
                    );
                }
                if discarded(out_depth) {
                    continue;
                }
                if let (Some(db), true) = (depth_buffer.as_deref_mut(), draw.depth_write) {
                    db[lin] = window_z;
                }

                let idx = lin * 4;
                if idx + 4 > pixels.len() { continue; }
                let abs = &draw.blend_state;
                let am = abs.write_mask;
                let dst = [
                    decode_dst_channel(pixels[idx],     0, draw.srgb_target),
                    decode_dst_channel(pixels[idx + 1], 1, draw.srgb_target),
                    decode_dst_channel(pixels[idx + 2], 2, draw.srgb_target),
                    pixels[idx + 3] as f32 / 255.0,
                ];
                let src = [out_color[0], out_color[1], out_color[2], out_color[3]];
                let final_color = if abs.enable {
                    apply_blend(abs, src, dst)
                } else { src };
                if am.r { pixels[idx]     = encode_dst_channel(final_color[0], 0, draw.srgb_target); }
                if am.g { pixels[idx + 1] = encode_dst_channel(final_color[1], 1, draw.srgb_target); }
                if am.b { pixels[idx + 2] = encode_dst_channel(final_color[2], 2, draw.srgb_target); }
                if am.a { pixels[idx + 3] = f32_to_u8(final_color[3]); }
            }
        }
        Ok(())
    }
}

/// Parameters for [`Tier2Registry::fill_image_points`] and
/// [`Tier2Registry::fill_image_lines`].  A lighter sibling of
/// [`DrawTriangle`] -- point and line primitives have no
/// per-fragment culling, stencil, MRT, or MSAA, so only the
/// fields a thin primitive needs are carried.
pub struct DrawPoints<'a> {
    /// Assembled per-vertex attribute bytes: `vertex_count`
    /// records of `stride` bytes, fed to the VS as
    /// `in_attributes` one vertex at a time.
    pub vertices: &'a [u8],
    /// Per-vertex stride in bytes.
    pub stride: usize,
    /// Push-constant bytes (or empty).
    pub push_constants: &'a [u8],
    /// Uniform / descriptor-table bytes (or empty).
    pub uniforms: &'a [u8],
    /// Number of f32 varying lanes the VS writes / FS reads.
    pub varying_f32_count: usize,
    /// Colour blend state for the single attachment.
    pub blend_state: BlendState,
    /// Optional viewport (position + depth range).
    pub viewport: Option<Viewport>,
    /// Depth write enable.
    pub depth_write: bool,
    /// Depth compare op.
    pub depth_compare_op: CompareOp,
    /// `gl_InstanceIndex` value for the VS.
    pub instance_index: u32,
    /// When `true`, attachment 0 uses an sRGB colour format: decode dst RGB
    /// to linear before blending and encode final RGB back to sRGB on store.
    pub srgb_target: bool,
}

/// Compute the depth-bias offset for one triangle per
/// Vulkan's "Depth Bias" rules:
///
///   o = constant * r + slope * m
///   clamped:
///     if clamp > 0:  o = min(o, clamp)
///     if clamp < 0:  o = max(o, clamp)
///     else:          unchanged
///
/// `r` is the minimum representable depth difference; for
/// the f32 depth buffer tier-2 uses, 2^-23 (≈ 1.19e-7) is
/// the spec-permitted choice (matches the mantissa-bit
/// rule).  `m` is the largest of |dz/dx|, |dz/dy| in window
/// space, computed analytically from the triangle's plane
/// equation: with screen vertices (x_i, y_i) and depths
/// z_i, the plane normal is the cross product of two
/// triangle edges and the gradient is -n_xy / n_z, where
/// n_z is `total_edge`.
fn compute_depth_bias_offset(
    bias: Option<(f32, f32, f32)>,
    screen: &[(f32, f32); 3],
    z: &[f32; 3],
    total_edge: f32,
) -> f32 {
    let Some((c, clamp, slope)) = bias else { return 0.0 };
    if total_edge == 0.0 { return 0.0; }
    let (x0, y0) = screen[0];
    let (x1, y1) = screen[1];
    let (x2, y2) = screen[2];
    // n_x / n_z and n_y / n_z give -dz_dx / -dz_dy (signs
    // cancel in the magnitude below).
    let n_x = (y1 - y0) * (z[2] - z[0]) - (z[1] - z[0]) * (y2 - y0);
    let n_y = (z[1] - z[0]) * (x2 - x0) - (x1 - x0) * (z[2] - z[0]);
    let dz_dx = -n_x / total_edge;
    let dz_dy = -n_y / total_edge;
    let m = dz_dx.abs().max(dz_dy.abs());
    let r = (1.0f32 / (1u32 << 23) as f32) as f32;
    let mut o = c * r + slope * m;
    if clamp > 0.0 { o = o.min(clamp); }
    else if clamp < 0.0 { o = o.max(clamp); }
    o
}

/// Vulkan-spec depth compare.  Float NaN behaves correctly
/// out of the box: every comparison with NaN is false, so
/// NaN depths fail every test except `Always`.
fn depth_compare(new: f32, old: f32, op: CompareOp) -> bool {
    match op {
        CompareOp::Never          => false,
        CompareOp::Less           => new <  old,
        CompareOp::Equal          => new == old,
        CompareOp::LessOrEqual    => new <= old,
        CompareOp::Greater        => new >  old,
        CompareOp::NotEqual       => new != old,
        CompareOp::GreaterOrEqual => new >= old,
        CompareOp::Always         => true,
    }
}

/// Resolve the depth + stencil tests for one fragment against a
/// given depth value, write back depth on pass, and return
/// whether the fragment survives to colour output.
///
/// Shared by the early-Z path (`depth_value` = interpolated
/// window depth, run before the FS) and the late-Z path
/// (`depth_value` = the FS's clamped `gl_FragDepth`, run after).
/// Stencil writeback always happens (stencil writes persist even
/// when the depth test fails); the depth-fail stencil op fires
/// when stencil passes but depth doesn't.
#[allow(clippy::too_many_arguments)]
fn resolve_depth_stencil(
    depth: Option<&mut [f32]>,
    stencil: Option<&mut [u8]>,
    stencil_old: Option<u8>,
    stencil_pass: bool,
    pixel_lin_local: usize,
    depth_value: f32,
    depth_bounds: Option<(f32, f32)>,
    depth_compare_op: CompareOp,
    depth_write: bool,
    stencil_face: Option<StencilFaceState>,
) -> bool {
    // Depth compare + bounds (bounds tests the EXISTING buffer
    // value, not the incoming fragment).  Skipped when stencil
    // already failed -- the depth-fail op must not fire then.
    let depth_pass = if !stencil_pass {
        true
    } else if let Some(db) = depth.as_deref() {
        if let Some((b_min, b_max)) = depth_bounds {
            let existing = db[pixel_lin_local];
            if !(existing >= b_min && existing <= b_max) {
                false
            } else {
                depth_compare(depth_value, db[pixel_lin_local], depth_compare_op)
            }
        } else {
            depth_compare(depth_value, db[pixel_lin_local], depth_compare_op)
        }
    } else { true };

    // Stencil op selection + writeback.
    if let (Some(face), Some(sbuf), Some(old)) =
        (stencil_face, stencil, stencil_old)
    {
        let op = if !stencil_pass {
            face.fail_op
        } else if !depth_pass {
            face.depth_fail_op
        } else {
            face.pass_op
        };
        let new_val: u8 = match op {
            StencilOp::Keep              => old,
            StencilOp::Zero              => 0,
            StencilOp::Replace           => face.reference,
            StencilOp::IncrementAndClamp => old.saturating_add(1),
            StencilOp::DecrementAndClamp => old.saturating_sub(1),
            StencilOp::Invert            => !old,
            StencilOp::IncrementAndWrap  => old.wrapping_add(1),
            StencilOp::DecrementAndWrap  => old.wrapping_sub(1),
        };
        let written = (old & !face.write_mask) | (new_val & face.write_mask);
        sbuf[pixel_lin_local] = written;
    }

    if !stencil_pass || !depth_pass { return false; }

    // Depth writeback (post-pass) gated on `depth_write`.
    if let Some(db) = depth {
        if depth_write { db[pixel_lin_local] = depth_value; }
    }
    true
}

/// Pineda edge function: signed 2-area of the triangle
/// formed by points A, B, P.  Positive on one side of
/// directed edge A→B, negative on the other, zero on the
/// edge itself.
#[inline]
/// `OpKill` (252), `OpTerminateInvocation` (4416) or
/// `OpDemoteToHelperInvocation` (5380) anywhere in a SPIR-V
/// module; true for a module whose instruction stream does not walk.
fn spirv_has_discard(bytes: &[u8]) -> bool {
    const OP_KILL: u32 = 252;
    const OP_TERMINATE_INVOCATION: u32 = 4416;
    const OP_DEMOTE_TO_HELPER_INVOCATION: u32 = 5380;
    let words: Vec<u32> = bytes.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let mut i = 5;
    while i < words.len() {
        let (count, op) = ((words[i] >> 16) as usize, words[i] & 0xFFFF);
        if op == OP_KILL || op == OP_TERMINATE_INVOCATION || op == OP_DEMOTE_TO_HELPER_INVOCATION || count == 0 {
            return true;
        }
        i += count;
    }
    i != words.len()
}

/// The fragment was discarded: its shader left `FS_DISCARD_DEPTH_BITS`
/// in `out_depth`.
#[inline]
fn discarded(out_depth: f32) -> bool {
    out_depth.to_bits() == atrium_spv_ir::FS_DISCARD_DEPTH_BITS
}

fn edge_fn(a: (f32, f32), b: (f32, f32), p: (f32, f32)) -> f32 {
    (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)
}

#[inline(always)]
fn is_top_left_edge(p: (f32, f32), q: (f32, f32), ccw: bool) -> bool {
    let (p, q) = if ccw { (p, q) } else { (q, p) };
    (p.1 == q.1 && q.0 > p.0) || q.1 < p.1
}

trait EdgeMaskLane: Copy {
    type Mask: Copy + std::ops::BitAnd<Output = Self::Mask>;
    fn gt_zero(self) -> Self::Mask;
    fn ge_zero(self) -> Self::Mask;
    fn lt_zero(self) -> Self::Mask;
    fn le_zero(self) -> Self::Mask;
    fn all_false() -> Self::Mask;
}

impl EdgeMaskLane for f32 {
    type Mask = bool;
    #[inline(always)] fn gt_zero(self) -> bool { self > 0.0 }
    #[inline(always)] fn ge_zero(self) -> bool { self >= 0.0 }
    #[inline(always)] fn lt_zero(self) -> bool { self < 0.0 }
    #[inline(always)] fn le_zero(self) -> bool { self <= 0.0 }
    #[inline(always)] fn all_false() -> bool { false }
}

impl EdgeMaskLane for std::simd::f32x8 {
    type Mask = std::simd::Mask<i32, 8>;
    #[inline(always)]
    fn gt_zero(self) -> Self::Mask {
        use std::simd::cmp::SimdPartialOrd;
        self.simd_gt(Self::splat(0.0))
    }
    #[inline(always)]
    fn ge_zero(self) -> Self::Mask {
        use std::simd::cmp::SimdPartialOrd;
        self.simd_ge(Self::splat(0.0))
    }
    #[inline(always)]
    fn lt_zero(self) -> Self::Mask {
        use std::simd::cmp::SimdPartialOrd;
        self.simd_lt(Self::splat(0.0))
    }
    #[inline(always)]
    fn le_zero(self) -> Self::Mask {
        use std::simd::cmp::SimdPartialOrd;
        self.simd_le(Self::splat(0.0))
    }
    #[inline(always)]
    fn all_false() -> Self::Mask {
        Self::Mask::splat(false)
    }
}

#[inline(always)]
fn edges_inside<T: EdgeMaskLane>(
    we0: T,
    we1: T,
    we2: T,
    total_edge: f32,
    top_left: [bool; 3],
) -> T::Mask {
    if total_edge > 0.0 {
        let ok0 = if top_left[0] { we0.ge_zero() } else { we0.gt_zero() };
        let ok1 = if top_left[1] { we1.ge_zero() } else { we1.gt_zero() };
        let ok2 = if top_left[2] { we2.ge_zero() } else { we2.gt_zero() };
        ok0 & ok1 & ok2
    } else if total_edge < 0.0 {
        let ok0 = if top_left[0] { we0.le_zero() } else { we0.lt_zero() };
        let ok1 = if top_left[1] { we1.le_zero() } else { we1.lt_zero() };
        let ok2 = if top_left[2] { we2.le_zero() } else { we2.lt_zero() };
        ok0 & ok1 & ok2
    } else {
        T::all_false()
    }
}

/// Read-only per-triangle setup shared across all
/// parallel stripe tasks (R.7).  All fields are Send +
/// Sync.
pub(crate) struct TriangleSetup {
    a: (f32, f32),
    b: (f32, f32),
    c: (f32, f32),
    /// Total signed 2-area of the triangle (sum of the
    /// three Pineda edge functions at any point).
    total_edge: f32,
    /// NDC positions for perspective-correct varying
    /// interpolation and gl_FragCoord.z computation.
    ndc: [[f32; 3]; 3],
    /// 1/w per vertex for the perspective denominator.
    inv_w: [f32; 3],
    /// Varying lanes as `[v0, v1 - v0, v2 - v0]`, so that a lane
    /// equal at all three vertices interpolates to exactly that value
    /// (`varying_at`).  Owned (not borrowed) so a batch of
    /// per-triangle setups can be collected into a Vec and rasterized
    /// in one pass-level dispatch (P1b).
    varying_plane: [Vec<f32>; 3],
    /// `Flat` lanes and the provoking vertex's bits for them, written
    /// over the interpolated lanes at every pixel.
    flat: Vec<(usize, u32)>,
    /// Number of f32 varying lanes per vertex.
    n: usize,
    /// Bytes per varying lane group (`n * 4`).
    varying_bytes: usize,
    /// Triangle bbox in screen pixels.
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    /// Tile-grid bbox X range (in tile units of
    /// `TILE_SIZE` pixels).  Y range is handled by the
    /// per-stripe task filter at the call site (each task
    /// already knows its own `stripe_y`).
    tile_min_x: i32,
    tile_max_x: i32,
    /// Image width in pixels (for row-major indexing).
    width: u32,
    /// Mirror of `DrawTriangle::depth_write`.  When `false`,
    /// the rasterizer evaluates the depth test for colour-
    /// output gating but leaves the depth buffer unmodified.
    depth_write: bool,
    /// Mirror of `DrawTriangle::depth_compare_op`.
    depth_compare_op: CompareOp,
    /// Mirror of `DrawTriangle::depth_bounds`.
    depth_bounds: Option<(f32, f32)>,
    /// Mirror of `DrawTriangle::stencil`, with the per-face
    /// state already resolved at triangle setup based on
    /// `total_edge` sign + `draw.front_face`.  `None` means
    /// no stencil testing.
    stencil_face: Option<StencilFaceState>,
    /// Precomputed depth-bias offset to add to the windowed
    /// depth at each pixel.  `0.0` when no bias is active.
    depth_bias_offset: f32,
    /// Viewport depth range (`vkCmdSetViewport`'s
    /// `min_depth` / `max_depth`).  Used to remap the
    /// interpolated NDC.z into windowed-depth space before
    /// the depth test + buffer write + FS frag_coord.z
    /// hand-off.  Defaults to `(0.0, 1.0)` (identity) when
    /// the caller didn't supply a viewport.
    depth_min: f32,
    depth_max: f32,
    /// Whether this triangle is front-facing: its screen-space
    /// winding matches the pipeline's `VkFrontFace`.  Passed to
    /// the FS as `gl_FrontFacing` (the trailing `front_facing`
    /// parameter).  Computed once per triangle from
    /// `total_edge`'s sign + `draw.front_face`.
    front_facing: bool,
    /// `gl_PrimitiveID` for this triangle (mirror of
    /// `DrawTriangle::primitive_id`).
    primitive_id: u32,
    /// Mirror of `DrawTriangle::fs_writes_depth`: select the
    /// late-depth path (test/write against the FS's gl_FragDepth)
    /// over the default early-Z path.
    fs_writes_depth: bool,
    /// Index into the per-pass `draws` / `fs_mains` arrays
    /// (`rasterize_pass`).  Identifies which draw's shared state
    /// (`DrawTriangle` + `FsMain`) this triangle belongs to when a
    /// whole render pass's triangles are rasterized in one dispatch
    /// (P1b.2).  `build_triangle_setups` leaves it 0; the per-pass
    /// accumulator stamps it before the flush.
    pub(crate) draw_idx: u32,
    /// Axis-aligned rect fast path: when `Some([x0,y0,x1,y1])`, this
    /// setup stands in for a const-fill axis-aligned QUAD (its two
    /// triangles were merged at build time, the twin dropped).  The
    /// rasterizer fills the pixels whose centre is in `[x0,x1) × [y0,y1)`
    /// (the GPU top-left fill rule — single coverage, no shared-diagonal
    /// double-blend) directly, with NO per-pixel edge function / barycentric
    /// / per-triangle dispatch.  Only set for `cfast`-eligible draws, so
    /// the rasterizer always has a `CFast` to write with.
    pub(crate) rect: Option<[f32; 4]>,
    /// Textured rect fast path: when a `rect` setup also carries this,
    /// the quad is a texture BLIT (glyph/sprite — `DrawTriangle::fs_texblit`
    /// set), and `[u0,v0,u1,v1]` are the texture coords at the rect's
    /// `(x0,y0)` and `(x1,y1)` corners.  UV is axis-aligned + affine over
    /// the rect, so per-pixel UV needs no barycentric / perspective work.
    pub(crate) rect_uv: Option<[f32; 4]>,
    /// Vulkan top-left tie-breaker flags for edges (b->c, c->a, a->b): when
    /// `true`, an edge value of `0.0` counts as inside; when `false`, `0.0`
    /// is outside so shared diagonals and right/bottom edges are not double-
    /// or over-drawn.
    pub(crate) top_left: [bool; 3],
}

impl TriangleSetup {
    /// At screen-space barycentrics `b0, b1, b2`: the interpolated `w`
    /// (zero where `1/w` interpolates to zero) and the
    /// perspective-correct weights of vertices 1 and 2.
    #[inline]
    fn perspective(&self, b0: f32, b1: f32, b2: f32) -> (f32, f32, f32) {
        let iw = b0 * self.inv_w[0] + b1 * self.inv_w[1] + b2 * self.inv_w[2];
        let w = if iw == 0.0 { 0.0 } else { 1.0 / iw };
        (w, b1 * self.inv_w[1] * w, b2 * self.inv_w[2] * w)
    }

    /// Varying lane `k` at perspective weights `p1, p2` (from
    /// `perspective`). Exactly the vertices' value where all three
    /// agree, so a constant stays constant and its derivatives are zero.
    #[inline]
    fn varying_at(&self, k: usize, p1: f32, p2: f32) -> f32 {
        self.varying_plane[0][k] + p1 * self.varying_plane[1][k] + p2 * self.varying_plane[2][k]
    }

    /// Varying lane `k` at vertex `i`.
    fn vertex_varying(&self, i: usize, k: usize) -> f32 {
        let v0 = self.varying_plane[0][k];
        if i == 0 { v0 } else { v0 + self.varying_plane[i][k] }
    }
}

/// One stripe's mutable working set for R.7's per-stripe
/// parallelism.  A stripe is `TILE_SIZE` rows of pixels
/// (and depth, when present) — a contiguous slice in
/// row-major memory.  Different stripes are disjoint, so
/// rayon can hand each task its own `&mut` borrow without
/// synchronisation.
struct StripeWork<'p, 'd> {
    /// Stripe index (= tile row in tile-grid units).
    stripe_y: i32,
    /// `TILE_SIZE * width * 4` bytes (last stripe may be
    /// shorter when height isn't a multiple of TILE_SIZE).
    pixels: &'p mut [u8],
    /// `TILE_SIZE * width` f32 elements, or `None` when
    /// the caller didn't supply a depth buffer.
    depth: Option<&'d mut [f32]>,
    /// `TILE_SIZE * width` u8 elements, or `None` when the
    /// caller didn't supply a stencil buffer.
    stencil: Option<&'d mut [u8]>,
    /// MRT secondary colour attachments: one `TILE_SIZE *
    /// width * 4`-byte stripe slice per extra attachment.
    /// Empty for single-attachment draws.  Index = colour
    /// attachment (L+1); the FS's Location L+1 output lands
    /// in `out_color[(L+1)*4 ..]` and is scattered here.
    extra_color: Vec<&'d mut [u8]>,
    /// How each colour attachment stores a fragment (0 = `pixels`,
    /// k = `extra_color[k - 1]`); `Unorm8` past the last one.
    kinds: [TargetKind; MAX_TARGETS],
    /// Some attachment is a 32-bit kind or absent: only the scalar
    /// per-pixel path writes those.
    wide: bool,
}

/// Colour attachments a pass may bind (attachment 0 plus extras).
pub(crate) const MAX_TARGETS: usize = 8;

/// `kinds` padded to [`MAX_TARGETS`], and whether only the scalar path
/// may write them: some attachment is a 32-bit kind or absent, or an
/// extra attachment is not plain RGBA8 (the fast paths take the
/// primary's format from the draw and treat extras as RGBA8).
fn target_kinds(kinds: &[TargetKind]) -> ([TargetKind; MAX_TARGETS], bool) {
    let mut out = [TargetKind::Unorm8; MAX_TARGETS];
    for (o, k) in out.iter_mut().zip(kinds) {
        *o = *k;
    }
    let scalar_only = out.iter().any(|k| k.is_wide())
        || out[1..].iter().any(|k| *k != TargetKind::Unorm8);
    (out, scalar_only)
}

/// Per-stripe pixel loop.  Walks the tile columns that
/// overlap the triangle within this stripe; for each tile,
/// iterates the (tile ∩ triangle bbox) pixel rectangle and
/// runs the existing edge-function inside test +
/// perspective-correct varying interpolation + depth test
/// + FS call + blend + write-mask path.
///
/// All writes go through `task.pixels` / `task.depth` in
/// **stripe-local** coordinates (`py - stripe_y *
/// TILE_SIZE`) so the slice indexing matches the chunk's
/// length.
///
/// # R.8 deferred -- SIMD pixel quads
///
/// The current loop calls `fs_main` once per pixel.  Real
/// GPUs dispatch the FS in 2x2 pixel quads so derivatives
/// (`dFdx` / `dFdy`) work and lanewise SIMD is natural.
/// R.8 would change this in a coordinated way across four
/// places:
///
///   1. **FS ABI** (atrium-spv-loader::FsMain): take per-
///      input arrays sized 4 instead of scalar values
///      (e.g.  `varyings: *const [u8; 4]` for a 2x2 quad
///      worth of varyings), with a 4-bit lane-mask
///      indicating which lanes are inside the triangle.
///      out_color becomes `[[f32; 4]; 4]`; out_depth
///      becomes `[f32; 4]`.
///   2. **rasterize_stripe**: iterate in 2x2 chunks rather
///      than 1x1; pack the 4 pixel-centre coordinates into
///      the per-quad call; un-pack out_color back into
///      the stripe pixel buffer per lane mask.
///   3. **Cranelift backend** (atrium-spv-backend-cranelift):
///      lift every scalar Op to a 4-lane operation when the
///      stage is Fragment.  Either via Cranelift's first-
///      class SIMD ISel or by manually emitting 4 scalar
///      copies (the conservative path).  AccessChain +
///      Load + Store stay scalar (the per-lane gather/scatter
///      is what produces the SIMD pattern).
///   4. **Bespoke backend** (atrium-spv-backend-bespoke):
///      same lifting in the ARM64 emitter.  NEON's
///      `V0..V31` per-lane registers map naturally.  This
///      is the load-bearing perf win since each FS call
///      goes from "8 instructions per pixel" to "8
///      instructions per quad".
///
/// Together these would roughly 4x throughput on FS-bound
/// scenes (the rasterizer already does tile-level reject,
/// so vector lanes near-fully-utilised inside the triangle).
/// The arc is bounded but cross-cutting -- queued behind
/// the bespoke-compute work since both need the bespoke
/// backend's instruction scheduler to grow new patterns,
/// and doing them together avoids two ABI-break rebuilds.
/// P2.3 opt-in for the batched-span fast path (read once).  Off by
/// default: the current call-per-lane bespoke thunk is a measured
/// regression (see `bench_fs_span`); flip `ATRIUM_TIER2_SPAN=1` to
/// A/B it or once the inlined-body thunk lands.
fn span_path_enabled() -> bool {
    use std::sync::OnceLock;
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(||
        std::env::var("ATRIUM_TIER2_SPAN").map(|v| v == "1").unwrap_or(false))
}

/// P3a kill-switch (read once): `ATRIUM_TIER2_NOSIMD=1` forces the
/// scalar per-pixel path for A/B measurement + as a safety hatch.
fn scalar_forced() -> bool {
    use std::sync::OnceLock;
    static F: OnceLock<bool> = OnceLock::new();
    *F.get_or_init(||
        std::env::var("ATRIUM_TIER2_NOSIMD").map(|v| v == "1").unwrap_or(false))
}

/// Minimum triangle area (px²) to take the SIMD coverage path. The SIMD
/// rasterizer pays a fixed per-tile-row cost (f32x8 splats + 3 vector edge
/// functions + 3 vector divides for barycentrics) for ALL 8 lanes regardless
/// of how few are covered. On a large fill that amortizes (measured 1.43×
/// faster, `bench_p3a_simd`); on a tiny primitive it's pure overhead —
/// measured ~2× SLOWER on a 3200-glyph UI frame (`bench_tinyskia_vs_tier2`),
/// because each tiny glyph triangle does the full f32x8 setup for ~a handful
/// of covered pixels. Below this area the scalar per-pixel path (work ∝
/// covered pixels, no fixed setup) wins. Tuned against both benches.
/// `ATRIUM_TIER2_SIMD_MIN_AREA` overrides for A/B. Output is identical either
/// way (both paths are per-lane IEEE), so this is purely a speed gate.
fn simd_min_area() -> f32 {
    use std::sync::OnceLock;
    static A: OnceLock<f32> = OnceLock::new();
    *A.get_or_init(|| std::env::var("ATRIUM_TIER2_SIMD_MIN_AREA")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(2048.0))
}

/// Const-fill fast write: the precomputed state for a pixel-invariant,
/// no-varying, depth-disabled draw, shared by the scalar + SIMD
/// rasterizers so their writes are bit-identical by construction.
///
/// Three tiers, fastest first:
///   * `opaque_u8` — blend disabled → the constant colour is pre-
///     quantised to bytes; a covered pixel is a masked byte copy.
///   * `lut` — blend enabled but affine in dst (opaque, SrcOver, … the
///     UI common case) → the post-blend byte is a pure function of the
///     dst byte, memoized as a per-channel 256-entry table built once
///     per draw (`build_blend_lut`); a covered pixel is one table lookup
///     per channel.  No per-pixel division / float / quantise.
///   * neither — a dst-dependent blend → per-pixel `apply_blend`.
#[derive(Clone, Copy)]
struct CFast<'a> {
    src: [f32; 4],
    wm: ColorWriteMask,
    opaque_u8: Option<[u8; 4]>,
    lut: Option<&'a [[u8; 256]; 4]>,
    blend: BlendState,
    srgb: bool,
}

impl<'a> CFast<'a> {
    fn new(draw: &DrawTriangle<'a>) -> Self {
        let cc = draw.fs_const_color.unwrap();
        let src = if draw.swap_rb { [cc[2], cc[1], cc[0], cc[3]] } else { cc };
        let opaque_u8 = if !draw.blend_state.enable {
            Some([encode_dst_channel(src[0], 0, draw.srgb_target),
                  encode_dst_channel(src[1], 1, draw.srgb_target),
                  encode_dst_channel(src[2], 2, draw.srgb_target),
                  f32_to_u8(src[3])])
        } else { None };
        CFast { src, wm: draw.blend_state.write_mask, opaque_u8,
                lut: draw.fs_blend_lut, blend: draw.blend_state,
                srgb: draw.srgb_target }
    }

    /// Fill a contiguous run of `count` covered pixels from byte offset
    /// `start`.  Opaque → masked byte fill; LUT → per-channel table
    /// lookup; dst-dependent → per-pixel `write`.  Used by the scalar
    /// rasterizer's const-fill row path (a convex triangle's coverage in
    /// a row is a single contiguous span).
    fn fill_span(&self, pixels: &mut [u8], start: usize, count: usize) {
        let am = self.wm;
        let end = start + count * 4;
        // Fast path: full RGBA write mask (the common case) + an in-bounds
        // span → slice once and iterate 4-byte chunks, so the per-pixel
        // bounds checks and write-mask branches both vanish.  Bit-identical
        // to the masked loop below.
        let all_rgba = am.r && am.g && am.b && am.a;
        if all_rgba && end <= pixels.len() {
            let row = &mut pixels[start..end];
            if let Some(u8s) = self.opaque_u8 {
                for px in row.chunks_exact_mut(4) {
                    px[0] = u8s[0]; px[1] = u8s[1];
                    px[2] = u8s[2]; px[3] = u8s[3];
                }
                return;
            }
            if let Some(lut) = self.lut {
                for px in row.chunks_exact_mut(4) {
                    px[0] = lut[0][px[0] as usize];
                    px[1] = lut[1][px[1] as usize];
                    px[2] = lut[2][px[2] as usize];
                    px[3] = lut[3][px[3] as usize];
                }
                return;
            }
        }
        // General path (partial write mask, out-of-bounds tail, or
        // dst-dependent blend): per-pixel.
        for k in 0..count { self.write(pixels, start + k * 4); }
    }

    /// Fill a pixel rectangle (`count` px wide, rows `py_lo..=py_hi`) with
    /// the fill mode resolved ONCE instead of re-dispatched per row — the
    /// rect fast path's hot loop.  Bit-identical to calling `fill_span` per
    /// row.  `px_lo` / `py_*` are in pixels; rows are `width` px apart.
    fn fill_rect(&self, pixels: &mut [u8], width: usize,
                 px_lo: usize, count: usize, py_lo: usize, py_hi: usize) {
        let am = self.wm;
        let row_span = |pixels: &mut [u8], py: usize| -> Option<(usize, usize)> {
            let start = (py * width + px_lo) * 4;
            let end = start + count * 4;
            if end <= pixels.len() { Some((start, end)) } else { None }
        };
        if am.r && am.g && am.b && am.a {
            if let Some(u8s) = self.opaque_u8 {
                for py in py_lo..=py_hi {
                    if let Some((start, end)) = row_span(pixels, py) {
                        for px in pixels[start..end].chunks_exact_mut(4) {
                            px[0] = u8s[0]; px[1] = u8s[1];
                            px[2] = u8s[2]; px[3] = u8s[3];
                        }
                    }
                }
                return;
            }
            if let Some(lut) = self.lut {
                for py in py_lo..=py_hi {
                    if let Some((start, end)) = row_span(pixels, py) {
                        for px in pixels[start..end].chunks_exact_mut(4) {
                            px[0] = lut[0][px[0] as usize];
                            px[1] = lut[1][px[1] as usize];
                            px[2] = lut[2][px[2] as usize];
                            px[3] = lut[3][px[3] as usize];
                        }
                    }
                }
                return;
            }
        }
        for py in py_lo..=py_hi {
            self.fill_span(pixels, (py * width + px_lo) * 4, count);
        }
    }

    /// Write one covered pixel at byte offset `idx` into `pixels`.
    #[inline(always)]
    fn write(&self, pixels: &mut [u8], idx: usize) {
        if idx + 4 > pixels.len() { return; }
        let am = self.wm;
        if let Some(u8s) = self.opaque_u8 {
            if am.r { pixels[idx]     = u8s[0]; }
            if am.g { pixels[idx + 1] = u8s[1]; }
            if am.b { pixels[idx + 2] = u8s[2]; }
            if am.a { pixels[idx + 3] = u8s[3]; }
            return;
        }
        if let Some(lut) = self.lut {
            if am.r { pixels[idx]     = lut[0][pixels[idx]     as usize]; }
            if am.g { pixels[idx + 1] = lut[1][pixels[idx + 1] as usize]; }
            if am.b { pixels[idx + 2] = lut[2][pixels[idx + 2] as usize]; }
            if am.a { pixels[idx + 3] = lut[3][pixels[idx + 3] as usize]; }
            return;
        }
        let dst = [
            decode_dst_channel(pixels[idx],     0, self.srgb),
            decode_dst_channel(pixels[idx + 1], 1, self.srgb),
            decode_dst_channel(pixels[idx + 2], 2, self.srgb),
            pixels[idx + 3] as f32 / 255.0,
        ];
        let fin = apply_blend(&self.blend, self.src, dst);
        if am.r { pixels[idx]     = encode_dst_channel(fin[0], 0, self.srgb); }
        if am.g { pixels[idx + 1] = encode_dst_channel(fin[1], 1, self.srgb); }
        if am.b { pixels[idx + 2] = encode_dst_channel(fin[2], 2, self.srgb); }
        if am.a { pixels[idx + 3] = f32_to_u8(fin[3]); }
    }
}

/// Shared eligibility test for the const-fill fast write, used by both
/// the scalar/SIMD `cfast` precompute and the `simd_ok` gate (so a
/// const glyph that *will* take cfast is routed to the SIMD coverage
/// path regardless of its tiny area).  Does NOT check MRT
/// (`task.extra_color`) — the SIMD path's `simd_ok` already excludes it
/// and the scalar precompute adds it explicitly.
fn cfast_eligible(setup: &TriangleSetup, draw: &DrawTriangle<'_>) -> bool {
    draw.fs_const_color.is_some()
        && setup.n == 0
        && !setup.fs_writes_depth
        && setup.depth_compare_op == CompareOp::Always
        && !setup.depth_write
        && setup.depth_bounds.is_none()
        && setup.stencil_face.is_none()
        && draw.sample_count == 1
}

/// Geometry-side eligibility for merging a triangle into a rect: no
/// varyings, no depth/stencil effect (the same conditions `cfast`
/// needs, minus the draw-level ones the caller checks).
fn setup_rect_ok(s: &TriangleSetup) -> bool {
    s.n == 0
        && !s.fs_writes_depth
        && s.depth_compare_op == CompareOp::Always
        && !s.depth_write
        && s.depth_bounds.is_none()
        && s.stencil_face.is_none()
}

/// If two triangle setups together tile an axis-aligned rectangle
/// (their 6 vertices are the 4 rect corners, two shared along the
/// diagonal), return its screen-space bounds `[x0,y0,x1,y1]`.  Exact
/// f32 compares are fine: the shared corners come from the same
/// transformed vertices, bit-for-bit.
fn try_merge_rect(s0: &TriangleSetup, s1: &TriangleSetup) -> Option<[f32; 4]> {
    let pts = [s0.a, s0.b, s0.c, s1.a, s1.b, s1.c];
    let mut x0 = f32::INFINITY; let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY; let mut y1 = f32::NEG_INFINITY;
    for p in pts {
        x0 = x0.min(p.0); x1 = x1.max(p.0);
        y0 = y0.min(p.1); y1 = y1.max(p.1);
    }
    if !(x0 < x1 && y0 < y1) { return None; }
    // Every vertex must sit on a rect corner.
    for p in pts {
        if !((p.0 == x0 || p.0 == x1) && (p.1 == y0 || p.1 == y1)) {
            return None;
        }
    }
    // All four corners present.
    let has = |cx: f32, cy: f32| pts.iter().any(|p| p.0 == cx && p.1 == cy);
    if has(x0, y0) && has(x0, y1) && has(x1, y0) && has(x1, y1) {
        Some([x0, y0, x1, y1])
    } else { None }
}

/// Merge adjacent const-fill triangle pairs that form axis-aligned
/// rects: the first setup of the pair gets `rect = Some(bounds)` and
/// stands in for the whole quad; its twin is dropped.  Moves elements
/// (no clone, O(n)).  Only call when the draw is const-fill + single-
/// sample + non-MRT (so the rasterizer always has a `CFast` to fill the
/// rect with — there's no triangle left to fall back to).
pub(crate) fn merge_rect_setups(setups: &mut Vec<TriangleSetup>) {
    if setups.len() < 2 { return; }
    let src = std::mem::take(setups);
    let mut out = Vec::with_capacity(src.len());
    let mut it = src.into_iter().peekable();
    while let Some(mut s0) = it.next() {
        if setup_rect_ok(&s0) {
            if let Some(s1) = it.peek() {
                if setup_rect_ok(s1) {
                    if let Some(bounds) = try_merge_rect(&s0, s1) {
                        s0.rect = Some(bounds);
                        it.next(); // drop the twin
                        out.push(s0);
                        continue;
                    }
                }
            }
        }
        out.push(s0);
    }
    *setups = out;
}

/// Fill an axis-aligned rect setup's covered pixels in this stripe.
/// Single coverage via the GPU top-left rule: a pixel is covered when
/// its centre `(px+0.5, py+0.5)` lies in `[x0,x1) × [y0,y1)` — the
/// left/top edges inclusive, right/bottom exclusive (so abutting rects
/// tile without double-drawing the seam).  No edge functions, no
/// per-pixel coverage test: the covered pixel rectangle is computed
/// directly and handed to `CFast::fill_span` row by row.
#[inline]
fn rasterize_rect(cf: &CFast<'_>, pixels: &mut [u8], setup: &TriangleSetup,
                  bounds: [f32; 4], stripe_pixel_y: i32) {
    let [x0, y0, x1, y1] = bounds;
    // Half-open [v0, v1): centre c >= v0  →  px >= ceil(v0 - 0.5);
    //                     centre c <  v1  →  px <= ceil(v1 - 0.5) - 1.
    let px_min = (x0 - 0.5).ceil() as i32;
    let px_max = (x1 - 0.5).ceil() as i32 - 1;
    let py_min = (y0 - 0.5).ceil() as i32;
    let py_max = (y1 - 0.5).ceil() as i32 - 1;
    // Clamp X to the framebuffer; intersect Y with this stripe.
    let px_lo = px_min.max(0);
    let px_hi = px_max.min(setup.width as i32 - 1);
    if px_lo > px_hi { return; }
    let sy_lo = py_min.max(stripe_pixel_y);
    let sy_hi = py_max.min(stripe_pixel_y + TILE_SIZE - 1);
    if sy_lo > sy_hi { return; }
    let count = (px_hi - px_lo + 1) as usize;
    let py_lo = (sy_lo - stripe_pixel_y) as usize;
    let py_hi = (sy_hi - stripe_pixel_y) as usize;
    cf.fill_rect(pixels, setup.width as usize, px_lo as usize, count, py_lo, py_hi);
}

/// Geometry-side eligibility for merging a TEXTURED triangle into a rect:
/// exactly one vec2 (UV) varying, no depth/stencil effect.
fn setup_textured_rect_ok(s: &TriangleSetup) -> bool {
    s.n == 2
        && !s.fs_writes_depth
        && s.depth_compare_op == CompareOp::Always
        && !s.depth_write
        && s.depth_bounds.is_none()
        && s.stencil_face.is_none()
}

/// If two textured-quad setups tile an axis-aligned rect AND their UVs
/// are axis-aligned + affine over it (u depends only on x, v only on y,
/// no perspective — every w == 1), return the position bounds
/// `[x0,y0,x1,y1]` and the UV bounds `[u0,v0,u1,v1]` (at the (x0,y0)
/// and (x1,y1) corners).  `None` keeps the pair as triangles (the
/// general per-pixel path stays correct, just slower).
fn try_merge_textured_rect(s0: &TriangleSetup, s1: &TriangleSetup)
    -> Option<([f32; 4], [f32; 4])>
{
    // Perspective would make UV non-affine in screen space.
    if s0.inv_w.iter().chain(s1.inv_w.iter()).any(|&w| w != 1.0) {
        return None;
    }
    let bounds = try_merge_rect(s0, s1)?;
    let [x0, y0, x1, y1] = bounds;
    let uv_of = |s: &TriangleSetup, i: usize| (s.vertex_varying(i, 0), s.vertex_varying(i, 1));
    let verts = [
        (s0.a, uv_of(s0, 0)), (s0.b, uv_of(s0, 1)), (s0.c, uv_of(s0, 2)),
        (s1.a, uv_of(s1, 0)), (s1.b, uv_of(s1, 1)), (s1.c, uv_of(s1, 2)),
    ];
    fn upd(slot: &mut Option<f32>, val: f32) -> bool {
        match *slot { Some(p) => p == val, None => { *slot = Some(val); true } }
    }
    let (mut u0, mut u1, mut v0, mut v1) = (None, None, None, None);
    for ((px, py), (u, v)) in verts {
        let ok_u = if px == x0 { upd(&mut u0, u) }
                   else if px == x1 { upd(&mut u1, u) } else { false };
        let ok_v = if py == y0 { upd(&mut v0, v) }
                   else if py == y1 { upd(&mut v1, v) } else { false };
        if !ok_u || !ok_v { return None; }
    }
    Some((bounds, [u0?, v0?, u1?, v1?]))
}

/// Merge adjacent textured-quad pairs that form axis-aligned rects with
/// affine UV (see `try_merge_textured_rect`): the first setup gets
/// `rect` + `rect_uv`, the twin is dropped.  Caller gates on the FS
/// being a pure blit + a single bound texture.
pub(crate) fn merge_textured_rects(setups: &mut Vec<TriangleSetup>) {
    if setups.len() < 2 { return; }
    let src = std::mem::take(setups);
    let mut out = Vec::with_capacity(src.len());
    let mut it = src.into_iter().peekable();
    while let Some(mut s0) = it.next() {
        if setup_textured_rect_ok(&s0) {
            if let Some(s1) = it.peek() {
                if setup_textured_rect_ok(s1) {
                    if let Some((bounds, uv)) = try_merge_textured_rect(&s0, s1) {
                        s0.rect = Some(bounds);
                        s0.rect_uv = Some(uv);
                        it.next();
                        out.push(s0);
                        continue;
                    }
                }
            }
        }
        out.push(s0);
    }
    *setups = out;
}

/// Fill an axis-aligned TEXTURED rect (a glyph/sprite blit) in this
/// stripe.  Top-left coverage (like `rasterize_rect`); per pixel,
/// affine UV from the rect's corners (no barycentric / perspective),
/// one `atrium_tex_sample_2d` (the SAME helper the compiled FS calls —
/// so the sampled texel is identical, just without the per-pixel
/// `fs_main` FFI), then the draw's blend + write.  The TexDesc* /
/// SamplerDesc* live in `uniforms` at `UNIFORMS_DESC_BASE + binding*16`.
#[inline]
fn rasterize_textured_rect(
    pixels: &mut [u8], setup: &TriangleSetup, draw: &DrawTriangle<'_>,
    bounds: [f32; 4], uv: [f32; 4], binding: u32, stripe_pixel_y: i32,
) {
    let [x0, y0, x1, y1] = bounds;
    let [u0, v0, u1, v1] = uv;
    let Some(slot) = (binding as usize).checked_mul(16).and_then(|o| UNIFORMS_DESC_BASE.checked_add(o)) else { return; };
    let Some(slot_end) = slot.checked_add(16) else { return; };
    if draw.uniforms.len() < slot_end { return; }
    let tex_ptr = u64::from_le_bytes(
        draw.uniforms[slot..slot + 8].try_into().unwrap()) as *const TexDesc;
    let samp_ptr = u64::from_le_bytes(
        draw.uniforms[slot + 8..slot + 16].try_into().unwrap())
        as *const atrium_spv_runtime::SamplerDesc;
    if tex_ptr.is_null() || samp_ptr.is_null() { return; }
    let bs = &draw.blend_state;
    let wm = bs.write_mask;
    let px_min = (x0 - 0.5).ceil() as i32;
    let px_max = (x1 - 0.5).ceil() as i32 - 1;
    let py_min = (y0 - 0.5).ceil() as i32;
    let py_max = (y1 - 0.5).ceil() as i32 - 1;
    let px_lo = px_min.max(0);
    let px_hi = px_max.min(setup.width as i32 - 1);
    if px_lo > px_hi { return; }
    let sy_lo = py_min.max(stripe_pixel_y);
    let sy_hi = py_max.min(stripe_pixel_y + TILE_SIZE - 1);
    let inv_dx = if x1 != x0 { 1.0 / (x1 - x0) } else { 0.0 };
    let inv_dy = if y1 != y0 { 1.0 / (y1 - y0) } else { 0.0 };
    let width = setup.width as usize;
    // SAFETY: descriptor pointer comes from the daemon-built table and
    // outlives the draw.
    let t = unsafe { &*tex_ptr };
    // SAFETY: sampler descriptor pointer comes from the daemon-built table and
    // outlives the draw.
    let s = unsafe { &*samp_ptr };
    if t.data.is_null() || t.width == 0 || t.height == 0 {
        return;
    }
    // Inline fast path for the glyph-common sampler: nearest + clamp-to-edge
    // + RGBA8, single-mip.  Bit-identical to `atrium_tex_sample_2d`'s nearest
    // branch (x = u*w-0.5, round, clamp(0,n-1), byte/255).  Any other
    // filter / wrap / format falls back to the extern helper per pixel.
    let nearest_rgba8 = s.mag_filter == 0 && s.wrap_s == 0 && s.wrap_t == 0
        && t.format == 0
        && (t.stride_bytes as usize) >= (t.width as usize).saturating_mul(4);
    let (tw, th, tstride, tdata) =
        (t.width as i32, t.height as i32, t.stride_bytes as usize, t.data);
    let (twf, thf) = (t.width as f32, t.height as f32);
    for py in sy_lo..=sy_hi {
        let cy = py as f32 + 0.5;
        let v = v0 + (v1 - v0) * ((cy - y0) * inv_dy);
        let row = (py - stripe_pixel_y) as usize * width;
        let row_tex_off = if nearest_rgba8 {
            let yi = ((v * thf - 0.5).round() as i32).clamp(0, th - 1);
            yi as usize * tstride
        } else { 0 };
        for px in px_lo..=px_hi {
            let cx = px as f32 + 0.5;
            let u = u0 + (u1 - u0) * ((cx - x0) * inv_dx);
            let tex = if nearest_rgba8 {
                let xi = ((u * twf - 0.5).round() as i32).clamp(0, tw - 1);
                let off = row_tex_off + xi as usize * 4;
                // SAFETY: off < height*stride; data has that many bytes.
                unsafe {
                    [*tdata.add(off)     as f32 / 255.0,
                     *tdata.add(off + 1) as f32 / 255.0,
                     *tdata.add(off + 2) as f32 / 255.0,
                     *tdata.add(off + 3) as f32 / 255.0]
                }
            } else {
                let mut o = [0.0f32; 4];
                // SAFETY: as above; out buffer is 4 f32.
                unsafe {
                    atrium_spv_runtime::atrium_tex_sample_2d(
                        tex_ptr, samp_ptr, u, v, o.as_mut_ptr());
                }
                o
            };
            let src = if draw.swap_rb {
                [tex[2], tex[1], tex[0], tex[3]]
            } else { tex };
            let idx = (row + px as usize) * 4;
            if idx + 4 > pixels.len() { continue; }
            let dst = [
                decode_dst_channel(pixels[idx],     0, draw.srgb_target),
                decode_dst_channel(pixels[idx + 1], 1, draw.srgb_target),
                decode_dst_channel(pixels[idx + 2], 2, draw.srgb_target),
                pixels[idx + 3] as f32 / 255.0,
            ];
            let fin = if bs.enable { apply_blend(bs, src, dst) } else { src };
            if wm.r { pixels[idx]     = encode_dst_channel(fin[0], 0, draw.srgb_target); }
            if wm.g { pixels[idx + 1] = encode_dst_channel(fin[1], 1, draw.srgb_target); }
            if wm.b { pixels[idx + 2] = encode_dst_channel(fin[2], 2, draw.srgb_target); }
            if wm.a { pixels[idx + 3] = f32_to_u8(fin[3]); }
        }
    }
}

/// Fill one tile-row's covered span for a const-fill draw.  A convex
/// triangle's coverage at a fixed `y` is `{px : all edges ≥ 0}` (or all
/// ≤ 0 for CW) — the intersection of three half-lines, i.e. a single
/// contiguous interval `[xL, xR]`.  We locate it with the SAME
/// per-pixel `edge_fn` test the scalar loop uses (so the covered set is
/// bit-identical), then hand the run to `CFast::fill_span` for the
/// vectorized write.  Degenerate (`total_edge == 0`) triangles write
/// nothing, matching the per-pixel path's `continue`.
#[inline]
fn cfast_fill_row(cf: &CFast<'_>, pixels: &mut [u8], setup: &TriangleSetup,
                  py: i32, t_min_x: i32, t_max_x: i32, stripe_pixel_y: i32) {
    if setup.total_edge == 0.0 { return; }
    let (a, b, c) = (setup.a, setup.b, setup.c);
    let cy = py as f32 + 0.5;
    let inside = |px: i32| -> bool {
        let cx = px as f32 + 0.5;
        let we0 = edge_fn(b, c, (cx, cy));
        let we1 = edge_fn(c, a, (cx, cy));
        let we2 = edge_fn(a, b, (cx, cy));
        edges_inside(we0, we1, we2, setup.total_edge, setup.top_left)
    };
    let mut xl = t_min_x;
    while xl <= t_max_x && !inside(xl) { xl += 1; }
    if xl > t_max_x { return; }
    let mut xr = t_max_x;
    while xr > xl && !inside(xr) { xr -= 1; }
    let py_local = (py - stripe_pixel_y) as usize;
    let row = py_local * (setup.width as usize);
    let start = (row + xl as usize) * 4;
    cf.fill_span(pixels, start, (xr - xl + 1) as usize);
}

fn rasterize_stripe(
    task: &mut StripeWork<'_, '_>,
    setup: &TriangleSetup,
    draw: &DrawTriangle<'_>,
    fs_main: atrium_spv_loader::FsMain,
    fs_span: Option<atrium_spv_loader::FsSpanMain>,
) {
    // The fast paths write attachment 0 in the draw's format; anything
    // else takes the scalar store below.
    // Only the per-pixel loop below resolves depth after a discarding
    // shader has run.
    let scalar_only = task.wide || draw.color_slots & 1 == 0 || draw.fs_discards;
    let tile_y = task.stripe_y;
    let stripe_pixel_y = tile_y * TILE_SIZE;

    // Axis-aligned rect fast path: a const-fill quad merged at build
    // time (`merge_rect_setups`).  Fill its covered pixels directly —
    // no edge functions, no per-pixel coverage test, no per-triangle
    // dispatch for the dropped twin.  Rect setups are only created for
    // const-fill, single-sample, non-MRT draws, so `CFast::new` always
    // has a constant colour to write.  Taken before the span/SIMD gates
    // so LARGE rects (backgrounds, panels) profit too, not just glyphs.
    if let (Some(bounds), false) = (setup.rect, scalar_only) {
        match (draw.fs_texblit, setup.rect_uv) {
            // Textured rect (glyph/sprite blit): inline the sample.
            (Some(binding), Some(uv)) => rasterize_textured_rect(
                task.pixels, setup, draw, bounds, uv, binding, stripe_pixel_y),
            // Const-fill rect.
            _ => {
                let cf = CFast::new(draw);
                rasterize_rect(&cf, task.pixels, setup, bounds, stripe_pixel_y);
            }
        }
        return;
    }

    // P2.3 — span fast path: shade a tile-row's covered pixels in
    // one `fs_span` call instead of one `fs_main` call per pixel.
    // Gated to the simple opaque case the batched ABI supports
    // today: a span entry exists, single-sample, no stencil, no
    // late-depth, no implicit-LOD / derivatives quad dependency, no
    // MRT (single colour attachment), source-replace blend, and no
    // depth-buffer effect (compare Always + no write — e.g. the
    // depth-disabled draws P1b.2 normalises to that).  Everything
    // else falls through to the per-pixel path below, byte-for-byte
    // unchanged.
    //
    // OFF by default: the bespoke span thunk is *call-per-lane*
    // (BL fs_main per lane), which `bench_fs_span` measured ~17%
    // SLOWER than the per-pixel path at 4K — the per-lane bl +
    // fs_main prologue + the SoA gather/scatter exceed the
    // amortized FFI-crossing saving.  The path is correct + fully
    // wired; it becomes a win once the bespoke thunk is upgraded to
    // an inlined-body lane loop (FS prologue/body once per span).
    // `ATRIUM_TIER2_SPAN=1` opts in for A/B + future bring-up.
    let span_ok = span_path_enabled()
        && !scalar_only
        && fs_span.is_some()
        && draw.sample_count == 1
        && setup.stencil_face.is_none()
        && !setup.fs_writes_depth
        && !draw.compute_implicit_lod
        && !draw.uses_derivatives
        && task.extra_color.is_empty()
        && !draw.blend_state.enable
        && setup.depth_compare_op == CompareOp::Always
        && !setup.depth_write;
    if span_ok {
        rasterize_stripe_span(task, setup, draw, fs_span.unwrap());
        return;
    }

    // P3a — SIMD fast path: vectorize the per-pixel coverage (3
    // edge functions + inside test) and perspective-correct varying
    // interpolation across a tile-row's 8 lanes (`f32x8`, NEON/SSE),
    // then call `fs_main` per covered lane and write.  Same simple
    // gate as the span path (single-sample, no stencil / late-depth
    // / implicit-LOD / derivatives / MRT, source-replace blend, no
    // depth-buffer effect) so the scalar path below keeps every
    // feature-heavy rung byte-for-byte unchanged.  The SIMD math is
    // per-lane IEEE (no FMA contraction), so output is bit-identical
    // to the scalar loop.  ON by default — this is the dominant
    // compositor (opaque-fill) win; `ATRIUM_TIER2_NOSIMD=1` forces
    // the scalar path for A/B.
    // Depth (test/write/bounds) + blend ARE handled — per lane in
    // the scatter via the SAME resolve_depth_stencil / apply_blend
    // the scalar path uses, so output stays bit-identical; only the
    // SIMD-able coverage + interpolation are vectorized.  Excluded:
    // stencil, MSAA, MRT, implicit-LOD, derivatives, and late-depth
    // (gl_FragDepth) — those keep the scalar path.
    let simd_ok = !scalar_forced()
        && !scalar_only
        && draw.sample_count == 1
        && setup.stencil_face.is_none()
        && !setup.fs_writes_depth
        && !draw.compute_implicit_lod
        && !draw.uses_derivatives
        && task.extra_color.is_empty()
        // Only worth the fixed per-tile-row f32x8 cost on a big-enough
        // triangle. `total_edge` is 2× the signed screen-space area, so the
        // area is |total_edge|/2; small primitives (glyphs) take the scalar
        // path, where they're ~2× faster.
        //
        // NB: routing tiny const draws here is a NET LOSS even WITH cfast
        // skipping the barycentric block — measured 13.05→15.47 (and 27.8→123
        // before cfast).  The SIMD per-(triangle,stripe) setup (soa/interp vec
        // allocs, edge-coefficient prep, full-width f32x8 coverage) costs more
        // than the scalar path's per-pixel work for a tiny prim.  Tiny const
        // glyphs stay scalar (where the affine-blend `cfast` is already cheap).
        && (setup.total_edge.abs() * 0.5) >= simd_min_area();
    if simd_ok {
        rasterize_stripe_simd(task, setup, draw, fs_main);
        return;
    }

    // Reconstruct uniform / push-constant raw pointers
    // inside the task.  Storing them in `TriangleSetup`
    // would require a `Send + Sync` wrapper around the raw
    // `*const u8`; deriving them here from the (Sync)
    // slices is simpler.
    // Implicit-LOD setup. With a multi-mip texture at binding 0, this
    // stripe's copy of the uniforms points that binding at `lod_tex`, its
    // own copy of the base TexDesc, whose `implicit_lod` is set for every
    // pixel. The rest of the descriptor stays the base level's, so an
    // explicit level, a size query or a gather is not affected.
    let mut uni_local: Vec<u8> = Vec::new();
    let mut lod_tex: Option<Box<std::cell::UnsafeCell<TexDesc>>> = None;
    if draw.compute_implicit_lod
        && !draw.uniforms.is_empty()
        && setup.n >= 2
        && draw.uniforms.len() >= UNIFORMS_DESC_BASE + 8
    {
        let desc_off = UNIFORMS_DESC_BASE; // binding 0 tex_desc*
        let tex_ptr = u64::from_le_bytes(
            draw.uniforms[desc_off..desc_off + 8].try_into().unwrap());
        if tex_ptr != 0 {
            // SAFETY: the daemon built this TexDesc + its mip
            // array and keeps them alive for the whole draw
            // (named-bound `tex_descs` / `mip_desc_arrays`).
            let base = unsafe { *(tex_ptr as *const TexDesc) };
            if base.mip_count > 1 && !base.mip_descs.is_null() {
                let own = Box::new(std::cell::UnsafeCell::new(base));
                uni_local = draw.uniforms.to_vec();
                uni_local[desc_off..desc_off + 8]
                    .copy_from_slice(&(own.get() as u64).to_le_bytes());
                lod_tex = Some(own);
            }
        }
    }

    let uni_ptr = if lod_tex.is_some() {
        uni_local.as_ptr()
    } else if draw.uniforms.is_empty() {
        std::ptr::null()
    } else { draw.uniforms.as_ptr() };
    let pc_ptr = if draw.push_constants.is_empty() {
        std::ptr::null()
    } else { draw.push_constants.as_ptr() };

    // Per-stripe scratch for the interpolated varying
    // buffer (mutated per pixel; can't be shared across
    // tasks).
    let mut interp_buf: Vec<u8> = vec![0u8; setup.varying_bytes];
    // Per-stripe scratch for the 2x2-quad probe pass (only
    // touched when `draw.uses_derivatives`).  Holds the
    // interpolated varyings for a single probe lane, kept
    // separate from `interp_buf` so the real pixel's varyings
    // survive the four probe runs.
    let mut probe_buf: Vec<u8> = vec![0u8; setup.varying_bytes];

    let (a, b, c) = (setup.a, setup.b, setup.c);

    // Const-fill fast write: a pixel-invariant FS with no varyings and
    // no depth/stencil/MSAA effect reduces a covered pixel to just a
    // coverage test + colour write — every barycentric divide, varying
    // interpolation, depth interpolation, and the early-Z resolve below
    // are dead work (n=0, depth disabled).  Precompute the constant
    // source (R/B-swapped) once; for the opaque (blend-disabled) case
    // also pre-quantise to u8 so the inner loop is a masked byte copy.
    // The produced bytes are bit-identical to the full path for these
    // pixels (coverage 1.0, final_color == src for opaque / apply_blend
    // for enabled blend, same f32_to_u8).
    let cfast: Option<CFast> =
        if cfast_eligible(setup, draw) && task.extra_color.is_empty() && !scalar_only {
            Some(CFast::new(draw))
        } else { None };

    for tile_x in setup.tile_min_x..=setup.tile_max_x {
        let t_min_x = (tile_x * TILE_SIZE).max(setup.min_x);
        let t_max_x = ((tile_x + 1) * TILE_SIZE - 1).min(setup.max_x);
        let t_min_y = (tile_y * TILE_SIZE).max(setup.min_y);
        let t_max_y = ((tile_y + 1) * TILE_SIZE - 1).min(setup.max_y);
        if t_min_x > t_max_x || t_min_y > t_max_y { continue; }

        // R.6 v2 — per-tile trivial reject.  Each Pineda edge
        // function is linear in (x, y), so its extrema over an
        // axis-aligned rectangle are attained at the corners.
        // If every corner of the tile is on the outside of
        // some single edge, no pixel in the tile can be inside
        // the triangle → skip the entire per-pixel loop.  This
        // is the standard tile-rasterizer trivial reject; it's
        // a pure perf opt (the per-pixel test that follows is
        // the same one).
        let corners: [(f32, f32); 4] = [
            (t_min_x as f32 + 0.5, t_min_y as f32 + 0.5),
            (t_max_x as f32 + 0.5, t_min_y as f32 + 0.5),
            (t_min_x as f32 + 0.5, t_max_y as f32 + 0.5),
            (t_max_x as f32 + 0.5, t_max_y as f32 + 0.5),
        ];
        let e0: [f32; 4] = corners.map(|p| edge_fn(b, c, p));
        let e1: [f32; 4] = corners.map(|p| edge_fn(c, a, p));
        let e2: [f32; 4] = corners.map(|p| edge_fn(a, b, p));
        // For a CCW triangle (total_edge > 0) a pixel is inside
        // when every edge is >= 0; the tile is trivially out
        // when some edge has max < 0 across all 4 corners.  For
        // CW (total_edge < 0) the inside test flips, so the
        // trivial-reject flips too.
        let tile_rejected = if setup.total_edge > 0.0 {
            e0.iter().copied().fold(f32::NEG_INFINITY, f32::max) < 0.0
            || e1.iter().copied().fold(f32::NEG_INFINITY, f32::max) < 0.0
            || e2.iter().copied().fold(f32::NEG_INFINITY, f32::max) < 0.0
        } else if setup.total_edge < 0.0 {
            e0.iter().copied().fold(f32::INFINITY, f32::min) > 0.0
            || e1.iter().copied().fold(f32::INFINITY, f32::min) > 0.0
            || e2.iter().copied().fold(f32::INFINITY, f32::min) > 0.0
        } else {
            // Degenerate (zero-area) triangle: per-pixel loop
            // already early-outs on total_edge == 0.
            true
        };
        if tile_rejected { continue; }

        // Const-fill fast path (see `cfast` above): skip all the dead
        // barycentric / depth-interp / early-Z work.  A convex triangle's
        // covered pixels in a row form a single contiguous span; find it
        // with the same per-pixel edge test (bit-identical coverage) and
        // fill it with `fill_span`.
        if let Some(cf) = cfast {
            for py in t_min_y..=t_max_y {
                cfast_fill_row(&cf, task.pixels, setup,
                               py, t_min_x, t_max_x, stripe_pixel_y);
            }
            continue;
        }

        for py in t_min_y..=t_max_y {
            for px in t_min_x..=t_max_x {
                let cx = px as f32 + 0.5;
                let cy = py as f32 + 0.5;
                let we0 = edge_fn(b, c, (cx, cy));
                let we1 = edge_fn(c, a, (cx, cy));
                let we2 = edge_fn(a, b, (cx, cy));
                let center_inside = edges_inside(we0, we1, we2, setup.total_edge, setup.top_left);
                if setup.total_edge == 0.0 { continue; }

                // MSAA coverage: with sample_count > 1, test N
                // sub-pixel sample points and accept the pixel
                // if ANY is covered; `coverage` is the covered
                // fraction, used to blend the fragment colour
                // with the destination (coverage-resolved
                // MSAA).  Single-sample keeps the exact
                // center-in/out test (coverage 1.0 or skip).
                let coverage: f32 = if draw.sample_count > 1 {
                    // Standard 4x sample offsets within the
                    // pixel (Vulkan-ish rotated grid), capped
                    // at 4 samples.
                    const OFFS: [(f32, f32); 4] = [
                        (0.375, 0.125), (0.875, 0.375),
                        (0.125, 0.625), (0.625, 0.875),
                    ];
                    let nsamp = (draw.sample_count as usize).min(4);
                    let mut covered = 0u32;
                    for &(ox, oy) in &OFFS[..nsamp] {
                        let sx = px as f32 + ox;
                        let sy = py as f32 + oy;
                        let s0 = edge_fn(b, c, (sx, sy));
                        let s1 = edge_fn(c, a, (sx, sy));
                        let s2 = edge_fn(a, b, (sx, sy));
                        let inside = edges_inside(s0, s1, s2, setup.total_edge, setup.top_left);
                        if inside { covered += 1; }
                    }
                    if covered == 0 { continue; }
                    covered as f32 / nsamp as f32
                } else {
                    if !center_inside { continue; }
                    1.0
                };

                let b0 = we0 / setup.total_edge;
                let b1 = we1 / setup.total_edge;
                let b2 = we2 / setup.total_edge;

                let (one_over_interp_inv_w, p1, p2) =
                    setup.perspective(b0, b1, b2);
                for k in 0..setup.n {
                    let v = setup.varying_at(k, p1, p2);
                    interp_buf[k*4 .. k*4 + 4]
                        .copy_from_slice(&v.to_le_bytes());
                }
                write_flat_lanes(&setup.flat, &mut interp_buf);
                let interp_z = b0 * setup.ndc[0][2]
                    + b1 * setup.ndc[1][2]
                    + b2 * setup.ndc[2][2];
                // Apply the viewport depth-range remap.
                // Vulkan windowed depth = min_depth +
                // ndc.z * (max_depth - min_depth).  When the
                // caller didn't supply a viewport, the
                // identity range (0, 1) preserves the
                // pre-Rung-R behaviour.
                let window_z = setup.depth_min
                    + interp_z * (setup.depth_max - setup.depth_min)
                    + setup.depth_bias_offset;

                // Stripe-local indexing.
                let py_local = (py - stripe_pixel_y) as usize;
                let pixel_lin_local =
                    py_local * (setup.width as usize) + (px as usize);

                // ── Stencil + depth gates ────────────────
                // Per Vulkan spec the stencil test runs
                // first, then the depth bounds test, then
                // the depth compare.  The per-fragment
                // outcome is one of three (stencil fail,
                // depth fail, both pass) and selects the
                // matching face op.
                let stencil_old = task.stencil.as_deref()
                    .map(|s| s[pixel_lin_local]);
                let stencil_pass = if let (Some(face), Some(old)) =
                    (setup.stencil_face, stencil_old)
                {
                    let cmask = face.compare_mask;
                    let r = face.reference & cmask;
                    let b = old & cmask;
                    match face.compare_op {
                        CompareOp::Never          => false,
                        CompareOp::Less           => r <  b,
                        CompareOp::Equal          => r == b,
                        CompareOp::LessOrEqual    => r <= b,
                        CompareOp::Greater        => r >  b,
                        CompareOp::NotEqual       => r != b,
                        CompareOp::GreaterOrEqual => r >= b,
                        CompareOp::Always         => true,
                    }
                } else { true };

                // Early-Z: for shaders that DON'T write
                // gl_FragDepth, resolve depth + stencil now (before
                // the FS) against the interpolated window depth, and
                // skip the FS entirely for failing fragments.
                // Shaders that write gl_FragDepth defer this to the
                // late-Z block below (after the FS), where the
                // shader-produced depth is known.
                let late_depth = setup.fs_writes_depth || draw.fs_discards;
                if !late_depth {
                    if !resolve_depth_stencil(
                        task.depth.as_deref_mut(),
                        task.stencil.as_deref_mut(),
                        stencil_old, stencil_pass, pixel_lin_local,
                        window_z, setup.depth_bounds,
                        setup.depth_compare_op, setup.depth_write,
                        setup.stencil_face,
                    ) {
                        continue;
                    }
                }

                // Implicit LOD. Finite-difference the perspective-correct
                // UV varying (lanes 0,1) across the pixel quad to get
                // screen-space derivatives, scale by the texel dims, and
                // take log2 of the larger footprint. The sampling helpers
                // pick the level, after any bias.
                if let Some(own) = &lod_tex {
                    // SAFETY: only this stripe reaches `own`, and no
                    // shader call is running, so nothing else reads it.
                    let (tw, th) = unsafe {
                        ((*own.get()).width as f32, (*own.get()).height as f32)
                    };
                    // Perspective-correct (u, v) at an
                    // arbitrary screen point.
                    let uv_at = |x: f32, y: f32| -> (f32, f32) {
                        let g0 = edge_fn(b, c, (x, y)) / setup.total_edge;
                        let g1 = edge_fn(c, a, (x, y)) / setup.total_edge;
                        let g2 = edge_fn(a, b, (x, y)) / setup.total_edge;
                        let (_, p1, p2) = setup.perspective(g0, g1, g2);
                        let uu = setup.varying_at(0, p1, p2);
                        let vv = setup.varying_at(1, p1, p2);
                        (uu, vv)
                    };
                    let (u0, v0) = uv_at(cx, cy);
                    let (ux, vx) = uv_at(cx + 1.0, cy);
                    let (uy, vy) = uv_at(cx, cy + 1.0);
                    let dudx = (ux - u0) * tw;
                    let dvdx = (vx - v0) * th;
                    let dudy = (uy - u0) * tw;
                    let dvdy = (vy - v0) * th;
                    let rho2 = (dudx * dudx + dvdx * dvdx)
                        .max(dudy * dudy + dvdy * dvdy);
                    // lod = log2(sqrt(rho2)) = 0.5*log2(rho2).
                    let lod = if rho2 > 0.0 { 0.5 * rho2.log2() } else { 0.0 };
                    // SAFETY: as above.
                    unsafe { (*own.get()).implicit_lod = lod; }
                }

                // MRT: out_color holds 4 f32 per colour
                // attachment.  Cap at 8 attachments (Vulkan's
                // common max; spec-min is 4).  The FS writes
                // Location L at out_color[L*4..]; unwritten
                // slots stay 0.
                const MAX_COLOR_ATTACHMENTS: usize = 8;
                let n_color = (1 + task.extra_color.len())
                    .min(MAX_COLOR_ATTACHMENTS);
                let mut out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
                // Seed with the interpolated window depth so the
                // late-Z path has a sensible value even if a
                // FragDepth shader leaves some path unwritten; a
                // DepthReplacing FS overwrites it via out_depth.
                let mut out_depth = window_z;
                let in_varyings_ptr = if setup.n == 0 {
                    std::ptr::null()
                } else { interp_buf.as_ptr() };

                // 2x2-quad lockstep derivatives.  When the FS
                // uses dFdx/dFdy/fwidth, run a *probe* pass over
                // all four pixels of this pixel's quad: each lane
                // re-runs the FS with its own interpolated
                // varyings + frag_coord, and the runtime records
                // every derivative operand into a thread-local
                // QuadState keyed by op-site.  We then switch to
                // *final* mode and re-run for the real pixel
                // below, where `atrium_deriv` returns the
                // finite-difference between the recorded lanes.
                // Helper lanes (outside the triangle) still run
                // with extrapolated attributes, matching GPU quad
                // semantics.  Gated on `uses_derivatives` so the
                // hot path keeps exactly one FS call per pixel.
                if draw.uses_derivatives {
                    atrium_spv_runtime::quad_probe_begin();
                    let qx = px & !1;
                    let qy = py & !1;
                    let my_lane =
                        ((px & 1) + ((py & 1) << 1)) as usize;
                    for lane in 0..4usize {
                        let lx = qx + (lane as i32 & 1);
                        let ly = qy + ((lane as i32 >> 1) & 1);
                        let lcx = lx as f32 + 0.5;
                        let lcy = ly as f32 + 0.5;
                        let le0 = edge_fn(b, c, (lcx, lcy));
                        let le1 = edge_fn(c, a, (lcx, lcy));
                        let le2 = edge_fn(a, b, (lcx, lcy));
                        let lb0 = le0 / setup.total_edge;
                        let lb1 = le1 / setup.total_edge;
                        let lb2 = le2 / setup.total_edge;
                        let (loiw, lp1, lp2) =
                            setup.perspective(lb0, lb1, lb2);
                        for k in 0..setup.n {
                            let v = setup.varying_at(k, lp1, lp2);
                            probe_buf[k*4 .. k*4 + 4]
                                .copy_from_slice(&v.to_le_bytes());
                        }
                        write_flat_lanes(&setup.flat, &mut probe_buf);
                        let lz_ndc = lb0 * setup.ndc[0][2]
                            + lb1 * setup.ndc[1][2]
                            + lb2 * setup.ndc[2][2];
                        let lz = setup.depth_min
                            + lz_ndc
                                * (setup.depth_max - setup.depth_min)
                            + setup.depth_bias_offset;
                        let lane_vptr = if setup.n == 0 {
                            std::ptr::null()
                        } else { probe_buf.as_ptr() };
                        atrium_spv_runtime::quad_set_lane(lane);
                        // SAFETY: same contract as the final
                        // fs_main call below; outputs land in the
                        // scratch out_color / out_depth (discarded
                        // -- only the recorded operands matter).
                        unsafe {
                            fs_main(
                                lane_vptr, uni_ptr, pc_ptr,
                                lcx, lcy, lz, loiw,
                                0,
                                out_color.as_mut_ptr(),
                                &mut out_depth,
                                setup.front_facing as u32,
                                setup.primitive_id,
                            );
                        }
                    }
                    atrium_spv_runtime::quad_final_begin();
                    atrium_spv_runtime::quad_set_lane(my_lane);
                    // The probes wrote their own lanes' outputs here (a
                    // discard among them): the real call starts from the
                    // same seeds as a draw without derivatives.
                    out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
                    out_depth = window_z;
                }
                // SAFETY: fs_main is a dlopened C-ABI
                // function whose signature was checked at
                // open time; all pointers are valid for the
                // lifetime of this call.  Disjoint per-stripe
                // pixel ownership means concurrent calls
                // from different tasks don't race.  out_color
                // is sized for the max attachment count, so
                // the FS's per-Location stores never run past
                // it.
                // Const-FS fast path: a pixel-invariant FS (no
                // varyings / builtins / derivatives) produces the
                // same colour at every pixel, so the daemon evaluated
                // it once at draw-record time.  Broadcast that colour
                // instead of crossing the FFI boundary per pixel.
                // Gated to the simple single-attachment, no-late-depth
                // case so out_depth stays the early-Z `window_z` seed
                // (exactly what a non-depth-writing FS leaves) and the
                // scatter below is byte-for-byte identical.
                let const_ok = draw.fs_const_color.is_some()
                    && !setup.fs_writes_depth
                    && n_color == 1;
                if let (true, Some(cc)) = (const_ok, draw.fs_const_color) {
                    out_color[0] = cc[0];
                    out_color[1] = cc[1];
                    out_color[2] = cc[2];
                    out_color[3] = cc[3];
                } else {
                    // SAFETY: `fs_main` is a dlopened C-ABI function checked at open time;
                    // `in_varyings_ptr`, `uni_ptr`, `pc_ptr`, and `out_color`/`out_depth`
                    // are valid for this call and disjoint per stripe.
                    unsafe {
                        fs_main(
                            in_varyings_ptr, uni_ptr, pc_ptr,
                            cx, cy, window_z, one_over_interp_inv_w,
                            0,
                            out_color.as_mut_ptr(),
                            &mut out_depth,
                            setup.front_facing as u32,
                            setup.primitive_id,
                        );
                    }
                }
                if draw.uses_derivatives {
                    atrium_spv_runtime::quad_end();
                }

                // Late-Z: for shaders that write gl_FragDepth, the
                // depth value is only known now.  Clamp it to the
                // viewport depth range (Vulkan clamps gl_FragDepth
                // to [minDepth, maxDepth]) and resolve depth +
                // stencil + depth-write against it; a failing
                // fragment is discarded before the colour scatter.
                if discarded(out_depth) {
                    continue;
                }
                if late_depth {
                    let eff = if setup.fs_writes_depth {
                        out_depth.clamp(
                            setup.depth_min.min(setup.depth_max),
                            setup.depth_min.max(setup.depth_max),
                        )
                    } else {
                        window_z
                    };
                    if !resolve_depth_stencil(
                        task.depth.as_deref_mut(),
                        task.stencil.as_deref_mut(),
                        stencil_old, stencil_pass, pixel_lin_local,
                        eff, setup.depth_bounds,
                        setup.depth_compare_op, setup.depth_write,
                        setup.stencil_face,
                    ) {
                        continue;
                    }
                }

                let idx = pixel_lin_local * 4;

                // Scatter each colour attachment.  Attachment
                // 0 -> task.pixels; attachment k+1 ->
                // task.extra_color[k].  Each attachment uses
                // its own blend + write-mask: attachment 0 ->
                // `draw.blend_state`, attachment L ->
                // `draw.blend_extra[L-1]` (falling back to
                // attachment 0's state when the app didn't
                // supply a per-attachment entry).
                for slot in 0..n_color {
                    if draw.color_slots & (1 << slot) == 0 { continue; }
                    // Each attachment stores in its own format: the
                    // primary's from the draw, an extra one's from its
                    // kind.
                    let kind = task.kinds[slot];
                    let (slot_bgra, slot_srgb) = if slot == 0 {
                        (draw.swap_rb, draw.srgb_target)
                    } else {
                        (kind.bgra(), kind.srgb())
                    };
                    let src = if slot_bgra {
                        [out_color[slot * 4 + 2], out_color[slot * 4 + 1],
                         out_color[slot * 4], out_color[slot * 4 + 3]]
                    } else {
                        [
                            out_color[slot * 4],
                            out_color[slot * 4 + 1],
                            out_color[slot * 4 + 2],
                            out_color[slot * 4 + 3],
                        ]
                    };
                    let target: &mut [u8] = if slot == 0 {
                        &mut task.pixels[..]
                    } else {
                        &mut task.extra_color[slot - 1][..]
                    };
                    let abs: &BlendState = if slot == 0 {
                        &draw.blend_state
                    } else {
                        draw.blend_extra.get(slot - 1).unwrap_or(&draw.blend_state)
                    };
                    if kind.is_wide() {
                        store_wide(target, pixel_lin_local, kind, abs, src, coverage);
                        continue;
                    }
                    if idx + 4 > target.len() { continue; }
                    let am = abs.write_mask;
                    let dst = [
                        decode_dst_channel(target[idx],     0, slot_srgb),
                        decode_dst_channel(target[idx + 1], 1, slot_srgb),
                        decode_dst_channel(target[idx + 2], 2, slot_srgb),
                        target[idx + 3] as f32 / 255.0,
                    ];
                    let mut final_color = if abs.enable {
                        apply_blend(abs, src, dst)
                    } else { src };
                    // MSAA coverage resolve: lerp toward the
                    // destination by (1 - coverage).  Interior
                    // pixels (coverage 1.0) are unchanged;
                    // edge pixels blend with what's already
                    // there (the clear / prior geometry).
                    if coverage < 1.0 {
                        for ch in 0..4 {
                            final_color[ch] = dst[ch] * (1.0 - coverage)
                                + final_color[ch] * coverage;
                        }
                    }
                    if am.r { target[idx]     = encode_dst_channel(final_color[0], 0, slot_srgb); }
                    if am.g { target[idx + 1] = encode_dst_channel(final_color[1], 1, slot_srgb); }
                    if am.b { target[idx + 2] = encode_dst_channel(final_color[2], 2, slot_srgb); }
                    if am.a { target[idx + 3] = f32_to_u8(final_color[3]); }
                }
            }
        }
    }
}

/// Store one fragment into a 32-bit colour attachment at texel `texel`
/// of the stripe.  Floats keep the shader's value (blended and
/// coverage-resolved in f32 like the 8-bit path, minus quantisation);
/// integers keep the output's bits, unblended, as Vulkan requires.
/// The write mask applies per channel.
fn store_wide(
    target: &mut [u8],
    texel: usize,
    kind: TargetKind,
    blend: &BlendState,
    src: [f32; 4],
    coverage: f32,
) {
    let channels = kind.bytes() / 4;
    if channels == 0 {
        return;
    }
    let at = texel * kind.bytes();
    let Some(dst) = target.get_mut(at..at + kind.bytes()) else { return };
    let word = |dst: &[u8], c: usize| {
        u32::from_le_bytes([dst[c * 4], dst[c * 4 + 1], dst[c * 4 + 2], dst[c * 4 + 3]])
    };
    let mask = blend.write_mask;
    let mask = [mask.r, mask.g, mask.b, mask.a];
    let out: [u32; 4] = match kind {
        TargetKind::U32x1 | TargetKind::U32x2 => src.map(f32::to_bits),
        _ => {
            let old: [f32; 4] = std::array::from_fn(|c| {
                if c < channels { f32::from_bits(word(dst, c)) } else { 0.0 }
            });
            let mut v = if blend.enable { apply_blend(blend, src, old) } else { src };
            if coverage < 1.0 {
                for c in 0..4 {
                    v[c] = old[c] * (1.0 - coverage) + v[c] * coverage;
                }
            }
            v.map(f32::to_bits)
        }
    };
    for c in 0..channels {
        if mask[c] {
            dst[c * 4..c * 4 + 4].copy_from_slice(&out[c].to_le_bytes());
        }
    }
}

/// P2.3 — span fast path: shade each tile-row's covered pixels in a
/// single `fs_span` call.  Only reached from `rasterize_stripe`'s
/// `span_ok` gate (simple opaque draw: single-sample, no stencil /
/// late-depth / implicit-LOD / derivatives / MRT, source-replace
/// blend, no depth-buffer effect).  Coverage, perspective-correct
/// varying interpolation, `gl_FragCoord` and the colour
/// quantisation match `rasterize_stripe` exactly, so output is
/// byte-identical; only the per-pixel `fs_main` call is replaced by
/// one batched `fs_span` per tile-row run (≤ TILE_SIZE lanes).
fn rasterize_stripe_span(
    task: &mut StripeWork<'_, '_>,
    setup: &TriangleSetup,
    draw: &DrawTriangle<'_>,
    fs_span: atrium_spv_loader::FsSpanMain,
) {
    const MAXL: usize = TILE_SIZE as usize;
    let tile_y = task.stripe_y;
    let stripe_pixel_y = tile_y * TILE_SIZE;
    let uni_ptr = if draw.uniforms.is_empty() {
        std::ptr::null()
    } else { draw.uniforms.as_ptr() };
    let pc_ptr = if draw.push_constants.is_empty() {
        std::ptr::null()
    } else { draw.push_constants.as_ptr() };
    let (a, b, c) = (setup.a, setup.b, setup.c);
    let vb = setup.varying_bytes;
    let wm = draw.blend_state.write_mask;

    let mut fx = [0f32; MAXL];
    let mut fy = [0f32; MAXL];
    let mut fz = [0f32; MAXL];
    let mut fw = [0f32; MAXL];
    let mut out_color = [0f32; MAXL * 4];
    let mut out_depth = [0f32; MAXL];
    let mut varyings_soa = vec![0u8; MAXL * vb.max(1)];

    for tile_x in setup.tile_min_x..=setup.tile_max_x {
        let t_min_x = (tile_x * TILE_SIZE).max(setup.min_x);
        let t_max_x = ((tile_x + 1) * TILE_SIZE - 1).min(setup.max_x);
        let t_min_y = (tile_y * TILE_SIZE).max(setup.min_y);
        let t_max_y = ((tile_y + 1) * TILE_SIZE - 1).min(setup.max_y);
        if t_min_x > t_max_x || t_min_y > t_max_y { continue; }
        let lanes = (t_max_x - t_min_x + 1) as usize;

        for py in t_min_y..=t_max_y {
            let cy = py as f32 + 0.5;
            let mut mask: u64 = 0;
            for lane in 0..lanes {
                let px = t_min_x + lane as i32;
                let cx = px as f32 + 0.5;
                let we0 = edge_fn(b, c, (cx, cy));
                let we1 = edge_fn(c, a, (cx, cy));
                let we2 = edge_fn(a, b, (cx, cy));
                let inside = edges_inside(we0, we1, we2, setup.total_edge, setup.top_left);
                if !inside { continue; }
                let b0 = we0 / setup.total_edge;
                let b1 = we1 / setup.total_edge;
                let b2 = we2 / setup.total_edge;
                let (oiw, p1, p2) = setup.perspective(b0, b1, b2);
                for k in 0..setup.n {
                    let v = setup.varying_at(k, p1, p2);
                    let off = lane * vb + k * 4;
                    varyings_soa[off..off + 4].copy_from_slice(&v.to_le_bytes());
                }
                write_flat_lanes(&setup.flat, &mut varyings_soa[lane * vb..(lane + 1) * vb]);
                let interp_z = b0 * setup.ndc[0][2]
                    + b1 * setup.ndc[1][2] + b2 * setup.ndc[2][2];
                let window_z = setup.depth_min
                    + interp_z * (setup.depth_max - setup.depth_min)
                    + setup.depth_bias_offset;
                fx[lane] = cx; fy[lane] = cy; fz[lane] = window_z; fw[lane] = oiw;
                mask |= 1u64 << lane;
            }
            if mask == 0 { continue; }
            let varyings_ptr = if setup.n == 0 {
                std::ptr::null()
            } else { varyings_soa.as_ptr() };
            // SAFETY: fs_span is the dlopened span entry whose
            // signature matches FsSpanMain; the SoA buffers are
            // sized for `lanes` (≤ TILE_SIZE); each lane writes a
            // disjoint out_color slot.
            unsafe {
                fs_span(
                    varyings_ptr, vb as u32, uni_ptr, pc_ptr,
                    fx.as_ptr(), fy.as_ptr(), fz.as_ptr(), fw.as_ptr(),
                    mask, 0,
                    out_color.as_mut_ptr(), out_depth.as_mut_ptr(),
                    setup.front_facing as u32, setup.primitive_id,
                    lanes as u32,
                );
            }
            let py_local = (py - stripe_pixel_y) as usize;
            for lane in 0..lanes {
                if (mask >> lane) & 1 == 0 { continue; }
                let px = (t_min_x + lane as i32) as usize;
                let idx = (py_local * (setup.width as usize) + px) * 4;
                if idx + 4 > task.pixels.len() { continue; }
                // R/B channel indices for a BGRA attachment.
                let (ci0, ci2) = if draw.swap_rb { (2, 0) } else { (0, 2) };
                if wm.r { task.pixels[idx]     = encode_dst_channel(out_color[lane * 4 + ci0], 0, draw.srgb_target); }
                if wm.g { task.pixels[idx + 1] = encode_dst_channel(out_color[lane * 4 + 1],   1, draw.srgb_target); }
                if wm.b { task.pixels[idx + 2] = encode_dst_channel(out_color[lane * 4 + ci2], 2, draw.srgb_target); }
                if wm.a { task.pixels[idx + 3] = f32_to_u8(out_color[lane * 4 + 3]); }
            }
        }
    }
}

/// P3a — SIMD fast path for the simple opaque case.  Vectorizes the
/// per-pixel coverage (3 edge functions + inside test) and
/// perspective-correct varying interpolation across a tile-row's 8
/// lanes with `std::simd::f32x8` (NEON/SSE); the `fs_main` call +
/// colour write stay per covered lane.  All SIMD ops are per-lane
/// IEEE (no FMA contraction) and mirror `rasterize_stripe`'s scalar
/// math op-for-op, so output is bit-identical.  Reached only from
/// `rasterize_stripe`'s `simd_ok` gate (single-sample, no stencil /
/// late-depth / implicit-LOD / derivatives / MRT, source-replace
/// blend, no depth-buffer effect).
fn rasterize_stripe_simd(
    task: &mut StripeWork<'_, '_>,
    setup: &TriangleSetup,
    draw: &DrawTriangle<'_>,
    fs_main: atrium_spv_loader::FsMain,
) {
    use std::simd::f32x8;

    let tile_y = task.stripe_y;
    let stripe_pixel_y = tile_y * TILE_SIZE;
    let uni_ptr = if draw.uniforms.is_empty() {
        std::ptr::null()
    } else { draw.uniforms.as_ptr() };
    let pc_ptr = if draw.push_constants.is_empty() {
        std::ptr::null()
    } else { draw.push_constants.as_ptr() };
    let (a, b, c) = (setup.a, setup.b, setup.c);
    let wm = draw.blend_state.write_mask;
    let n = setup.n;

    // Const-fill fast write (mirror of rasterize_stripe's `cfast`): a
    // pixel-invariant FS with no varyings and no depth effect makes the
    // whole per-tile-row barycentric / oiw / depth-interp block dead
    // work.  When eligible, write the precomputed constant colour for
    // covered lanes straight after the coverage test.  simd_ok already
    // excludes stencil / late-depth / MRT / MSAA; we add the depth-
    // disabled + n==0 conditions here.  Bit-identical to the full path.
    let cfast: Option<CFast> =
        if cfast_eligible(setup, draw) { Some(CFast::new(draw)) } else { None };

    let te = f32x8::splat(setup.total_edge);
    let lane_idx = f32x8::from_array([0., 1., 2., 3., 4., 5., 6., 7.]);

    // Edge-function constant coefficients (computed once in f32 to
    // match the scalar `edge_fn`'s subtractions bit-for-bit).
    let (e0x, e0y) = (c.0 - b.0, c.1 - b.1); // edge_fn(b,c,·)
    let (e1x, e1y) = (a.0 - c.0, a.1 - c.1); // edge_fn(c,a,·)
    let (e2x, e2y) = (b.0 - a.0, b.1 - a.1); // edge_fn(a,b,·)

    // Per-lane interp output (lane-major: [lane*n + k]) + scratch.
    let mut soa = vec![0f32; (TILE_SIZE as usize) * n.max(1)];
    let mut interp_buf = vec![0u8; setup.varying_bytes.max(1)];
    let mut out_color = [0.0f32; atrium_spv_ir::FS_OUT_COLOR_FLOATS];
    let mut out_depth = 0.0f32;

    for tile_x in setup.tile_min_x..=setup.tile_max_x {
        let t_min_x = (tile_x * TILE_SIZE).max(setup.min_x);
        let t_max_x = ((tile_x + 1) * TILE_SIZE - 1).min(setup.max_x);
        let t_min_y = (tile_y * TILE_SIZE).max(setup.min_y);
        let t_max_y = ((tile_y + 1) * TILE_SIZE - 1).min(setup.max_y);
        if t_min_x > t_max_x || t_min_y > t_max_y { continue; }
        let lanes = (t_max_x - t_min_x + 1) as usize; // ≤ 8
        let cx = f32x8::splat(t_min_x as f32 + 0.5) + lane_idx;

        for py in t_min_y..=t_max_y {
            let cy = py as f32 + 0.5;
            let cy_v = f32x8::splat(cy);
            let we0 = f32x8::splat(e0x) * (cy_v - f32x8::splat(b.1))
                - f32x8::splat(e0y) * (cx - f32x8::splat(b.0));
            let we1 = f32x8::splat(e1x) * (cy_v - f32x8::splat(c.1))
                - f32x8::splat(e1y) * (cx - f32x8::splat(c.0));
            let we2 = f32x8::splat(e2x) * (cy_v - f32x8::splat(a.1))
                - f32x8::splat(e2y) * (cx - f32x8::splat(a.0));
            let inside = edges_inside(we0, we1, we2, setup.total_edge, setup.top_left).to_array();

            // Const-fill fast write: skip the barycentric / oiw / depth
            // block entirely for the covered lanes.
            if let Some(cf) = cfast {
                let py_local = (py - stripe_pixel_y) as usize;
                let row_base = py_local * (setup.width as usize);
                for lane in 0..lanes {
                    if !inside[lane] { continue; }
                    let px = (t_min_x + lane as i32) as usize;
                    cf.write(task.pixels, (row_base + px) * 4);
                }
                continue;
            }

            let b0 = we0 / te;
            let b1 = we1 / te;
            let b2 = we2 / te;
            let iiw = b0 * f32x8::splat(setup.inv_w[0])
                + b1 * f32x8::splat(setup.inv_w[1])
                + b2 * f32x8::splat(setup.inv_w[2]);
            // Match scalar: oiw = if iiw==0 {0} else {1/iiw}.
            // (f32x8 div == scalar div per lane; zero-case fixed up.)
            let mut oiw_a = (f32x8::splat(1.0) / iiw).to_array();
            let iiw_a = iiw.to_array();
            for l in 0..8 { if iiw_a[l] == 0.0 { oiw_a[l] = 0.0; } }
            let oiw = f32x8::from_array(oiw_a);

            // Perspective-correct varyings: per k, SIMD across lanes,
            // scatter into the lane-major SoA.
            // The same rule as `TriangleSetup::varying_at`, eight lanes
            // at a time: weights of vertices 1 and 2, then
            // v0 + p1 (v1 - v0) + p2 (v2 - v0).
            let p1 = b1 * f32x8::splat(setup.inv_w[1]) * oiw;
            let p2 = b2 * f32x8::splat(setup.inv_w[2]) * oiw;
            for k in 0..n {
                let v = f32x8::splat(setup.varying_plane[0][k])
                    + p1 * f32x8::splat(setup.varying_plane[1][k])
                    + p2 * f32x8::splat(setup.varying_plane[2][k]);
                let arr = v.to_array();
                for lane in 0..lanes { soa[lane * n + k] = arr[lane]; }
            }
            for &(k, bits) in &setup.flat {
                for lane in 0..lanes { soa[lane * n + k] = f32::from_bits(bits); }
            }
            let interp_z = b0 * f32x8::splat(setup.ndc[0][2])
                + b1 * f32x8::splat(setup.ndc[1][2])
                + b2 * f32x8::splat(setup.ndc[2][2]);
            let window_z = f32x8::splat(setup.depth_min)
                + interp_z * f32x8::splat(setup.depth_max - setup.depth_min)
                + f32x8::splat(setup.depth_bias_offset);
            let cx_arr = cx.to_array();
            let oiw_arr = oiw.to_array();
            let wz_arr = window_z.to_array();
            let py_local = (py - stripe_pixel_y) as usize;

            for lane in 0..lanes {
                if !inside[lane] { continue; }
                let px = (t_min_x + lane as i32) as usize;
                let pixel_lin = py_local * (setup.width as usize) + px;
                // Early-Z (stencil excluded by the gate -> None / true),
                // identical to rasterize_stripe's pre-FS depth resolve.
                if !resolve_depth_stencil(
                    task.depth.as_deref_mut(), None, None, true,
                    pixel_lin, wz_arr[lane], setup.depth_bounds,
                    setup.depth_compare_op, setup.depth_write, None,
                ) {
                    continue;
                }
                let vptr = if n == 0 {
                    std::ptr::null()
                } else {
                    for k in 0..n {
                        interp_buf[k * 4..k * 4 + 4]
                            .copy_from_slice(&soa[lane * n + k].to_le_bytes());
                    }
                    interp_buf.as_ptr()
                };
                // Const-FS fast path (see rasterize_stripe): a
                // pixel-invariant FS was evaluated once at record
                // time.  The SIMD gate already excludes late-depth and
                // MRT, so broadcasting the precomputed colour here is
                // byte-for-byte identical to the per-lane FS call.
                if let Some(cc) = draw.fs_const_color {
                    out_color[0] = cc[0];
                    out_color[1] = cc[1];
                    out_color[2] = cc[2];
                    out_color[3] = cc[3];
                } else {
                    // SAFETY: same contract as rasterize_stripe's fs_main
                    // call; out_color sized for one attachment's 4 f32.
                    unsafe {
                        fs_main(
                            vptr, uni_ptr, pc_ptr,
                            cx_arr[lane], cy, wz_arr[lane], oiw_arr[lane],
                            0,
                            out_color.as_mut_ptr(), &mut out_depth,
                            setup.front_facing as u32, setup.primitive_id,
                        );
                    }
                }
                let idx = pixel_lin * 4;
                if idx + 4 > task.pixels.len() { continue; }
                // Blend + write-mask, identical to rasterize_stripe's
                // attachment-0 scatter.  R/B-swap the FS output for a
                // BGRA attachment so blend reads native-order dst and
                // the store writes native order.
                let src = if draw.swap_rb {
                    [out_color[2], out_color[1], out_color[0], out_color[3]]
                } else {
                    [out_color[0], out_color[1], out_color[2], out_color[3]]
                };
                let bs = &draw.blend_state;
                let fin = if bs.enable {
                    let dst = [
                        decode_dst_channel(task.pixels[idx],     0, draw.srgb_target),
                        decode_dst_channel(task.pixels[idx + 1], 1, draw.srgb_target),
                        decode_dst_channel(task.pixels[idx + 2], 2, draw.srgb_target),
                        task.pixels[idx + 3] as f32 / 255.0,
                    ];
                    apply_blend(bs, src, dst)
                } else { src };
                if wm.r { task.pixels[idx]     = encode_dst_channel(fin[0], 0, draw.srgb_target); }
                if wm.g { task.pixels[idx + 1] = encode_dst_channel(fin[1], 1, draw.srgb_target); }
                if wm.b { task.pixels[idx + 2] = encode_dst_channel(fin[2], 2, draw.srgb_target); }
                if wm.a { task.pixels[idx + 3] = f32_to_u8(fin[3]); }
            }
        }
    }
}

/// A clip-space vertex carried through Sutherland-Hodgman:
/// 4D homogeneous position + the same `varying_f32_count`
/// varying lanes that ride alongside through the clipper.
#[derive(Debug, Clone)]
struct ClipVertex {
    pos: [f32; 4],
    varyings: Vec<f32>,
}

/// Clip a convex polygon against a half-space defined by
/// `signed_distance >= 0`.  Sutherland-Hodgman: walks the
/// polygon edges; emits each inside vertex; at every
/// inside→outside or outside→inside transition emits an
/// interpolated vertex exactly on the plane.
///
/// `dist(v)` returns the signed perpendicular distance from
/// `v` to the plane (positive ⇒ inside half-space).  For
/// clip-space plane equations:
///   near plane (Vulkan):  dist = v.z
///   far  plane:           dist = v.w - v.z
///   left:                 dist = v.w + v.x
///   right:                dist = v.w - v.x
///   bottom:               dist = v.w + v.y
///   top:                  dist = v.w - v.y
///
/// The output polygon has 0..=2*input vertices.  Varyings
/// (and the position itself) interpolate linearly along the
/// cut edge — this is correct for clip-space coordinates
/// (the perspective divide happens AFTER clipping).
fn clip_polygon_plane<F>(
    poly: &[ClipVertex],
    dist: F,
) -> Vec<ClipVertex>
where F: Fn(&ClipVertex) -> f32 {
    if poly.is_empty() { return Vec::new(); }
    let mut out = Vec::with_capacity(poly.len() * 2);
    for i in 0..poly.len() {
        let curr = &poly[i];
        let next = &poly[(i + 1) % poly.len()];
        let d_curr = dist(curr);
        let d_next = dist(next);
        let curr_in = d_curr >= 0.0;
        let next_in = d_next >= 0.0;
        if curr_in {
            out.push(curr.clone());
        }
        if curr_in != next_in {
            // Edge crosses the plane.  Parameter t at which
            // the cut happens: 0 at curr, 1 at next.
            //   t = d_curr / (d_curr - d_next)
            // Division by (d_curr - d_next) is safe: one of
            // d_curr / d_next is strictly positive and the
            // other is strictly negative (otherwise the
            // curr_in != next_in test would have held false),
            // so the denominator is non-zero.
            let denom = d_curr - d_next;
            let t = if denom == 0.0 { 0.0 } else { d_curr / denom };
            let mut interp_pos = [0.0f32; 4];
            for k in 0..4 {
                interp_pos[k] = curr.pos[k] + t * (next.pos[k] - curr.pos[k]);
            }
            let interp_vary: Vec<f32> = (0..curr.varyings.len()).map(|k|
                curr.varyings[k] + t * (next.varyings[k] - curr.varyings[k])
            ).collect();
            out.push(ClipVertex { pos: interp_pos, varyings: interp_vary });
        }
    }
    out
}

/// Draw-call parameters for [`Tier2Registry::fill_image_triangle`].
///
/// Bundling these into a struct so future rasterizer phases
/// (R.3 depth, R.4 clipping, R.5 blending, ...) can grow
/// fields without breaking every caller's argument order.
#[derive(Debug, Clone, Copy)]
pub struct DrawTriangle<'a> {
    /// Per-vertex attribute buffers fed to the vertex shader.
    /// Layout is dictated by the VS's SPIR-V `Input`
    /// variables (typically a 12-byte `vec3` position at
    /// `Location=0`, contiguous f32 lanes for later
    /// locations).  Empty slices map to a null
    /// `in_attributes` parameter into `atrium_vs_main`.
    pub vertex_attrs: [&'a [u8]; 3],

    /// Per-vertex varying buffers consumed by the
    /// rasterizer's interpolator and fed to the FS as
    /// `in_varyings`.  See `fill_image_triangle`'s docstring
    /// for the temporary-scaffolding rationale (the
    /// backends' VS Output dispatch needs to learn the
    /// BuiltIn-vs-Location split before these can be
    /// captured from `out_varyings` directly).  Each slice
    /// must be exactly `varying_f32_count * 4` bytes long.
    pub varyings_per_vertex: [&'a [u8]; 3],

    /// Number of `f32` lanes in each per-vertex varying
    /// buffer.  The interpolator treats the buffer as that
    /// many contiguous little-endian `f32`s; the FS reads
    /// them via its `Input` `Location=N` decorations.
    pub varying_f32_count: usize,

    /// Uniform buffer shared across VS + FS invocations.
    /// Layout per the shaders' `Uniform`-storage
    /// declarations.  Empty → null.
    pub uniforms: &'a [u8],

    /// Push-constant buffer shared across VS + FS
    /// invocations.  Layout per the shaders' `PushConstant`
    /// declarations.  Empty → null.
    pub push_constants: &'a [u8],

    /// Per-attachment blend + colour-write state for colour
    /// attachment 0.  R.5.  Default is `enable: false`
    /// (source replace) + all-channels write mask.
    pub blend_state: BlendState,

    /// Blend state for MRT colour attachments 1..N
    /// (attachment 0 uses `blend_state`).  Empty ⇒ every
    /// extra attachment falls back to `blend_state` (the
    /// shared-state behaviour MRT v1 shipped with).
    pub blend_extra: &'a [BlendState],

    /// Viewport (`vkCmdSetViewport`) to apply during the
    /// NDC -> framebuffer-pixel mapping.  `None` falls back
    /// to a fullscreen viewport spanning the framebuffer
    /// (legacy R.1-R.7 behaviour).  When set, NDC.x in
    /// [-1, 1] maps to pixel range [vp.x, vp.x + vp.width)
    /// and NDC.y similarly to [vp.y, vp.y + vp.height).
    /// `min_depth` / `max_depth` are accepted for wire
    /// completeness but the depth-range remap is deferred
    /// (rasterizer writes raw NDC.z to the depth buffer for
    /// now).
    pub viewport: Option<Viewport>,

    /// Scissor (`vkCmdSetScissor`) to clip rasterised pixels
    /// against, in framebuffer pixel coordinates.  `None`
    /// falls back to a fullscreen scissor spanning the
    /// framebuffer.  Applied alongside the usual triangle-
    /// bbox clamp before the per-pixel walk.
    pub scissor: Option<Scissor>,

    /// Triangle cull mode (`VkCullModeFlags`).  Default
    /// `None` keeps every triangle (the pre-cull behaviour);
    /// `Back` / `Front` skip triangles whose screen-space
    /// winding identifies them as that face.
    pub cull_mode: CullMode,

    /// Winding considered front-facing (`VkFrontFace`).
    /// Defaults to `CounterClockwise` -- Vulkan's spec
    /// default and the convention the rasterizer's
    /// `edge_fn` uses (CCW screen winding ⇒ `total_edge > 0`).
    pub front_face: FrontFace,

    /// When `true`, fragments that pass the depth test
    /// overwrite the depth buffer (the usual default).
    /// When `false`, the depth test still gates colour
    /// output but the depth buffer is left untouched --
    /// matches Vulkan's `VkPipelineDepthStencilStateCreate
    /// Info::depthWriteEnable` when the test is on.  Has
    /// no effect when no depth buffer is bound (`depth ==
    /// None` on `fill_image_triangle`).
    pub depth_write: bool,

    /// Depth compare op (`VkCompareOp` / `Tier2CompareOp`).
    /// Defaults to `Less` for backward compatibility with
    /// the legacy hardcoded rasterizer behaviour.
    pub depth_compare_op: CompareOp,

    /// When `Some((min, max))`, the rasterizer additionally
    /// discards fragments whose destination depth-attachment
    /// value falls outside the inclusive range.  Mirrors
    /// Vulkan's depth bounds test
    /// (`depthBoundsTestEnable=true` + `minDepthBounds` /
    /// `maxDepthBounds`).  `None` means the test is off and
    /// no extra gate is applied.  Has no effect when no
    /// depth attachment is bound (the bounds test reads the
    /// existing buffer value).
    pub depth_bounds: Option<(f32, f32)>,

    /// When `Some(state)`, the rasterizer runs the stencil
    /// test before the depth test using the supplied
    /// per-face ops + compare rule.  `None` skips stencil
    /// entirely (legacy behaviour for rungs that pre-date
    /// stencil support).
    pub stencil: Option<StencilState>,

    /// MSAA rasterization sample count (1 = no MSAA).  When
    /// > 1, the rasterizer tests N sub-pixel sample points
    /// per pixel for coverage and blends the fragment colour
    /// with the destination by the covered fraction
    /// (coverage-resolved MSAA -- the correct resolved
    /// output for opaque single-triangle edges).
    pub sample_count: u32,

    /// When true, the rasterizer computes a per-pixel mip
    /// LOD from the screen-space gradient of the UV varying
    /// (lanes 0,1) and puts it in the binding-0 texture
    /// descriptor's `implicit_lod` for that pixel
    /// (implicit-LOD sampling).  Only takes effect when a
    /// texture with `mip_count > 1` is bound; single-mip
    /// textures are untouched.  Set by the dispatcher when
    /// textures are bound and the VS emits >= 2 varying
    /// lanes (the UV).
    pub compute_implicit_lod: bool,

    /// When `Some((constant, clamp, slope))`, the rasterizer
    /// applies a polygon-offset to the interpolated depth
    /// before the depth test + write + FS frag_coord.z hand-
    /// off.  Mirror of Vulkan's
    /// `depthBiasConstantFactor` / `depthBiasClamp` /
    /// `depthBiasSlopeFactor` triple.  Has no effect when no
    /// depth attachment is bound or the bias triple
    /// evaluates to zero.
    pub depth_bias: Option<(f32, f32, f32)>,

    /// When true, the FS uses screen-space derivatives
    /// (`dFdx`/`dFdy`/`fwidth`).  The rasterizer shades each
    /// covered pixel in 2x2-quad lockstep: a probe pass runs
    /// the FS at all four quad-lane centres (recording each
    /// derivative operand into a thread-local `QuadState`), then
    /// a final pass runs the FS for the real pixel so the
    /// `atrium_deriv` helper returns finite-difference values.
    /// Requires a uniforms buffer carrying the helper table
    /// (the dispatcher guarantees one even with no textures).
    pub uses_derivatives: bool,

    /// Value handed to the vertex shader as `gl_InstanceIndex`
    /// (params[5]).  The dispatcher loops the draw once per
    /// instance (`firstInstance .. firstInstance +
    /// instanceCount`) and stamps this field so the VS can
    /// place each instance independently.  All instances read
    /// the same per-vertex attribute bytes (per-instance vertex
    /// input rate is a separate feature); per-instance variation
    /// comes entirely from the shader reading this index.
    pub instance_index: u32,

    /// Per-vertex value handed to the vertex shader as
    /// `gl_VertexIndex` (VS param 5), in the polygon's `[v0, v1,
    /// v2]` order. For a non-indexed draw this is `firstVertex +
    /// vertexOffset`; for an indexed draw it is the index-buffer
    /// value (`+ vertexOffset`). `None` falls back to the local
    /// `[0, 1, 2]` — correct for a lone `vkCmdDraw(3, 1, 0, 0)`
    /// full-screen triangle and the back-compat default for direct
    /// callers, but wrong for strips / fans / multi-triangle /
    /// non-zero base, which is why the draw paths set it
    /// explicitly. Matters most for vertex-less draws, whose
    /// geometry is derived *entirely* from this built-in.
    pub vertex_index: Option<[u32; 3]>,

    /// Value handed to the fragment shader as `gl_PrimitiveID`
    /// (the trailing FS parameter): the 0-based index of this
    /// triangle within the draw.
    pub primitive_id: u32,

    /// When true the fragment shader writes `gl_FragDepth`, so
    /// the rasterizer takes the late-depth path: it runs the FS
    /// first and tests / writes the depth buffer against the
    /// shader-produced depth (clamped to the viewport range)
    /// instead of the interpolated `gl_FragCoord.z`.  False keeps
    /// the early-Z path (depth test + write before the FS).
    pub fs_writes_depth: bool,
    /// The fragment shader can `discard` ([`Tier2Registry::fs_discards`]):
    /// depth and stencil are resolved after it runs, on the per-pixel
    /// path, and a discarded fragment changes nothing.
    pub fs_discards: bool,

    /// When true, the primary colour attachment is a BGRA-order
    /// format (`VK_FORMAT_B8G8R8A8_*`), so the FS's RGBA output
    /// is stored with R/B swapped — matching the daemon's
    /// "storage = native attachment format" convention (the clear
    /// path already stores BGRA, and the texture sampler reads
    /// BGRA storage with an R/B swap).  False for RGBA attachments
    /// (the common case) leaves the fast path byte-identical.
    pub swap_rb: bool,

    /// Colour attachments the fragment shader writes, bit L for slot
    /// L: the others keep what they hold.
    pub color_slots: u8,

    /// Which of the three vertices is the primitive's provoking vertex,
    /// whose values `Flat` inputs take: 0 for a list, the strip's or
    /// fan's first vertex of the triangle when assembly reordered them.
    pub provoking_vertex: u8,

    /// StorageBuffer descriptor table handed to the vertex
    /// shader as its trailing `storage_table` parameter: an
    /// ABI v5 [`atrium_spv_runtime::SsboTable`] pointer
    /// (`{ base, size }` per binding, sink before entry 0), or
    /// 0 (VS declares no StorageBuffer).  Lets an instanced
    /// VS read `instances[gl_InstanceIndex]` from the SSBO the
    /// compute stage populated.  The pointed-at buffers must
    /// outlive the `build_triangle_setups` call (the VS runs
    /// serially there, before tile rasterization).
    /// (An address, not a pointer, so the draw stays `Sync`.)
    pub vs_storage_table: usize,

    /// Const-fill fast path: when `Some`, the FS is pixel-invariant (output
    /// identical for every pixel of the draw — no varyings / FragCoord /
    /// derivatives), and this is its single pre-computed RGBA output. The
    /// rasterizer uses it directly instead of calling `fs_main` per pixel,
    /// eliminating the per-pixel call the energy metric showed dominates.
    /// `None` keeps the per-pixel `fs_main` path. Bit-identical either way —
    /// only the FS *value* is hoisted; coverage / blend / write are unchanged.
    pub fs_const_color: Option<[f32; 4]>,

    /// Const-fill blend LUT: when the FS is pixel-invariant (`fs_const_color`
    /// is `Some`) AND the blend equation is affine in the destination (every
    /// factor dst-independent — opaque, SrcOver, … see `build_blend_lut`),
    /// the post-blend byte is a pure function of the destination byte, so it
    /// is memoized as a per-channel 256-entry table built ONCE per draw.
    /// The rasterizer's const-fill path then blends with a single table
    /// lookup per channel (no per-pixel division / float multiply / quantise)
    /// — bit-identical to the float blend, since the table IS that formula
    /// evaluated over the 256 possible dst byte values.  Borrowed from the
    /// owning `OwnedDraw` (built there so it's amortized across all the
    /// draw's triangles + stripes, not rebuilt per `rasterize_stripe`).
    pub fs_blend_lut: Option<&'a [[u8; 256]; 4]>,

    /// Textured rect fast path: `Some(binding)` when the FS is a pure
    /// texture blit (`Tier2Registry::fs_texblit`) and a single texture is
    /// bound at `binding`.  Paired with `TriangleSetup::rect_uv`, the
    /// rasterizer inlines the sample (`atrium_tex_sample_2d`) per pixel —
    /// no per-pixel `fs_main` FFI, no perspective UV — reading the
    /// TexDesc*/SamplerDesc* from `uniforms` at `UNIFORMS_DESC_BASE +
    /// binding*16`.
    pub fs_texblit: Option<u32>,

    /// Separate UBO bytes for the vertex stage when both UBO and combined
    /// image sampler descriptors are bound simultaneously.  Empty falls back
    /// to `uniforms` for backwards compatibility with UBO-only draws.
    pub vs_uniforms: &'a [u8],

    /// When `true`, attachment 0 uses an sRGB colour format: decode dst RGB
    /// to linear before blending and encode final RGB back to sRGB on store.
    pub srgb_target: bool,
}

/// Per-face stencil state passed to `fill_image_triangle`.
/// Mirrors `aqueduct_gpu::Tier2StencilOpState` but uses
/// `CompareOp` and the daemon-local `StencilOp` to keep
/// the registry decoupled from the wire types.
#[derive(Debug, Clone, Copy)]
pub struct StencilFaceState {
    /// Op when the stencil test fails.
    pub fail_op: StencilOp,
    /// Op when both stencil + depth tests pass.
    pub pass_op: StencilOp,
    /// Op when the stencil test passes but depth fails.
    pub depth_fail_op: StencilOp,
    /// Compare rule for the stencil test.
    pub compare_op: CompareOp,
    /// AND mask applied to reference + buffer values before
    /// the stencil compare.
    pub compare_mask: u8,
    /// AND mask applied to the new stencil value before
    /// writing into the buffer.
    pub write_mask: u8,
    /// Reference value compared against the stencil buffer
    /// and substituted by the `Replace` op.
    pub reference: u8,
}

/// Stencil ops applied per-pixel based on the
/// (stencil pass) × (depth pass) outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StencilOp {
    /// Leave the stencil value unchanged.
    #[default]
    Keep,
    /// Set the stencil value to 0.
    Zero,
    /// Set the stencil value to the per-face `reference`.
    Replace,
    /// Increment with saturation at u8::MAX.
    IncrementAndClamp,
    /// Decrement with saturation at 0.
    DecrementAndClamp,
    /// Bitwise NOT.
    Invert,
    /// Increment with wrap-around past u8::MAX.
    IncrementAndWrap,
    /// Decrement with wrap-around past 0.
    DecrementAndWrap,
}

/// Per-draw stencil state passed via `DrawTriangle`.
#[derive(Debug, Clone, Copy)]
pub struct StencilState {
    /// Face state for triangles whose screen-space winding
    /// matches the active `FrontFace` rule.
    pub front: StencilFaceState,
    /// Face state for back-facing triangles.
    pub back: StencilFaceState,
}

impl Default for DrawTriangle<'_> {
    fn default() -> Self {
        DrawTriangle {
            vertex_attrs: [&[], &[], &[]],
            varyings_per_vertex: [&[], &[], &[]],
            varying_f32_count: 0,
            vertex_index: None,
            uniforms: &[],
            push_constants: &[],
            blend_state: BlendState::default(),
            blend_extra: &[],
            viewport: None,
            scissor:  None,
            cull_mode: CullMode::default(),
            front_face: FrontFace::default(),
            depth_write: true,
            depth_compare_op: CompareOp::default(),
            depth_bounds: None,
            stencil: None,
            depth_bias: None,
            compute_implicit_lod: false,
            sample_count: 1,
            uses_derivatives: false,
            instance_index: 0,
            primitive_id: 0,
            fs_writes_depth: false,
            fs_discards: false,
            swap_rb: false,
            color_slots: u8::MAX,
            provoking_vertex: 0,
            vs_storage_table: 0,
            fs_const_color: None,
            fs_blend_lut: None,
            fs_texblit: None,
            vs_uniforms: &[],
            srgb_target: false,
        }
    }
}

/// Triangle cull mode for the rasterizer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CullMode {
    /// No culling.
    #[default]
    None,
    /// Cull front-facing triangles.
    Front,
    /// Cull back-facing triangles.
    Back,
    /// Cull every triangle.
    FrontAndBack,
}

/// Depth compare op for the rasterizer (mirror of
/// `Tier2CompareOp` / Vulkan `VkCompareOp`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompareOp {
    /// Test never passes.
    Never,
    /// Pass when new < existing (Vulkan default).
    #[default]
    Less,
    /// Pass when new == existing.
    Equal,
    /// Pass when new <= existing.
    LessOrEqual,
    /// Pass when new > existing.
    Greater,
    /// Pass when new != existing.
    NotEqual,
    /// Pass when new >= existing.
    GreaterOrEqual,
    /// Test always passes.
    Always,
}

/// Front-face winding convention for the rasterizer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FrontFace {
    /// CCW winding (in screen-space pixel coordinates) is
    /// front (Vulkan default).
    #[default]
    CounterClockwise,
    /// CW winding is front.
    Clockwise,
}

/// Vulkan-shaped scissor rect, mirrored from the
/// `SetScissorCmd` wire body.  All coordinates are in
/// framebuffer pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct Scissor {
    /// Upper-left x in framebuffer pixels.
    pub x: u32,
    /// Upper-left y in framebuffer pixels.
    pub y: u32,
    /// Scissor width in pixels.
    pub width: u32,
    /// Scissor height in pixels.
    pub height: u32,
}

/// Vulkan-shaped viewport, mirrored from the
/// `SetViewportCmd` wire body.  Held in `DrawTriangle` so the
/// rasterizer can produce framebuffer-pixel coordinates
/// without re-deriving them from frame state.
#[derive(Debug, Clone, Copy, Default)]
pub struct Viewport {
    /// Upper-left x in framebuffer pixels.
    pub x: f32,
    /// Upper-left y in framebuffer pixels.
    pub y: f32,
    /// Viewport width in pixels.
    pub width: f32,
    /// Viewport height in pixels.
    pub height: f32,
    /// Minimum depth in the post-NDC depth range
    /// (accepted but not yet honoured by the rasterizer).
    pub min_depth: f32,
    /// Maximum depth in the post-NDC depth range
    /// (accepted but not yet honoured by the rasterizer).
    pub max_depth: f32,
}

/// Vulkan-shaped per-attachment colour-blend + write-mask
/// state.  Maps onto `VkPipelineColorBlendAttachmentState`
/// minus the rarely-used MIN/MAX/SUBTRACT blend ops (R.5 v1
/// supports ADD only).
#[derive(Debug, Clone, Copy)]
pub struct BlendState {
    /// When `false`, the source colour is written verbatim
    /// (mod the write mask).  The factor / op fields are
    /// ignored.  This is the default — R.1-R.4 behaviour.
    pub enable: bool,
    /// Colour-channel blend factors (RGB).
    pub color: BlendFactorPair,
    /// Alpha-channel blend factors (A).
    pub alpha: BlendFactorPair,
    /// Colour-channel blend op.  R.5 v1: ADD only.
    pub color_op: BlendOp,
    /// Alpha-channel blend op.  R.5 v1: ADD only.
    pub alpha_op: BlendOp,
    /// Per-channel write enable.  When a channel's flag is
    /// `false`, that byte of `pixels` is NOT touched by the
    /// draw.  Independent of blend enable.
    pub write_mask: ColorWriteMask,
}

impl Default for BlendState {
    fn default() -> Self {
        // Source-replace + all-channels write mask: the
        // implicit R.1-R.4 behaviour.
        Self {
            enable: false,
            color: BlendFactorPair { src: BlendFactor::One, dst: BlendFactor::Zero },
            alpha: BlendFactorPair { src: BlendFactor::One, dst: BlendFactor::Zero },
            color_op: BlendOp::Add,
            alpha_op: BlendOp::Add,
            write_mask: ColorWriteMask::ALL,
        }
    }
}

impl BlendState {
    /// Convenience constructor for the standard alpha-over
    /// (a.k.a. premultiplied-source-over after a multiply,
    /// or straight-alpha-over otherwise) compositing rule:
    ///   `result.rgb = src.rgb * src.a + dst.rgb * (1 - src.a)`
    ///   `result.a   = src.a + dst.a * (1 - src.a)`
    /// All-channels write mask.
    pub fn alpha_over() -> Self {
        Self {
            enable: true,
            color: BlendFactorPair {
                src: BlendFactor::SrcAlpha,
                dst: BlendFactor::OneMinusSrcAlpha,
            },
            alpha: BlendFactorPair {
                src: BlendFactor::One,
                dst: BlendFactor::OneMinusSrcAlpha,
            },
            color_op: BlendOp::Add,
            alpha_op: BlendOp::Add,
            write_mask: ColorWriteMask::ALL,
        }
    }
}

/// `(src_factor, dst_factor)` pair for one channel group
/// (colour or alpha).
#[derive(Debug, Clone, Copy)]
pub struct BlendFactorPair {
    /// Factor multiplied by the FS-output colour/alpha.
    pub src: BlendFactor,
    /// Factor multiplied by the existing-pixel colour/alpha.
    pub dst: BlendFactor,
}

/// Per-channel blend factor, matching the subset of Vulkan
/// `VkBlendFactor` values that aren't dual-source or
/// constant-colour (those land later if a real shader needs
/// them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendFactor {
    /// 0 (multiplies the operand away)
    Zero,
    /// 1 (multiplies the operand through unchanged)
    One,
    /// (src.r, src.g, src.b)  / src.a  (alpha-side)
    SrcColor,
    /// (1 - src.rgb)  / (1 - src.a)  (alpha-side)
    OneMinusSrcColor,
    /// (dst.r, dst.g, dst.b)  / dst.a  (alpha-side)
    DstColor,
    /// (1 - dst.rgb)  / (1 - dst.a)  (alpha-side)
    OneMinusDstColor,
    /// (src.a, src.a, src.a)  / src.a  (alpha-side)
    SrcAlpha,
    /// (1 - src.a) per channel
    OneMinusSrcAlpha,
    /// (dst.a, dst.a, dst.a)  / dst.a  (alpha-side)
    DstAlpha,
    /// (1 - dst.a) per channel
    OneMinusDstAlpha,
}

/// Blend equation: `result = factor_op(src*src_factor,
/// dst*dst_factor)`.  R.5 v1 supports `Add` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendOp {
    /// `a + b`
    Add,
}

/// Per-channel write enable.  When all 4 flags are `true`
/// (the default), the entire RGBA pixel is written; when a
/// flag is `false`, that channel's byte in `pixels` is left
/// untouched even when blending says it should change.
#[derive(Debug, Clone, Copy)]
pub struct ColorWriteMask {
    /// Write enable for the red channel.
    pub r: bool,
    /// Write enable for the green channel.
    pub g: bool,
    /// Write enable for the blue channel.
    pub b: bool,
    /// Write enable for the alpha channel.
    pub a: bool,
}

impl ColorWriteMask {
    /// All 4 channels writable (the default).
    pub const ALL: Self = Self { r: true, g: true, b: true, a: true };
    /// No channel writable (effectively skips colour write
    /// altogether — depth/stencil are still updated per
    /// their own flags).
    pub const NONE: Self = Self { r: false, g: false, b: false, a: false };
}

/// Evaluate a colour-side `BlendFactor` against the given
/// `src` and `dst` RGBA values.  Returns a 3-vector of
/// per-channel weights matching the Vulkan spec.
fn color_factor(f: BlendFactor, src: [f32; 4], dst: [f32; 4]) -> [f32; 3] {
    match f {
        BlendFactor::Zero =>
            [0.0; 3],
        BlendFactor::One =>
            [1.0; 3],
        BlendFactor::SrcColor =>
            [src[0], src[1], src[2]],
        BlendFactor::OneMinusSrcColor =>
            [1.0 - src[0], 1.0 - src[1], 1.0 - src[2]],
        BlendFactor::DstColor =>
            [dst[0], dst[1], dst[2]],
        BlendFactor::OneMinusDstColor =>
            [1.0 - dst[0], 1.0 - dst[1], 1.0 - dst[2]],
        BlendFactor::SrcAlpha =>
            [src[3]; 3],
        BlendFactor::OneMinusSrcAlpha =>
            [1.0 - src[3]; 3],
        BlendFactor::DstAlpha =>
            [dst[3]; 3],
        BlendFactor::OneMinusDstAlpha =>
            [1.0 - dst[3]; 3],
    }
}

/// Evaluate an alpha-side `BlendFactor`.  Returns a scalar
/// — Vulkan reduces colour-typed factors to their alpha
/// component when applied to the alpha channel.
fn alpha_factor(f: BlendFactor, src: [f32; 4], dst: [f32; 4]) -> f32 {
    match f {
        BlendFactor::Zero => 0.0,
        BlendFactor::One => 1.0,
        BlendFactor::SrcColor | BlendFactor::SrcAlpha => src[3],
        BlendFactor::OneMinusSrcColor | BlendFactor::OneMinusSrcAlpha =>
            1.0 - src[3],
        BlendFactor::DstColor | BlendFactor::DstAlpha => dst[3],
        BlendFactor::OneMinusDstColor | BlendFactor::OneMinusDstAlpha =>
            1.0 - dst[3],
    }
}

/// Apply a `BlendOp` to a pair of weighted operands.
fn blend_op(op: BlendOp, a: f32, b: f32) -> f32 {
    match op {
        BlendOp::Add => a + b,
    }
}

/// Full blend equation for one pixel.  `src` = FS output,
/// `dst` = existing pixel; returns the post-blend colour.
fn apply_blend(state: &BlendState, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    let sc = color_factor(state.color.src, src, dst);
    let dc = color_factor(state.color.dst, src, dst);
    let sa = alpha_factor(state.alpha.src, src, dst);
    let da = alpha_factor(state.alpha.dst, src, dst);
    [
        blend_op(state.color_op, sc[0] * src[0], dc[0] * dst[0]),
        blend_op(state.color_op, sc[1] * src[1], dc[1] * dst[1]),
        blend_op(state.color_op, sc[2] * src[2], dc[2] * dst[2]),
        blend_op(state.alpha_op, sa    * src[3], da    * dst[3]),
    ]
}

/// Is a blend factor independent of the destination pixel?
/// Dst*/OneMinusDst* read `dst`; everything else is a function of
/// `src` + constants only.
fn blend_factor_dst_independent(f: BlendFactor) -> bool {
    !matches!(f,
        BlendFactor::DstColor | BlendFactor::OneMinusDstColor
        | BlendFactor::DstAlpha | BlendFactor::OneMinusDstAlpha)
}

/// For a CONSTANT `src` and a blend whose every factor is
/// dst-independent, the full blend equation collapses to an affine
/// function of the destination with constant coefficients:
///
///   final[ch] = sc[ch]*src[ch] + dc[ch]*dst[ch]  =  A[ch] + B[ch]*dst[ch]
///
/// with `A[ch] = sc[ch]*src[ch]` and `B[ch] = dc[ch]` (both constant,
/// since the factors don't read dst).  Returns `(A, B)` when every
/// factor qualifies and both ops are Add (the only op), else `None`
/// (caller falls back to per-pixel `apply_blend`).  Evaluating
/// `A + B*dst` is bit-identical to `apply_blend` for these pixels —
/// same f32 products, same `a + b` order — just with the
/// src-only sub-expressions hoisted out of the per-pixel loop.
fn blend_affine(state: &BlendState, src: [f32; 4]) -> Option<([f32; 4], [f32; 4])> {
    if !matches!(state.color_op, BlendOp::Add)
        || !matches!(state.alpha_op, BlendOp::Add)
        || !blend_factor_dst_independent(state.color.src)
        || !blend_factor_dst_independent(state.color.dst)
        || !blend_factor_dst_independent(state.alpha.src)
        || !blend_factor_dst_independent(state.alpha.dst)
    {
        return None;
    }
    // dst is unused by these factors; pass zeros.
    let z = [0.0f32; 4];
    let sc = color_factor(state.color.src, src, z);
    let dc = color_factor(state.color.dst, src, z);
    let sa = alpha_factor(state.alpha.src, src, z);
    let da = alpha_factor(state.alpha.dst, src, z);
    let a = [sc[0] * src[0], sc[1] * src[1], sc[2] * src[2], sa * src[3]];
    let b = [dc[0], dc[1], dc[2], da];
    Some((a, b))
}

/// Build the per-channel const-fill blend LUT for a CONSTANT `src`, or
/// `None` when the blend isn't affine in dst (a dst-dependent factor →
/// caller keeps the per-pixel `apply_blend`).  Entry `[ch][d]` is the
/// final byte for destination byte `d` in channel `ch`, computed with
/// the EXACT scalar op chain (`d/255` → `A + B*dst` → `*255 + 0.5` → u8)
/// so a table lookup is bit-identical to the float blend.  Built once
/// per draw (see `DrawTriangle::fs_blend_lut`).
pub(crate) fn build_blend_lut(
    state: &BlendState,
    src: [f32; 4],
    srgb: bool,
) -> Option<Box<[[u8; 256]; 4]>> {
    let (a, b) = blend_affine(state, src)?;
    let mut lut = Box::new([[0u8; 256]; 4]);
    for ch in 0..4 {
        for d in 0..256usize {
            let dst = decode_dst_channel(d as u8, ch, srgb);
            lut[ch][d] = encode_dst_channel(a[ch] + b[ch] * dst, ch, srgb);
        }
    }
    Some(lut)
}

#[inline]
fn srgb_u8_to_linear(b: u8) -> f32 {
    static LUT: std::sync::LazyLock<[f32; 256]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|i| {
            let c = i as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    LUT[b as usize]
}

#[inline]
fn linear_to_srgb_u8(v: f32) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5) as u8
}

#[inline(always)]
fn decode_dst_channel(b: u8, ch: usize, srgb: bool) -> f32 {
    if srgb && ch < 3 { srgb_u8_to_linear(b) } else { b as f32 / 255.0 }
}

#[inline(always)]
fn encode_dst_channel(v: f32, ch: usize, srgb: bool) -> u8 {
    if srgb && ch < 3 { linear_to_srgb_u8(v) } else { f32_to_u8(v) }
}

/// Saturating float-to-u8 conversion matching the standard
/// sRGB framebuffer convention.
///
/// The explicit NaN / `<=0` / `>=1` branches are redundant with Rust's
/// `as u8` float cast, which already saturates (NaN→0, <0→0, >255→255).
/// Verified bit-identical to the old branchy form across a 2M-point
/// sweep of [-0.5,1.5] plus NaN/±inf/±0/boundary edges — so this is a
/// pure branch-elimination, and the form vectorizes (the per-lane cast
/// in the SIMD const-fill write below relies on the same equivalence).
#[inline(always)]
fn f32_to_u8(v: f32) -> u8 {
    (v * 255.0 + 0.5) as u8
}

/// Errors from [`Tier2Registry::fill_image_fragment`].
#[derive(Debug, thiserror::Error)]
pub enum Tier2ExecError {
    /// `pixels.len()` didn't match `width * height * 4`.
    #[error("pixels buffer length {got} doesn't match expected {expected}")]
    BadPixelsLen {
        /// Required length.
        expected: usize,
        /// Caller-provided length.
        got: usize,
    },
    /// `shader_id` not in the registry (never registered or
    /// forgotten).
    #[error("Tier-2 shader id {0:?} not in registry")]
    UnknownShader(Tier2ShaderId),
    /// The shader doesn't export `atrium_fs_main` (e.g.
    /// it's a vertex or compute shader).
    #[error("shader has no atrium_fs_main entry point")]
    NotAFragmentShader,
    /// The shader doesn't export `atrium_vs_main` (e.g.
    /// it's a fragment or compute shader).
    #[error("shader has no atrium_vs_main entry point")]
    NotAVertexShader,
    /// A per-vertex varying buffer's byte length didn't
    /// match `varying_f32_count * 4`.
    #[error("varyings_per_vertex[{vertex}] length {got} != expected {expected}")]
    BadVaryingBufferLen {
        /// Which of the 3 vertex buffers was wrong.
        vertex: usize,
        /// Required length (`varying_f32_count * 4`).
        expected: usize,
        /// Caller-supplied length.
        got: usize,
    },
    /// The supplied depth buffer's length didn't match
    /// `width * height` (one `f32` per pixel).
    #[error("depth_buffer length {got} != expected {expected}")]
    BadDepthBufferLen {
        /// Required length (`width * height`).
        expected: usize,
        /// Caller-supplied length.
        got: usize,
    },
}

#[cfg(test)]
mod srgb_tests {
    use super::*;

    #[test]
    fn srgb_blend_lut_differs_from_linear_and_matches_gamma_over() {
        let state = BlendState::alpha_over();
        let src = [0.5_f32, 0.25, 0.0, 0.5];
        let srgb_lut = build_blend_lut(&state, src, true).expect("srgb lut");
        let unorm_lut = build_blend_lut(&state, src, false).expect("unorm lut");

        // On black destination (byte 0): sRGB encodes 0.25 -> 137 whereas linear encodes 64.
        assert_eq!(srgb_lut[0][0], 137);
        assert_eq!(unorm_lut[0][0], 64);

        // Alpha channel is always linear (no gamma transfer on alpha).
        assert_eq!(srgb_lut[3][0], unorm_lut[3][0]);

        // Blending src=0.5 alpha=0.5 over sRGB ~0.5 linear (byte 188) yields ~0.5 linear -> 188.
        assert!((187..=189).contains(&srgb_lut[0][188]), "got {}", srgb_lut[0][188]);
    }

    #[test]
    fn rasterize_textured_rect_ignores_zero_dim_or_null_tex() {
        let tex = TexDesc {
            implicit_lod: 0.0,
            data: std::ptr::null(),
            width: 0,
            height: 0,
            stride_bytes: 0,
            format: 0,
            mip_count: 0,
            mip_descs: std::ptr::null(),
            depth: 1,
            slice_bytes: 0,
        };
        let samp = atrium_spv_runtime::SamplerDesc {
            mip_linear: 0,
            mag_filter: 0,
            min_filter: 0,
            wrap_s: 0,
            wrap_t: 0,
            compare_enable: 0,
            compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let mut uniforms = atrium_spv_runtime::descriptor_table_buffer(1);
        // SAFETY: `tex` and `samp` live on stack for the duration of `rasterize_textured_rect`.
        unsafe {
            atrium_spv_runtime::write_descriptor_slot(&mut uniforms, 0, &tex, &samp);
        }
        let draw = DrawTriangle {
            uniforms: &uniforms,
            ..Default::default()
        };
        let setup = TriangleSetup {
            a: (0.0, 0.0),
            b: (4.0, 0.0),
            c: (0.0, 4.0),
            inv_w: [1.0; 3],
            varying_plane: [Vec::new(), Vec::new(), Vec::new()],
            flat: Vec::new(),
            ndc: [[0.0; 3]; 3],
            n: 0,
            varying_bytes: 0,
            total_edge: 16.0,
            top_left: [true; 3],
            front_facing: true,
            primitive_id: 0,
            min_x: 0,
            max_x: 3,
            min_y: 0,
            max_y: 3,
            tile_min_x: 0,
            tile_max_x: 0,
            width: 4,
            depth_compare_op: CompareOp::Always,
            depth_write: false,
            depth_bounds: None,
            depth_bias_offset: 0.0,
            depth_min: 0.0,
            depth_max: 1.0,
            stencil_face: None,
            fs_writes_depth: false,
            draw_idx: 0,
            rect: None,
            rect_uv: None,
        };
        let mut pixels = vec![0xAAu8; 4 * 4 * 4];
        rasterize_textured_rect(&mut pixels, &setup, &draw, [0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 1.0, 1.0], 0, 0);
        assert!(pixels.iter().all(|&b| b == 0xAA));
    }
}

/// Bytes of a scalar, vector or matrix interface type (0 for others).
/// Vertex shader input Locations the driver offers
/// (`maxVertexInputAttributes`): Locations `0..MAX_VERTEX_INPUT_LOCATIONS`.
pub const MAX_VERTEX_INPUT_LOCATIONS: u32 = 16;

/// A vertex shader's Location inputs as `VsInput`s in Location order, or
/// `None` unless each is a 32-bit scalar or vector of one to four
/// components at its own Location below `MAX_VERTEX_INPUT_LOCATIONS`,
/// and the offsets are those inputs packed in Location order (what the
/// compiled code reads). The SPIR-V is the client's: anything else is
/// refused, not repaired.
fn checked_vs_inputs(inputs: &[atrium_spv_ir::VertexInput]) -> Option<Vec<VsInput>> {
    use atrium_spv_ir::{Type, VecElement};
    let word = |e: &VecElement| matches!(e, VecElement::F32 | VecElement::I32 | VecElement::U32);
    let mut v = Vec::with_capacity(inputs.len());
    for i in inputs {
        let bytes = match &i.ty {
            Type::I32 | Type::U32 | Type::F32 => 4,
            Type::Vec2(e) if word(e) => 8,
            Type::Vec3(e) if word(e) => 12,
            Type::Vec4(e) if word(e) => 16,
            _ => return None,
        };
        if i.location >= MAX_VERTEX_INPUT_LOCATIONS {
            return None;
        }
        v.push(VsInput { location: i.location, offset: i.offset, bytes });
    }
    v.sort_by_key(|i| i.location);
    let mut at = 0u32;
    for (k, i) in v.iter().enumerate() {
        if k > 0 && v[k - 1].location == i.location {
            return None;
        }
        if i.offset != at {
            return None;
        }
        at += i.bytes;
    }
    Some(v)
}

/// One Location input of a vertex shader: where its compiled code reads
/// it in a vertex's record, and how many bytes it reads there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsInput {
    /// The input's Location.
    pub location: u32,
    /// Byte offset of the input in one vertex's record.
    pub offset: u32,
    /// Bytes the compiled code reads there.
    pub bytes: u32,
}

fn ir_type_bytes(ty: &atrium_spv_ir::Type) -> u32 {
    use atrium_spv_ir::{Type, VecElement};
    let elem = |e: &VecElement| -> u32 { match e {
        VecElement::I8 | VecElement::U8 => 1,
        VecElement::F16 | VecElement::I16 | VecElement::U16 => 2,
        VecElement::F32 | VecElement::I32 | VecElement::U32 => 4,
        VecElement::F64 | VecElement::I64 | VecElement::U64 => 8,
    } };
    match ty {
        Type::I8 | Type::U8 => 1,
        Type::I16 | Type::U16 | Type::F16 => 2,
        Type::Bool | Type::I32 | Type::U32 | Type::F32 => 4,
        Type::I64 | Type::U64 | Type::F64 => 8,
        Type::Vec2(e) => 2 * elem(e),
        Type::Vec3(e) => 3 * elem(e),
        Type::Vec4(e) => 4 * elem(e),
        t => t.matrix_shape()
            .map_or(0, |(c, r, e)| u32::from(c) * u32::from(r) * elem(&e)),
    }
}

/// Puts the provoking vertex's bits into the `Flat` lanes of one
/// pixel's interpolated varyings (`buf` holds that pixel's lanes).
#[inline]
fn write_flat_lanes(flat: &[(usize, u32)], buf: &mut [u8]) {
    for &(k, bits) in flat {
        if let Some(lane) = buf.get_mut(k * 4..k * 4 + 4) {
            lane.copy_from_slice(&bits.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod interpolation_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Varyings each fragment was handed, by window pixel.
    static SEEN: Mutex<Option<HashMap<(u32, u32), [u32; 4]>>> = Mutex::new(None);

    /// A fragment stage that records its four varying lanes.
    unsafe extern "C" fn record(
        v: *const u8, _u: *const u8, _p: *const u8,
        x: f32, y: f32, _z: f32, _w: f32, _mask: u32,
        _out: *mut f32, _depth: *mut f32, _front: u32, _prim: u32,
    ) {
        // SAFETY: the rasterizer passes `setup.n` (here 4) f32 lanes at `v`.
        let lanes = unsafe { std::slice::from_raw_parts(v, 16) };
        let mut bits = [0u32; 4];
        for (k, b) in bits.iter_mut().enumerate() {
            *b = u32::from_le_bytes([lanes[4 * k], lanes[4 * k + 1], lanes[4 * k + 2], lanes[4 * k + 3]]);
        }
        let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.get_or_insert_with(HashMap::new).insert((x as u32, y as u32), bits);
    }

    fn rasterize(simd: bool, setup: &TriangleSetup, draw: &DrawTriangle<'_>) -> HashMap<(u32, u32), [u32; 4]> {
        *SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(HashMap::new());
        let width = setup.width as usize;
        let mut pixels = vec![0u8; TILE_SIZE as usize * width * 4];
        for stripe in 0..2 {
            let mut task = StripeWork {
                stripe_y: stripe,
                pixels: &mut pixels,
                depth: None,
                stencil: None,
                extra_color: Vec::new(),
                kinds: [TargetKind::Unorm8; MAX_TARGETS],
                wide: false,
            };
            if simd {
                rasterize_stripe_simd(&mut task, setup, draw, record);
            } else {
                // Derivatives keep a draw on the scalar path.
                let scalar = DrawTriangle { uses_derivatives: true, ..*draw };
                rasterize_stripe(&mut task, setup, &scalar, record, None);
            }
        }
        SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or_default()
    }

    /// The eight-lane path hands every fragment the same varying bits as
    /// the scalar path, for a triangle under perspective with a constant
    /// lane and a `Flat` one, so the two cannot drift apart; the constant
    /// is exact and the flat lane is the provoking vertex's bits.
    #[test]
    fn simd_and_scalar_interpolate_the_same_bits() {
        let (a, b, c) = ((1.0, 1.0), (15.0, 2.0), (3.0, 15.0));
        let total_edge = edge_fn(a, b, c);
        let setup = TriangleSetup {
            a, b, c,
            inv_w: [1.0 / 1.3, 1.0 / 2.7, 1.0 / 0.9],
            varying_plane: [
                vec![0.5, 0.1, -3.0, 7.0],
                vec![0.0, 0.8, 1.5, -0.25],
                vec![0.0, -0.3, 2.25, 0.125],
            ],
            // Lane 3 is `Flat`: the provoking vertex's bits (a NaN's here)
            // at every pixel, never interpolated.
            flat: vec![(3, 0x7fc0_0001)],
            ndc: [[0.0; 3]; 3],
            n: 4,
            varying_bytes: 16,
            total_edge,
            top_left: [true; 3],
            front_facing: true,
            primitive_id: 0,
            min_x: 0,
            max_x: 15,
            min_y: 0,
            max_y: 15,
            tile_min_x: 0,
            tile_max_x: 1,
            width: 16,
            depth_compare_op: CompareOp::Always,
            depth_write: false,
            depth_bounds: None,
            depth_bias_offset: 0.0,
            depth_min: 0.0,
            depth_max: 1.0,
            stencil_face: None,
            fs_writes_depth: false,
            draw_idx: 0,
            rect: None,
            rect_uv: None,
        };
        let draw = DrawTriangle { color_slots: 1, ..Default::default() };
        let simd = rasterize(true, &setup, &draw);
        let scalar = rasterize(false, &setup, &draw);
        assert!(simd.len() > 60, "only {} fragments", simd.len());
        for (at, bits) in &simd {
            assert_eq!(Some(bits), scalar.get(at), "fragment {at:?}");
            assert_eq!(bits[0], 0.5f32.to_bits(), "constant lane at {at:?}");
            assert_eq!(bits[3], 0x7fc0_0001, "flat lane at {at:?}");
        }
    }
}

#[cfg(test)]
mod vs_input_tests {
    use super::*;
    use atrium_spv_ir::{Type, VecElement, VertexInput};

    fn input(location: u32, offset: u32, ty: Type) -> VertexInput {
        VertexInput { location, offset, ty, flat: false, noperspective: false }
    }

    /// Only 32-bit scalars and vectors of one to four components, each at
    /// its own Location below 16, packed in Location order, are taken.
    #[test]
    fn vertex_inputs_are_checked_before_any_vertex_is_packed() {
        let vec3 = Type::Vec3(VecElement::F32);
        let good = [input(8, 12, vec3.clone()), input(0, 0, vec3.clone())];
        assert_eq!(checked_vs_inputs(&good), Some(vec![
            VsInput { location: 0, offset: 0, bytes: 12 },
            VsInput { location: 8, offset: 12, bytes: 12 },
        ]));
        assert_eq!(checked_vs_inputs(&[]), Some(vec![]), "no Location inputs");
        let refused: [(&str, Vec<VertexInput>); 5] = [
            ("Location 16", vec![input(16, 0, Type::F32)]),
            ("the same Location twice", vec![input(1, 0, Type::F32), input(1, 4, Type::F32)]),
            ("16-bit components", vec![input(0, 0, Type::Vec4(VecElement::F16))]),
            ("64-bit components", vec![input(0, 0, Type::F64)]),
            ("offsets that overlap", vec![input(0, 0, vec3.clone()), input(1, 8, Type::F32)]),
        ];
        for (what, inputs) in refused {
            assert_eq!(checked_vs_inputs(&inputs), None, "{what}");
        }
    }
}
