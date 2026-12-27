//! Runtime helpers called from compiled tier-2 shaders.
//!
//! ## What this crate is
//!
//! The Atrium-Tier-2 software Vulkan renderer compiles
//! each shader to a position-independent native blob (see
//! `atrium-spv-backend-bespoke` + `atrium-spv-blob`).
//! Some IR ops — image sampling, image fetch — are too
//! heavy to inline in every fragment-shader function and
//! lower instead to *calls into this crate*, per the IR
//! `Op::ImageSample*` doc-comment in
//! `atrium-spv-ir`.
//!
//! ## ABI contract
//!
//! Descriptor structs are `#[repr(C)]` and the entry
//! points are `extern "C"`. A backend emits the standard
//! AAPCS64 call sequence (`bl <helper>`) and the loader
//! / JIT-emit blob path patches the helper's address into
//! a function-pointer slot in the blob's header. No deps:
//! the helpers are pure compute over raw byte buffers.
//!
//! ## What this crate is *not*
//!
//! Not a fast-path SIMD sampler. The point of this first
//! cut is correctness + a clean C-ABI for backends to
//! emit against. An inline-NEON bilinear sampler — the
//! "real" perf bar against `clang -O2` on a software
//! sampler — is a separate, later arc (the RUNBOOK
//! "texture/sampler" scoping marks it as a future
//! follow-on once this is wired through to the JIT-emit
//! path).

#![allow(clippy::missing_safety_doc)]

/// Texel formats the helpers understand. Stable wire-form
/// values (don't renumber) — a backend bakes these
/// constants into the loaded blob's descriptor table.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TexFormat {
    /// 4×u8 unorm, channel order R,G,B,A.
    Rgba8Unorm = 0,
    /// 4×u8 unorm, channel order B,G,R,A. Matches the
    /// Atrium scanout buffer's hardcoded BGRA layout.
    Bgra8Unorm = 1,
    /// 1×u8 unorm, replicated to R; G=B=0, A=1.
    R8Unorm    = 2,
    /// 1×f32 IEEE 754 (4 bytes/texel).  Loaded into the R
    /// lane; G=B=0, A=1.  Common for depth textures, HDR
    /// single-channel data, and per-pixel scalar data
    /// textures (e.g. masks).  Added in Arc 66.
    R32Float   = 3,
    /// 4×f32 IEEE 754 (16 bytes/texel).  Common for HDR
    /// colour buffers, intermediate render targets, and
    /// data textures.  Added in Arc 66.
    Rgba32Float = 4,
    /// 2×u8 unorm (2 bytes/texel).  Channel order R,G;
    /// B=0, A=1 on read.  Common for normal maps (R,G
    /// encode the XY tangent-space normal; Z is
    /// reconstructed in the shader).  Added in Arc 67.
    Rg8Unorm    = 5,
    /// 4×f16 IEEE 754 (8 bytes/texel).  Decoded to f32 on
    /// read.  Common for HDR colour render targets, motion
    /// vectors, intermediate floating-point buffers.
    /// Added in Arc 67.
    Rgba16Float = 6,
    /// 4×u8 sRGB (4 bytes/texel).  Identical wire layout to
    /// `Rgba8Unorm` but the R, G, B channels go through the
    /// sRGB→linear de-gamma curve on read; A stays linear.
    /// Real shaders sample sRGB textures expecting linear
    /// values; this format gives the right answer for the
    /// common albedo/diffuse texture case.  Added in Arc 68.
    Rgba8Srgb   = 7,
    /// 4×u8 sRGB with BGRA channel order.  Same de-gamma
    /// curve as `Rgba8Srgb`; matches Vulkan's
    /// `VK_FORMAT_B8G8R8A8_SRGB`.  Added in Arc 68.
    Bgra8Srgb   = 8,
    /// 1×f16 IEEE 754 (2 bytes/texel).  Decoded to f32 in
    /// the R lane; G=B=0, A=1.  Common for depth-buffer
    /// reads in tone-mapping passes, low-precision masks,
    /// and per-pixel scalar data textures where storage is
    /// at a premium.  Added in Arc 69.
    R16Float    = 9,
    /// 2×f16 IEEE 754 (4 bytes/texel).  Decoded to f32 for
    /// R,G; B=0, A=1.  Common for motion vectors, screen-
    /// space UV offsets, and 2-channel HDR data.  Added in
    /// Arc 69.
    Rg16Float   = 10,
    /// 1×u16 unorm (2 bytes/texel).  Decoded as `r =
    /// value / 65535.0` into the R lane; G=B=0, A=1.  The
    /// classic 16-bit depth-buffer format -- a depth value
    /// of 32768 reads as ≈0.5.  Added in Arc 70.
    R16Unorm    = 11,
}

/// Storage-image texel formats the read/write helpers
/// understand.  Distinct from [`TexFormat`] (sampling): the
/// compute storage-image path needs float formats for
/// general-purpose work.  Stable wire-form values.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFormat {
    /// 4×u8 unorm, channel order R,G,B,A.  4 bytes/texel.
    Rgba8Unorm   = 0,
    /// 1×f32, replicated to R on read; G=B=0, A=1.
    /// 4 bytes/texel.
    R32Float     = 1,
    /// 4×f32, channel order R,G,B,A.  16 bytes/texel.
    Rgba32Float  = 2,
    /// 1×u32 (4 bytes/texel).  Read into the R lane bitwise
    /// -- the runtime exposes the u32 via `f32::from_bits`
    /// so the shader's `OpBitcast` recovers the integer.
    /// Used for visibility buffers, atomic counters, and
    /// any 32-bit per-pixel integer storage.  Added in
    /// Arc 71.
    R32Uint      = 3,
    /// 4×f16 IEEE 754 (8 bytes/texel).  Round-trips through
    /// the inline f16↔f32 converters.  Common for HDR
    /// intermediate render targets in compute pipelines.
    /// Added in Arc 71.
    Rgba16Float  = 4,
}

impl StorageFormat {
    /// Bytes occupied by one texel in this format.
    pub fn bytes_per_texel(self) -> u32 {
        match self {
            StorageFormat::Rgba8Unorm  => 4,
            StorageFormat::R32Float    => 4,
            StorageFormat::Rgba32Float => 16,
            StorageFormat::R32Uint     => 4,
            StorageFormat::Rgba16Float => 8,
        }
    }
}

#[inline]
fn storage_format_from_u32(v: u32) -> StorageFormat {
    match v {
        1 => StorageFormat::R32Float,
        2 => StorageFormat::Rgba32Float,
        3 => StorageFormat::R32Uint,
        4 => StorageFormat::Rgba16Float,
        // 0 and anything malformed -> Rgba8Unorm.
        _ => StorageFormat::Rgba8Unorm,
    }
}

/// A storage-image binding (`image2D` / `image3D`).  Unlike
/// [`TexDesc`], `data` is `*mut` — `OpImageWrite` mutates it.
/// Texels are addressed by pure integer arithmetic
/// (`data + z*slice_bytes + y*stride_bytes + x*bytes_per_texel`);
/// there is no sampler and no filtering.
///
/// The first five fields (`data`..`format`, bytes 0..24) are
/// the original v1 2D layout — backends that only read those
/// offsets stay binary-compatible.  `depth` / `slice_bytes`
/// were appended for `image3D`: a 2D image sets `depth = 1`
/// and `slice_bytes = 0`.  `mip_count` / `mip_descs` were
/// appended for mip-level storage images (Arc 26).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ImageDesc {
    pub data:         *mut u8,
    pub width:        u32,
    pub height:       u32,
    pub stride_bytes: u32,
    /// `StorageFormat` as `u32` for C-ABI portability.
    pub format:       u32,
    /// Number of Z slices (1 for a 2D image).
    pub depth:        u32,
    /// Byte stride between consecutive Z slices.  Ignored
    /// when `depth == 1`; conventionally `height * stride_bytes`.
    pub slice_bytes:  u32,
    /// Number of mip levels.  `0` or `1` means single-level
    /// (the base `data`/`width`/`height`/etc. describe the
    /// only mip); the `*_lod` helpers ignore `mip_descs` in
    /// that case and operate on this `ImageDesc` directly.
    pub mip_count:    u32,
    /// Pointer to an array of per-mip `ImageDesc`s, indexed
    /// `0..mip_count`.  Slot `i` holds the descriptor for
    /// mip level `i`: distinct `data` pointer + dimensions
    /// per level.  May be null when `mip_count <= 1`.
    pub mip_descs:    *const ImageDesc,
}

/// Sampler filter modes. Wire-form values are stable.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode {
    Nearest = 0,
    Linear  = 1,
}

/// Texture-coordinate wrap modes at the [0,1] border.
/// Wire-form values are stable.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    /// Clamp to [0, width-1] / [0, height-1].
    ClampToEdge = 0,
    /// Modular wrap.
    Repeat      = 1,
    /// Triangle wave wrap (mirror at each boundary).
    Mirror      = 2,
}

/// A 2D image binding. `data` points at a row-major texel
/// buffer of `height` rows, each `stride_bytes` long; the
/// pixel format determines bytes-per-texel within a row.
/// The shader sees this as a `texture2D` / `image2D`.
///
/// `mip_count` / `mip_descs` were appended for multi-mip
/// sampling (Arc 29).  Single-mip callers set them to 0 /
/// null; the `*_lod` helpers fall back to the base
/// descriptor when `lod` is out of range.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TexDesc {
    pub data:         *const u8,
    pub width:        u32,
    pub height:       u32,
    pub stride_bytes: u32,
    /// `TexFormat` as `u32` for C-ABI portability.
    pub format:       u32,
    /// Number of mip levels (0 or 1 means single-level).
    pub mip_count:    u32,
    /// Pointer to an array of per-mip `TexDesc`s indexed
    /// `0..mip_count`; mirrors `ImageDesc.mip_descs`.  May
    /// be null when `mip_count <= 1`.
    pub mip_descs:    *const TexDesc,
    /// Number of array layers (1 for a non-array texture).
    /// Appended in Arc 30 for `sampler2DArray` support.
    pub depth:        u32,
    /// Byte stride between consecutive array layers.
    /// Conventionally `height * stride_bytes`; ignored when
    /// `depth == 1`.
    pub slice_bytes:  u32,
    /// The implicit level of detail of the pixel being shaded, worked out
    /// by the rasterizer from the coordinate's derivatives and not clamped;
    /// 0 where it has none. The implicit helpers read the nearest level to
    /// it, and compiled code adds it to `ImageSampleBias`'s bias.
    pub implicit_lod: f32,
}

/// Byte offset of [`TexDesc::implicit_lod`], for the code generators.
pub const TEX_DESC_IMPLICIT_LOD_OFFSET: usize = 48;
const _: () = assert!(std::mem::offset_of!(TexDesc, implicit_lod)
    == TEX_DESC_IMPLICIT_LOD_OFFSET);

/// A sampler binding. Independent of any specific image,
/// per the Vulkan combined-image-sampler model.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SamplerDesc {
    /// `FilterMode` as `u32`.
    pub mag_filter: u32,
    /// `FilterMode` as `u32`.
    pub min_filter: u32,
    /// `WrapMode` as `u32`.
    pub wrap_s:     u32,
    /// `WrapMode` as `u32`.
    pub wrap_t:     u32,
    /// Depth-comparison enable (`VkSamplerCreateInfo::
    /// compareEnable`).  Non-zero ⇒ `atrium_tex_sample_2d_dref`
    /// performs the comparison; 0 ⇒ it falls back to LEQUAL
    /// (the legacy frontend-synthesis behaviour).
    pub compare_enable: u32,
    /// Depth-comparison op (`VkCompareOp` wire value:
    /// 0=NEVER, 1=LESS, 2=EQUAL, 3=LEQUAL, 4=GREATER,
    /// 5=NOT_EQUAL, 6=GEQUAL, 7=ALWAYS).
    pub compare_op: u32,
    /// `VkSamplerCreateInfo::minLod`: every sampled LOD, explicit or
    /// implicit, is clamped to `[min_lod, max_lod]` before a level is
    /// picked.
    pub min_lod: f32,
    /// `VkSamplerCreateInfo::maxLod` (`VK_LOD_CLAMP_NONE` is 1000.0).
    pub max_lod: f32,
    /// `VkSamplerCreateInfo::mipmapMode`: non-zero (LINEAR) blends the
    /// two levels an explicit LOD lies between by its fraction; 0
    /// (NEAREST) reads the nearest level.
    pub mip_linear: u32,
}

/// The sampler's LOD clamp (Vulkan "LOD operation": `clamp(lambda, minLod,
/// maxLod)`), applied before a sampled mip is chosen.
/// Never panics: a NaN bound or LOD, or `max_lod < min_lod` (which the
/// backend refuses when the sampler is made), falls back to level 0's LOD.
#[inline]
fn clamp_lod(s: &SamplerDesc, lod: f32) -> f32 {
    if lod.is_nan() || s.min_lod.is_nan() || s.max_lod.is_nan() || s.max_lod < s.min_lod {
        return 0.0;
    }
    lod.max(s.min_lod).min(s.max_lod)
}

// ── Uniforms-buffer layout (v1) ───────────────────────────
//
// How a compiled shader finds its bound textures + samplers
// + the runtime helpers to call. The Atrium-Tier-2
// fragment-shader AAPCS64 split passes a `uniforms` pointer
// in X1 (per docs/spec/tier2-renderer.md §4.1). v1 of the
// texture path overlays the buffer's prefix with:
//
//   bytes  0..72 : runtime-helper function pointers
//                  ( 0:  atrium_tex_sample_2d
//                    8:  atrium_tex_fetch_2d
//                   16:  atrium_tex_sample_2d_lod
//                   24:  atrium_tex_sample_2d_array
//                   32:  atrium_tex_sample_cube
//                   40:  atrium_tex_gather_2d
//                   48:  atrium_tex_sample_2d_array_lod
//                   56:  atrium_tex_sample_cube_lod
//                   64:  atrium_tex_sample_2d_dref
//                   72:  atrium_deriv )
//   bytes 80..   : flat descriptor table — slot `B` at
//                  byte `UNIFORMS_DESC_BASE + B*16`,
//                  carrying ( 0: tex_desc*, 8: samp_desc* )
//
// A backend that sees an `ImageSample` against binding `B`
// emits the call-via-pointer sequence:
//
//     ldr  x_fn,   [X1]                    ; helper ptr
//     ldr  x_tex,  [X1, #16 + B*16]        ; tex_desc*
//     ldr  x_samp, [X1, #16 + B*16 + 8]    ; samp_desc*
//     blr  x_fn
//
// The deliberate `blr <reg>` (not `bl <symbol>`) keeps the
// emitted code reloc-free, so the bespoke JIT-emit blob
// path works unchanged — the host caller patches in the
// helper addresses at descriptor-table build time. The
// Cranelift `compile()` (object → cc → dlopen) path uses
// the same mechanism rather than relying on `cc`'s
// dynamic-linker to resolve the runtime crate; this keeps
// the two backends on a single descriptor-table ABI.
//
// Shaders that *also* read a uniform block must arrange for
// it to live past the descriptor table (set the buffer's
// binding offsets accordingly). Multi-set support + a
// dedicated descriptor-table register (X6) land later when
// a real shader needs both.

/// One StorageBuffer binding in the shader ABI v5 descriptor table
/// (compute `out_buffer`, vertex `storage_table`): the buffer's base and
/// its size in bytes. Generated code checks every SSBO access against
/// `size` and sends an out-of-bounds one to the table's sink instead
/// (docs/spec/tier2-robust-access.md), so `size` must never exceed the
/// buffer. A zero-size binding may have a null base.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SsboDesc {
    /// Buffer base address.
    pub base: u64,
    /// Bytes the shader may touch from `base`.
    pub size: u64,
}

impl SsboDesc {
    /// Describe `buf`.
    pub fn of(buf: &[u8]) -> Self {
        SsboDesc { base: buf.as_ptr() as u64, size: buf.len() as u64 }
    }
}

/// Bytes per [`SsboDesc`] table entry.
pub const SSBO_DESC_BYTES: usize = 16;

/// Size of the sink an out-of-bounds SSBO access goes to: the largest
/// single access (a mat4).
pub const SSBO_SINK_BYTES: usize = 64;

/// Byte offset, relative to the table pointer the shader gets, of the
/// sink's address: the 16 bytes before entry 0 hold
/// `{ u64 sink, u64 atrium_num_workgroups }`.
pub const SSBO_SINK_OFFSET: i32 = -16;

/// Byte offset, relative to the table pointer the shader gets, of the
/// `atrium_num_workgroups` helper pointer in header word 1.
pub const SSBO_NUM_WORKGROUPS_OFFSET: i32 = -8;

/// An ABI v5 StorageBuffer descriptor table with its sink and runtime helper
/// header (`[sink_ptr, atrium_num_workgroups]` before entry 0). Pass
/// [`SsboTable::as_ptr`] as the shader's table argument; keep the table
/// (and the buffers it describes) alive while the shader runs. Out-of-
/// bounds writes from any invocation land in the sink and are lost;
/// out-of-bounds reads return whatever is there (Vulkan's
/// robustBufferAccess allows both).
pub struct SsboTable {
    words: Vec<u64>,
    _sink: Box<[u64; SSBO_SINK_BYTES / 8]>,
}

impl SsboTable {
    /// A table over `descs`, entry i for binding i.
    ///
    /// Writes `sink_ptr` to header word 0 (`[table_ptr - 16]`) and
    /// `atrium_num_workgroups` to header word 1 (`[table_ptr - 8]`).
    pub fn new(descs: &[SsboDesc]) -> Self {
        let mut sink = Box::new([0u64; SSBO_SINK_BYTES / 8]);
        let mut words = Vec::with_capacity(2 + 2 * descs.len());
        words.push(sink.as_mut_ptr() as u64);
        words.push(atrium_num_workgroups as *const () as usize as u64);
        for d in descs {
            words.push(d.base);
            words.push(d.size);
        }
        SsboTable { words, _sink: sink }
    }

    /// The table pointer for the shader: entry 0.
    pub fn as_ptr(&self) -> *mut u8 {
        // SAFETY: `words` always starts with the two 8-byte header words
        // (`[sink_ptr, atrium_num_workgroups]` at `SSBO_SINK_OFFSET = -16` and
        // `SSBO_NUM_WORKGROUPS_OFFSET = -8` relative to entry 0), so `.add(2)`
        // stays within the `words` allocation (one-past-the-end when `descs`
        // is empty) and reads at -16/-8 stay within the live `words` header.
        unsafe { self.words.as_ptr().add(2) as *mut u8 }
    }
}

/// Offset of the runtime-helper pointer block at the start
/// of the uniforms buffer. `uniforms + 0` is
/// `atrium_tex_sample_2d`; `uniforms + 8` is
/// `atrium_tex_fetch_2d`.
pub const UNIFORMS_HELPERS_BASE: usize = 0;

/// Offset of the descriptor table within the uniforms
/// buffer. Slot `B` lives at `UNIFORMS_DESC_BASE + B * DESC_SLOT_BYTES`.
/// Grew from 16 → 24 (Arc 29 sample_2d_lod) → 32 (Arc 30
/// sample_2d_array) → 40 (Arc 31 sample_cube) → 48 (Arc 32
/// gather_2d) → 64 (Arc 35 array_lod + cube_lod) → 72
/// (sample_2d_dref / shadow) → 80 (atrium_deriv).
pub const UNIFORMS_DESC_BASE: usize = 80;

/// Bytes per descriptor slot in the table. Two 64-bit
/// pointers packed back-to-back — `tex_desc*` then
/// `samp_desc*`.
pub const DESC_SLOT_BYTES: usize = 16;

#[inline]
pub(crate) fn checked_table_bytes(base: usize, count: usize, slot_bytes: usize) -> Option<usize> {
    base.checked_add(count.checked_mul(slot_bytes)?)
}

#[inline]
pub(crate) fn checked_texel_coords(
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    stride_bytes: u32,
) -> Option<(u32, u32, usize)> {
    if width == 0 || height == 0 {
        return None;
    }
    let xc = x.min(width - 1);
    let yc = y.min(height - 1);
    let row_off = (yc as usize).checked_mul(stride_bytes as usize)?;
    Some((xc, yc, row_off))
}

/// Build a uniforms-buffer prefix sized for `count`
/// descriptor slots, including the 16-byte runtime-helper
/// header. Caller fills helper pointers with
/// [`write_helper_pointers`] and descriptor slots with
/// [`write_descriptor_slot`].
pub fn descriptor_table_buffer(count: usize) -> Vec<u8> {
    let total = checked_table_bytes(UNIFORMS_DESC_BASE, count, DESC_SLOT_BYTES)
        .expect("descriptor table size overflow");
    vec![0u8; total]
}

// ── Compute storage-image descriptor table ────────────────
//
// Compute shaders that use `image2D` / `image3D` storage
// images get a SEPARATE descriptor table, passed in the X0
// slot (which the compute calling convention otherwise leaves
// null).  Layout:
//
//   bytes  0..64 : runtime-helper pointers
//                  ( 0:  atrium_img_read_2d
//                    8:  atrium_img_write_2d
//                   16:  atrium_img_read_3d
//                   24:  atrium_img_write_3d
//                   32:  atrium_img_read_2d_lod
//                   40:  atrium_img_write_2d_lod
//                   48:  atrium_img_read_3d_lod
//                   56:  atrium_img_write_3d_lod )
//   bytes 64..   : descriptor table — slot `B` at byte
//                  `IMG_TABLE_DESC_BASE + B*IMG_DESC_SLOT_BYTES`,
//                  holding a single `ImageDesc*`.
//
// Storage images have no sampler, so each slot is one
// pointer (8 bytes) rather than the texture table's pair.

/// Offset of the `atrium_barrier` function-pointer slot
/// within the compute image-table buffer.  The bespoke
/// backend's lowering of `Op::Barrier` emits
/// `ldr x9, [X19, #IMG_TABLE_BARRIER_OFFSET]; blr x9`.  The
/// dispatcher (`Tier2Backend::dispatch_compute`) populates
/// this slot before each dispatch.  Added in Arc 150
/// (commit 2 of the workgroup-barrier work).
pub const IMG_TABLE_BARRIER_OFFSET: usize = 64;

/// Offset of the descriptor table within the compute
/// storage-image table buffer.  Grew from 32 to 64 when the
/// four `_lod` mip-aware helpers were added in Arc 26, and
/// from 64 to 72 when `IMG_TABLE_BARRIER_OFFSET` carved out
/// an 8-byte slot for the `atrium_barrier` fn ptr at byte 64
/// (Arc 150).  ABI-breaking change -- invalidates every
/// pre-v2 cached shader.
pub const IMG_TABLE_DESC_BASE: usize = 72;

/// Bytes per storage-image descriptor slot — one
/// `ImageDesc*`.
pub const IMG_DESC_SLOT_BYTES: usize = 8;

/// Build a compute storage-image table buffer sized for
/// `count` image bindings, including the 16-byte helper
/// header.  Fill helpers with [`write_image_helper_pointers`]
/// and slots with [`write_image_descriptor_slot`].
pub fn image_table_buffer(count: usize) -> Vec<u8> {
    let total = checked_table_bytes(IMG_TABLE_DESC_BASE, count, IMG_DESC_SLOT_BYTES)
        .expect("image table size overflow");
    vec![0u8; total]
}

/// Write the eight storage-image helper pointers
/// (2D / 3D × read / write × base / lod) into a compute
/// storage-image table.  The four `_lod` helpers take an
/// extra `lod: i32` argument and indirect through
/// `ImageDesc.mip_descs[lod]` when `lod < mip_count`.
///
/// # Safety
/// The function pointers must outlive every shader
/// invocation that uses this buffer.
#[allow(clippy::too_many_arguments)]
pub unsafe fn write_image_helper_pointers(
    buf: &mut [u8],
    read_2d:  unsafe extern "C" fn(*const ImageDesc, i32, i32, *mut f32),
    write_2d: unsafe extern "C" fn(*const ImageDesc, i32, i32, *const f32),
    read_3d:  unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, *mut f32),
    write_3d: unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, *const f32),
    read_2d_lod: unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, *mut f32),
    write_2d_lod: unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, *const f32),
    read_3d_lod: unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, i32, *mut f32),
    write_3d_lod: unsafe extern "C" fn(
        *const ImageDesc, i32, i32, i32, i32, *const f32),
) {
    assert!(buf.len() >= IMG_TABLE_DESC_BASE,
        "image table buffer too small for the helper header");
    let r2  = (read_2d      as usize as u64).to_le_bytes();
    let w2  = (write_2d     as usize as u64).to_le_bytes();
    let r3  = (read_3d      as usize as u64).to_le_bytes();
    let w3  = (write_3d     as usize as u64).to_le_bytes();
    let r2l = (read_2d_lod  as usize as u64).to_le_bytes();
    let w2l = (write_2d_lod as usize as u64).to_le_bytes();
    let r3l = (read_3d_lod  as usize as u64).to_le_bytes();
    let w3l = (write_3d_lod as usize as u64).to_le_bytes();
    buf[ 0.. 8].copy_from_slice(&r2);
    buf[ 8..16].copy_from_slice(&w2);
    buf[16..24].copy_from_slice(&r3);
    buf[24..32].copy_from_slice(&w3);
    buf[32..40].copy_from_slice(&r2l);
    buf[40..48].copy_from_slice(&w2l);
    buf[48..56].copy_from_slice(&r3l);
    buf[56..64].copy_from_slice(&w3l);
}

/// Write the `atrium_barrier` function pointer into the
/// image-table at [`IMG_TABLE_BARRIER_OFFSET`].  The
/// dispatcher calls this once per dispatch before invoking
/// the shader; bespoke + cranelift backends lower
/// `Op::Barrier` to a load-and-call through this slot.
///
/// # Safety
/// `barrier_fn` must outlive every shader invocation using
/// this buffer (in practice it points at
/// [`atrium_barrier`] in this crate, which is static-lifetime).
pub unsafe fn write_barrier_helper_ptr(
    buf: &mut [u8],
    barrier_fn: unsafe extern "C" fn(),
) {
    assert!(buf.len() >= IMG_TABLE_BARRIER_OFFSET + 8,
        "image table buffer too small for the barrier slot");
    let bytes = (barrier_fn as usize as u64).to_le_bytes();
    buf[IMG_TABLE_BARRIER_OFFSET..IMG_TABLE_BARRIER_OFFSET + 8]
        .copy_from_slice(&bytes);
}

/// Workgroup-scope control barrier.  Called by compiled
/// shaders at every `Op::Barrier` site (originally a
/// SPIR-V `OpControlBarrier` with `Scope::Workgroup`).
///
/// Reads a per-thread barrier handle (set by
/// [`set_thread_barrier`] in the dispatcher) and waits on it.
/// When the handle is `None`, returns immediately -- this is
/// the single-invocation-per-workgroup case where there's
/// nothing to synchronise with.
///
/// The actual `std::sync::Barrier` lives in the dispatcher
/// (one per workgroup); the runtime side just owns the
/// thread-local indirection so the shader can reach it
/// through a function pointer rather than a stable extern
/// symbol.  Arc 150.
/// Diagnostic counter: incremented by every `atrium_barrier`
/// call.  Used by the dispatcher's smoke harness to confirm
/// that compiled shaders actually call into the barrier
/// helper.  Cheap atomic; no synchronisation cost beyond a
/// single relaxed RMW.
pub static ATRIUM_BARRIER_CALLS:
    std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[no_mangle]
pub unsafe extern "C" fn atrium_barrier() {
    ATRIUM_BARRIER_CALLS.fetch_add(
        1, std::sync::atomic::Ordering::Relaxed);
    THREAD_BARRIER.with(|cell| {
        // Clone the Arc out before waiting so we don't hold
        // the RefCell borrow across the (potentially long)
        // wait -- another path on the same thread might want
        // to read the cell.  (Today nothing else does, but
        // the discipline is cheap.)
        let b = cell.borrow().clone();
        if let Some(b) = b {
            b.wait();
        }
    });
}

thread_local! {
    /// Per-OS-thread workgroup barrier handle.  The dispatcher
    /// (`Tier2Backend::dispatch_compute`, Arc 150 commit 3)
    /// constructs one `Arc<std::sync::Barrier>` per workgroup,
    /// then for each invocation spawns a thread, stashes the
    /// Arc in this TLS slot, calls cs_main, and clears the
    /// slot.  `atrium_barrier` reads it.
    static THREAD_BARRIER:
        std::cell::RefCell<Option<std::sync::Arc<std::sync::Barrier>>>
        = const { std::cell::RefCell::new(None) };
}

/// Set the per-thread barrier handle.  Called by
/// `Tier2Backend::dispatch_compute` before invoking cs_main
/// in a worker thread.
pub fn set_thread_barrier(b: std::sync::Arc<std::sync::Barrier>) {
    THREAD_BARRIER.with(|cell| *cell.borrow_mut() = Some(b));
}

/// Clear the per-thread barrier handle after cs_main returns.
pub fn clear_thread_barrier() {
    THREAD_BARRIER.with(|cell| *cell.borrow_mut() = None);
}

thread_local! {
    /// Per-OS-thread compute dispatch grid dimensions `(gx, gy, gz)` for
    /// shaders that query `gl_NumWorkGroups` at runtime.  Defaults to
    /// `[1, 1, 1]`.  `Tier2Backend::dispatch_compute` sets this before each
    /// worker thread runs `cs_main` and resets it afterwards.
    static THREAD_NUM_WORKGROUPS:
        std::cell::Cell<[u32; 3]>
        = const { std::cell::Cell::new([1, 1, 1]) };
}

/// Set the per-thread `gl_NumWorkGroups` dimensions before running a compute
/// workgroup on the current OS thread.
pub fn set_thread_num_workgroups(groups: [u32; 3]) {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.set(groups));
}

/// Reset the per-thread `gl_NumWorkGroups` dimensions back to `[1, 1, 1]`.
pub fn clear_thread_num_workgroups() {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.set([1, 1, 1]));
}

/// Read the active thread's `(gx, gy, gz)` compute workgroup count.
pub fn thread_num_workgroups() -> [u32; 3] {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.get())
}

/// Write the active thread's `(gx, gy, gz)` workgroup count into `out[0..3]`.
///
/// # Safety
/// If `out` is non-null, it must point to 3 writable `u32` elements.
#[no_mangle]
pub unsafe extern "C" fn atrium_num_workgroups(out: *mut u32) {
    if out.is_null() {
        return;
    }
    let dims = THREAD_NUM_WORKGROUPS.with(|cell| cell.get());
    // SAFETY: caller guarantees `out` has room for 3 `u32` lanes.
    unsafe {
        std::ptr::copy_nonoverlapping(dims.as_ptr(), out, 3);
    }
}

/// Return `gl_NumWorkGroups.x` for the calling compute worker thread.
#[no_mangle]
pub extern "C" fn atrium_num_workgroups_x() -> u32 {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.get()[0])
}

/// Return `gl_NumWorkGroups.y` for the calling compute worker thread.
#[no_mangle]
pub extern "C" fn atrium_num_workgroups_y() -> u32 {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.get()[1])
}

/// Return `gl_NumWorkGroups.z` for the calling compute worker thread.
#[no_mangle]
pub extern "C" fn atrium_num_workgroups_z() -> u32 {
    THREAD_NUM_WORKGROUPS.with(|cell| cell.get()[2])
}

/// Write an `ImageDesc*` at binding slot `slot`.
///
/// # Safety
/// `img` must outlive every shader invocation using this
/// buffer.
pub unsafe fn write_image_descriptor_slot(
    buf: &mut [u8],
    slot: usize,
    img: *const ImageDesc,
) {
    let base = IMG_TABLE_DESC_BASE + slot * IMG_DESC_SLOT_BYTES;
    assert!(buf.len() >= base + IMG_DESC_SLOT_BYTES,
        "image table buffer too small for slot {slot}");
    let bytes = (img as usize as u64).to_le_bytes();
    buf[base..base + 8].copy_from_slice(&bytes);
}

/// Write the runtime-helper function-pointer header.  Four
/// helpers: `atrium_tex_sample_2d` (implicit-LOD; always
/// mip 0), `atrium_tex_fetch_2d` (texel-fetch with LOD),
/// `atrium_tex_sample_2d_lod` (explicit-LOD with mip
/// selection), and `atrium_tex_sample_2d_array` (implicit-
/// LOD `sampler2DArray` with a `layer: f32` arg, mip 0).
///
/// # Safety
/// The function pointers must remain valid for the lifetime
/// of every shader invocation that uses this buffer.
#[allow(clippy::too_many_arguments)]
pub unsafe fn write_helper_pointers(
    buf: &mut [u8],
    sample_2d: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, *mut f32),
    fetch_2d: unsafe extern "C" fn(
        *const TexDesc, i32, i32, i32, *mut f32),
    sample_2d_lod: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, f32, *mut f32),
    sample_2d_array: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, f32, *mut f32),
    sample_cube: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, f32, *mut f32),
    gather_2d: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, i32, *mut f32),
    sample_2d_array_lod: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc,
        f32, f32, f32, f32, *mut f32),
    sample_cube_lod: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc,
        f32, f32, f32, f32, *mut f32),
    sample_2d_dref: unsafe extern "C" fn(
        *const TexDesc, *const SamplerDesc, f32, f32, f32, *mut f32),
    deriv: unsafe extern "C" fn(f32, u32, u32) -> f32,
) {
    assert!(buf.len() >= UNIFORMS_DESC_BASE,
        "uniforms buffer too small for the helper header");
    let s  = (sample_2d       as usize as u64).to_le_bytes();
    let f  = (fetch_2d        as usize as u64).to_le_bytes();
    let sl = (sample_2d_lod   as usize as u64).to_le_bytes();
    let sa = (sample_2d_array as usize as u64).to_le_bytes();
    let sc = (sample_cube     as usize as u64).to_le_bytes();
    let g  = (gather_2d           as usize as u64).to_le_bytes();
    let sal = (sample_2d_array_lod as usize as u64).to_le_bytes();
    let scl = (sample_cube_lod     as usize as u64).to_le_bytes();
    let sd  = (sample_2d_dref       as usize as u64).to_le_bytes();
    let dv  = (deriv                as usize as u64).to_le_bytes();
    buf[ 0.. 8].copy_from_slice(&s);
    buf[ 8..16].copy_from_slice(&f);
    buf[16..24].copy_from_slice(&sl);
    buf[24..32].copy_from_slice(&sa);
    buf[32..40].copy_from_slice(&sc);
    buf[40..48].copy_from_slice(&g);
    buf[48..56].copy_from_slice(&sal);
    buf[56..64].copy_from_slice(&scl);
    buf[64..72].copy_from_slice(&sd);
    buf[72..80].copy_from_slice(&dv);
}

/// Write a `(tex_desc, samp_desc)` pointer pair at binding
/// slot `slot`. The buffer must be
/// `>= UNIFORMS_DESC_BASE + (slot + 1) * DESC_SLOT_BYTES`
/// long.
///
/// # Safety
/// The host pointers must outlive every shader invocation
/// that reads them through this table.
pub unsafe fn write_descriptor_slot(
    buf: &mut [u8],
    slot: usize,
    tex: *const TexDesc,
    samp: *const SamplerDesc,
) {
    let base = UNIFORMS_DESC_BASE + slot * DESC_SLOT_BYTES;
    assert!(buf.len() >= base + DESC_SLOT_BYTES,
        "descriptor-table buffer too small for slot {slot}");
    let tex_bytes  = (tex as usize as u64).to_le_bytes();
    let samp_bytes = (samp as usize as u64).to_le_bytes();
    buf[base    .. base +  8].copy_from_slice(&tex_bytes);
    buf[base + 8.. base + 16].copy_from_slice(&samp_bytes);
}

// ── Quad-lockstep derivative context ──────────────────────
//
// `OpDPdx`/`OpDPdy`/`OpFwidth` need the operand value at all
// four pixels of a 2x2 quad.  The rasterizer drives a
// two-pass re-execution per quad: a PROBE pass runs the FS
// for each of the 4 lanes, recording every derivative-site's
// operand value via `atrium_deriv`; then a FINAL pass runs
// the FS again, and `atrium_deriv` returns the recorded
// lane-difference.  The per-thread `QUAD` context carries
// the mode + current lane + per-site operand store (one
// rayon worker = one stripe = one thread, so a thread-local
// is race-free).

/// Quad lane order: 0 = top-left, 1 = top-right,
/// 2 = bottom-left, 3 = bottom-right.  dFdx = lane1 - lane0,
/// dFdy = lane2 - lane0.
struct QuadState {
    /// 0 = inactive (derivatives return 0), 1 = probe,
    /// 2 = final.
    mode: u32,
    /// Current quad lane being executed (0..4).
    lane: usize,
    /// Per-site operand values recorded in the probe pass,
    /// keyed by the op's `site` id: `[lane0, lane1, lane2,
    /// lane3]`.
    recorded: std::collections::HashMap<u32, [f32; 4]>,
}

impl Default for QuadState {
    fn default() -> Self {
        QuadState { mode: 0, lane: 0, recorded: std::collections::HashMap::new() }
    }
}

thread_local! {
    static QUAD: std::cell::RefCell<QuadState> =
        std::cell::RefCell::new(QuadState::default());
}

/// Reset the quad context for a new 2x2 quad + enter PROBE
/// mode.  Called by the rasterizer before running the FS for
/// the quad's four lanes.
pub fn quad_probe_begin() {
    QUAD.with(|q| {
        let mut q = q.borrow_mut();
        q.mode = 1;
        q.lane = 0;
        q.recorded.clear();
    });
}

/// Switch to FINAL mode (derivatives now return recorded
/// lane-differences).
pub fn quad_final_begin() {
    QUAD.with(|q| q.borrow_mut().mode = 2);
}

/// Set the lane (0..4) for the next FS invocation.
pub fn quad_set_lane(lane: usize) {
    QUAD.with(|q| q.borrow_mut().lane = lane);
}

/// Leave quad mode (subsequent `atrium_deriv` calls return
/// 0).  Called when the quad finishes / for non-derivative
/// draws.
pub fn quad_end() {
    QUAD.with(|q| {
        let mut q = q.borrow_mut();
        q.mode = 0;
        q.recorded.clear();
    });
}

/// `atrium_deriv` — screen-space derivative helper (table
/// slot #9).  `axis`: 0 = dFdx, 1 = dFdy, 2 = fwidth.
///
/// PROBE mode: record `value` for `(site, current lane)` and
/// return 0.  FINAL mode: return the recorded lane-difference
/// (dFdx = lane1-lane0, dFdy = lane2-lane0, fwidth =
/// |dFdx|+|dFdy|).  Inactive: return 0.
///
/// # Safety
/// Pure (reads only the thread-local); the `extern "C"`
/// signature exists so compiled shaders can call it through
/// the helper-pointer table.
#[no_mangle]
pub unsafe extern "C" fn atrium_deriv(value: f32, site: u32, axis: u32) -> f32 {
    QUAD.with(|q| {
        let mut q = q.borrow_mut();
        match q.mode {
            1 => {
                let lane = q.lane.min(3);
                let slot = q.recorded.entry(site).or_insert([0.0; 4]);
                slot[lane] = value;
                0.0
            }
            2 => {
                let rec = q.recorded.get(&site).copied().unwrap_or([0.0; 4]);
                let lane = q.lane.min(3);
                let ddx = if lane & 2 == 0 {
                    rec[1] - rec[0]
                } else {
                    rec[3] - rec[2]
                };
                let ddy = if lane & 1 == 0 {
                    rec[2] - rec[0]
                } else {
                    rec[3] - rec[1]
                };
                match axis {
                    0 => ddx,
                    1 => ddy,
                    _ => ddx.abs() + ddy.abs(),
                }
            }
            _ => 0.0,
        }
    })
}

// ── Helpers ───────────────────────────────────────────────

/// Sample a 2D image at normalised UV coordinates with
/// implicit LOD (LOD computation deferred — this v1
/// always samples mip 0). Writes RGBA32F into
/// `out_rgba[0..4]`.
///
/// # Safety
/// * `tex` and `samp` must be valid pointers.
/// * `tex.data` must point at `>= tex.height * tex.stride_bytes`
///   readable bytes.
/// * `out_rgba` must point at `>= 16` writable bytes.
/// * `tex.format` must be a valid `TexFormat` discriminant.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_2d(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32,
    out_rgba: *mut f32,
) {
    let t = implicit_level(&*tex);
    let s = &*samp;
    let rgba = sample_2d_impl(t, s, u, v);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// Resolve a `(base TexDesc, lod)` pair to the descriptor
/// that holds the texel data for that mip level.  A `lod`
/// past the last level reads the last level (Vulkan clamps
/// the level to `levelCount - 1`); a single-mip binding (or
/// null `mip_descs`) always reads the base descriptor.
#[inline]
unsafe fn pick_tex_mip<'a>(tex: &'a TexDesc, lod: i32) -> &'a TexDesc {
    if lod <= 0 || tex.mip_count <= 1 || tex.mip_descs.is_null() {
        return tex;
    }
    let l = (lod as u32).min(tex.mip_count - 1);
    // SAFETY: `mip_descs` holds `mip_count` descriptors (TexDesc's
    // contract) and `l < mip_count`.
    &*tex.mip_descs.add(l as usize)
}

/// The level an implicit-LOD read takes: the nearest to the pixel's
/// implicit LOD (level 0 when it is magnified, or has none).
///
/// # Safety
/// As for [`pick_tex_mip`].
#[inline]
unsafe fn implicit_level(tex: &TexDesc) -> &TexDesc {
    pick_tex_mip(tex, tex.implicit_lod.round() as i32)
}

/// A read at an explicit LOD: the sampler's clamp, then the nearest level
/// (NEAREST), or the two levels the LOD lies between blended by its
/// fraction (LINEAR; a LOD at or past the last level reads the last).
/// `read` samples one level.
///
/// # Safety
/// `tex` as for [`pick_tex_mip`].
unsafe fn read_at_lod(tex: &TexDesc, s: &SamplerDesc, lod: f32,
                      read: impl Fn(&TexDesc) -> [f32; 4]) -> [f32; 4] {
    let l = clamp_lod(s, lod);
    if s.mip_linear == 0 || !(l > 0.0) || tex.mip_count <= 1 || tex.mip_descs.is_null() {
        // Vulkan's nearest level is ceil(lod + 0.5) - 1: a half rounds down.
        return read(pick_tex_mip(tex, ((l + 0.5).ceil() - 1.0) as i32));
    }
    let l = l.min((tex.mip_count - 1) as f32);
    let low = l.floor();
    let part = l - low;
    let a = read(pick_tex_mip(tex, low as i32));
    if part <= 0.0 {
        return a;
    }
    let b = read(pick_tex_mip(tex, low as i32 + 1));
    std::array::from_fn(|k| a[k] * (1.0 - part) + b[k] * part)
}

/// Fetch a single texel by integer coordinates (no
/// filtering, no wrap — the caller is responsible for
/// keeping `(x, y)` in range).  `lod` selects the mip
/// level via `TexDesc.mip_descs[lod]` when in range;
/// otherwise the base descriptor is used.
///
/// # Safety
/// As for `atrium_tex_sample_2d`. Additionally, `x` and
/// `y` must be in `[0, tex.width)` × `[0, tex.height)` of
/// the selected mip level.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_fetch_2d(
    tex: *const TexDesc,
    x: i32, y: i32, lod: i32,
    out_rgba: *mut f32,
) {
    let t = pick_tex_mip(&*tex, lod);
    let rgba = fetch_texel_impl(t, x as u32, y as u32);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// `textureGather(sampler2D, vec2, int component)`:
/// fetch one channel from each texel of the 2×2 footprint
/// around `(u, v)` and pack into a vec4 per the GLSL
/// element ordering:
///   out[0] = texel(i,   j+1).component   // (0, 1)
///   out[1] = texel(i+1, j+1).component   // (1, 1)
///   out[2] = texel(i+1, j  ).component   // (1, 0)
///   out[3] = texel(i,   j  ).component   // (0, 0)
/// where `(i, j)` is the lower-left corner of the bilinear
/// footprint (`floor(u*w - 0.5)`, `floor(v*h - 0.5)`) and
/// each fetched coordinate is wrapped per the sampler's
/// wrap modes (matching the Vulkan
/// "VK_KHR_image_format_list" cubemap-compatible Gather
/// shape).  `component` is the channel index 0..3.
///
/// # Safety
/// As for `atrium_tex_sample_2d`.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_gather_2d(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32, component: i32,
    out_rgba: *mut f32,
) {
    let t = &*tex;
    let s = &*samp;
    let ws = wrap_from_u32(s.wrap_s);
    let wt = wrap_from_u32(s.wrap_t);
    // Same continuous coordinate convention as sample_2d:
    // u'=u*w-0.5, v'=v*h-0.5.  The footprint corner `(i, j)`
    // is `floor(u', v')`.
    let x = u * t.width as f32 - 0.5;
    let y = v * t.height as f32 - 0.5;
    let i0 = x.floor() as i32;
    let j0 = y.floor() as i32;
    let i1 = i0 + 1;
    let j1 = j0 + 1;
    let iw0 = apply_wrap(i0, t.width  as i32, ws) as u32;
    let iw1 = apply_wrap(i1, t.width  as i32, ws) as u32;
    let jw0 = apply_wrap(j0, t.height as i32, wt) as u32;
    let jw1 = apply_wrap(j1, t.height as i32, wt) as u32;
    let t00 = fetch_texel_impl(t, iw0, jw0);
    let t10 = fetch_texel_impl(t, iw1, jw0);
    let t11 = fetch_texel_impl(t, iw1, jw1);
    let t01 = fetch_texel_impl(t, iw0, jw1);
    let c = (component.max(0) as usize).min(3);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out[0] = t01[c]; // (0, 1)
    out[1] = t11[c]; // (1, 1)
    out[2] = t10[c]; // (1, 0)
    out[3] = t00[c]; // (0, 0)
}

/// Sample one layer of a `sampler2DArray` with an explicit
/// LOD.  Combines the Arc 29 `pick_tex_mip()` mip selection
/// with the Arc 30 array-layer selection.
///
/// # Safety
/// As for `atrium_tex_sample_2d_array`; LOD selects a mip
/// via `TexDesc.mip_descs[lod]`.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_2d_array_lod(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32, layer: f32, lod: f32,
    out_rgba: *mut f32,
) {
    let s = &*samp;
    let rgba = read_at_lod(&*tex, s, lod, |mip| {
        let layers = mip.depth.max(1);
        let l_idx = (layer.round() as i32)
            .clamp(0, (layers as i32) - 1) as u32;
        let slice_off = (l_idx as usize) * (mip.slice_bytes as usize);
        let mut t = *mip;
        t.data = mip.data.add(slice_off);
        sample_2d_impl(&t, s, u, v)
    });
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// Sample a `samplerCube` with an explicit LOD.  Picks the
/// mip via `TexDesc.mip_descs[lod]` and then proceeds with
/// the standard face selection / (u, v) remap.
///
/// # Safety
/// As for `atrium_tex_sample_cube`; LOD selects a mip via
/// `TexDesc.mip_descs[lod]`.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_cube_lod(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    x: f32, y: f32, z: f32, lod: f32,
    out_rgba: *mut f32,
) {
    let s = &*samp;
    let rgba = read_at_lod(&*tex, s, lod, |mip| {
        let ax = x.abs(); let ay = y.abs(); let az = z.abs();
        let (face, sc, tc, ma) = if ax >= ay && ax >= az {
            if x >= 0.0 { (0u32, -z, -y, ax) } else { (1u32, z, -y, ax) }
        } else if ay >= az {
            if y >= 0.0 { (2u32, x, z, ay) } else { (3u32, x, -z, ay) }
        } else if z >= 0.0 { (4u32, x, -y, az) } else { (5u32, -x, -y, az) };
        let inv_ma = if ma == 0.0 { 0.0 } else { 1.0 / ma };
        let u = 0.5 * (sc * inv_ma + 1.0);
        let v = 0.5 * (tc * inv_ma + 1.0);
        let slice_off = (face as usize) * (mip.slice_bytes as usize);
        let mut face_tex = *mip;
        face_tex.data = mip.data.add(slice_off);
        sample_2d_impl(&face_tex, s, u, v)
    });
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// Sample a `samplerCube` with a vec3 direction.  The
/// helper performs the standard cubemap face selection:
/// the major axis (largest `|component|`) names the face;
/// the other two components, divided by the major and
/// remapped to `[0, 1]`, become the (u, v) coords of that
/// face's 2D image.  Per-face data sits at
/// `tex.data + face * tex.slice_bytes` (i.e. `tex.depth`
/// should be 6 and `slice_bytes` should describe one face's
/// byte stride).
///
/// Face order matches GL_KHR_storage_cube_compatible /
/// Vulkan's array-of-faces convention:
///   0 = +X, 1 = -X, 2 = +Y, 3 = -Y, 4 = +Z, 5 = -Z.
///
/// # Safety
/// As for `atrium_tex_sample_2d`; additionally `tex.depth`
/// must be ≥ 6 and `tex.slice_bytes` the per-face stride.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_cube(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    x: f32, y: f32, z: f32,
    out_rgba: *mut f32,
) {
    let t_base = implicit_level(&*tex);
    let ax = x.abs();
    let ay = y.abs();
    let az = z.abs();
    // Pick major axis -> face index + (sc, tc, ma).  Tie-
    // breaking matches the Vulkan reference order.
    let (face, sc, tc, ma) = if ax >= ay && ax >= az {
        if x >= 0.0 { (0u32, -z, -y, ax) } // +X
        else        { (1u32,  z, -y, ax) } // -X
    } else if ay >= az {
        if y >= 0.0 { (2u32,  x,  z, ay) } // +Y
        else        { (3u32,  x, -z, ay) } // -Y
    } else if z >= 0.0 {
        (4u32,  x, -y, az)                 // +Z
    } else {
        (5u32, -x, -y, az)                 // -Z
    };
    // Avoid divide-by-zero on a (0, 0, 0) direction.
    let inv_ma = if ma == 0.0 { 0.0 } else { 1.0 / ma };
    let u = 0.5 * (sc * inv_ma + 1.0);
    let v = 0.5 * (tc * inv_ma + 1.0);
    let slice_off = (face as usize) * (t_base.slice_bytes as usize);
    let mut face_tex = *t_base;
    face_tex.data = t_base.data.add(slice_off);
    let s = &*samp;
    let rgba = sample_2d_impl(&face_tex, s, u, v);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// Sample one layer of a `sampler2DArray` (implicit LOD,
/// always mip 0).  The layer index is `round(layer)`,
/// clamped to `[0, tex.depth - 1]`.  Per-layer data sits at
/// `tex.data + layer * tex.slice_bytes`.
///
/// # Safety
/// As for `atrium_tex_sample_2d`; additionally `tex.depth`
/// must accurately count layers and `tex.slice_bytes` the
/// per-layer byte stride.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_2d_array(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32, layer: f32,
    out_rgba: *mut f32,
) {
    let t_base = implicit_level(&*tex);
    let layers = t_base.depth.max(1);
    let l_idx = (layer.round() as i32)
        .clamp(0, (layers as i32) - 1) as u32;
    let slice_off = (l_idx as usize) * (t_base.slice_bytes as usize);
    let mut t = *t_base;
    t.data = t_base.data.add(slice_off);
    let s = &*samp;
    let rgba = sample_2d_impl(&t, s, u, v);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// Sample a 2D image with explicit LOD.  `lod` is rounded
/// to the nearest integer mip level and the descriptor for
/// that mip is selected via `TexDesc.mip_descs[lod]`;
/// out-of-range `lod` falls back to the base descriptor.
/// Within the picked mip, sampling proceeds exactly as
/// [`atrium_tex_sample_2d`].
///
/// # Safety
/// As for `atrium_tex_sample_2d`.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_2d_lod(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32, lod: f32,
    out_rgba: *mut f32,
) {
    let s = &*samp;
    let rgba = read_at_lod(&*tex, s, lod, |t| sample_2d_impl(t, s, u, v));
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

// ── Safe Rust wrappers ────────────────────────────────────
//
// The `extern "C"` entry points above are what compiled
// shaders call (via the C ABI). Rust callers — including
// the atrium-spv-tests interpreter — get a safe entry that
// borrows the descriptors and `data` as slices, so consumers
// can stay `#![forbid(unsafe_code)]`.

/// Safe wrapper around [`atrium_tex_sample_2d`]. Borrows
/// `data`, `tex`, and `samp`; never inspects bytes past
/// `tex.height * tex.stride_bytes`.
pub fn sample_2d(
    data: &[u8],
    tex: &TexDesc,
    samp: &SamplerDesc,
    u: f32, v: f32,
) -> [f32; 4] {
    debug_assert!(data.len() >= (tex.height as usize) * (tex.stride_bytes as usize),
        "TexDesc dimensions overrun the data slice");
    let mut t = *tex;
    t.data = data.as_ptr();
    sample_2d_impl(&t, samp, u, v)
}

/// Safe wrapper around [`atrium_tex_fetch_2d`]. Caller is
/// responsible for `(x, y) ∈ [0, width) × [0, height)` —
/// out-of-range falls back to edge-clamp behaviour.
pub fn fetch_2d(
    data: &[u8],
    tex: &TexDesc,
    x: i32, y: i32, _lod: i32,
) -> [f32; 4] {
    debug_assert!(data.len() >= (tex.height as usize) * (tex.stride_bytes as usize),
        "TexDesc dimensions overrun the data slice");
    let mut t = *tex;
    t.data = data.as_ptr();
    fetch_texel_impl(&t, x as u32, y as u32)
}

// ── Storage-image read / write (compute) ──────────────────
//
// `OpImageRead` / `OpImageWrite` on an `image2D`.  No
// sampler, no filtering — the texel address is
// `data + y*stride_bytes + x*bytes_per_texel`.  Out-of-range
// coordinates are clamped to the edge (defensive: Vulkan
// leaves them undefined, but UB in a software path is worse).

/// Unpack one storage-image texel to RGBA32F.
fn image_read_impl(img: &ImageDesc, x: u32, y: u32) -> [f32; 4] {
    let fmt = storage_format_from_u32(img.format);
    let xc = x.min(img.width.saturating_sub(1));
    let yc = y.min(img.height.saturating_sub(1));
    let row_off = yc as usize * img.stride_bytes as usize;
    let bpt = fmt.bytes_per_texel() as usize;
    unsafe {
        let p = (img.data as *const u8).add(row_off + xc as usize * bpt);
        match fmt {
            StorageFormat::Rgba8Unorm => [
                u8_to_unorm(*p.add(0)), u8_to_unorm(*p.add(1)),
                u8_to_unorm(*p.add(2)), u8_to_unorm(*p.add(3)),
            ],
            StorageFormat::R32Float => {
                let r = f32::from_le_bytes([
                    *p.add(0), *p.add(1), *p.add(2), *p.add(3)]);
                [r, 0.0, 0.0, 1.0]
            }
            StorageFormat::Rgba32Float => {
                let mut out = [0.0f32; 4];
                for (k, o) in out.iter_mut().enumerate() {
                    let b = p.add(k * 4);
                    *o = f32::from_le_bytes([
                        *b.add(0), *b.add(1), *b.add(2), *b.add(3)]);
                }
                out
            }
            StorageFormat::R32Uint => {
                // Reinterpret the raw u32 bits as f32 so the
                // shader can recover the integer via OpBitcast.
                let u = u32::from_le_bytes([
                    *p.add(0), *p.add(1), *p.add(2), *p.add(3)]);
                [f32::from_bits(u), 0.0, 0.0, 1.0]
            }
            StorageFormat::Rgba16Float => {
                let p16 = p as *const u16;
                // SAFETY: `p` may point to a 1-byte aligned byte buffer (e.g., Vec<u8>); read unaligned u16 lanes.
                [
                    f16_to_f32(p16.add(0).read_unaligned()),
                    f16_to_f32(p16.add(1).read_unaligned()),
                    f16_to_f32(p16.add(2).read_unaligned()),
                    f16_to_f32(p16.add(3).read_unaligned()),
                ]
            }
        }
    }
}

/// Pack an RGBA32F texel into a storage image.
fn image_write_impl(img: &ImageDesc, x: u32, y: u32, rgba: [f32; 4]) {
    let fmt = storage_format_from_u32(img.format);
    let xc = x.min(img.width.saturating_sub(1));
    let yc = y.min(img.height.saturating_sub(1));
    let row_off = yc as usize * img.stride_bytes as usize;
    let bpt = fmt.bytes_per_texel() as usize;
    unsafe {
        let p = img.data.add(row_off + xc as usize * bpt);
        match fmt {
            StorageFormat::Rgba8Unorm => {
                for k in 0..4 {
                    *p.add(k) = unorm_to_u8(rgba[k]);
                }
            }
            StorageFormat::R32Float => {
                let b = rgba[0].to_le_bytes();
                for k in 0..4 { *p.add(k) = b[k]; }
            }
            StorageFormat::Rgba32Float => {
                for c in 0..4 {
                    let b = rgba[c].to_le_bytes();
                    for k in 0..4 { *p.add(c * 4 + k) = b[k]; }
                }
            }
            StorageFormat::R32Uint => {
                // rgba[0] is an f32 carrying the u32 bit
                // pattern (via OpBitcast on the shader side).
                let u = rgba[0].to_bits();
                let b = u.to_le_bytes();
                for k in 0..4 { *p.add(k) = b[k]; }
            }
            StorageFormat::Rgba16Float => {
                let p16 = p as *mut u16;
                for c in 0..4 {
                    // SAFETY: `p` may have byte alignment 1; write each f16 lane unaligned.
                    p16.add(c).write_unaligned(f32_to_f16(rgba[c]));
                }
            }
        }
    }
}

/// Round-to-nearest-even IEEE 754 single → half conversion.
/// Used by storage-image writes for `Rgba16Float`.  Handles
/// ±0, ±Inf, NaN; denormals flush to zero (matches the
/// sampler-side `f16_to_f32` inverse and the common GPU
/// mediump behaviour).  Out-of-f16-range finite values
/// saturate to ±Inf, which is the GLSL `packHalf2x16`
/// reference behaviour.
#[inline]
fn f32_to_f16(x: f32) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 31) & 0x1) as u16;
    let exp  = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x7FFFFF;
    if exp == 0xFF {
        // Inf / NaN.  NaN: produce any non-zero mantissa;
        // truncate to top 10 bits of the f32 mantissa.
        let m16 = (mant >> 13) as u16;
        let m16 = if mant != 0 && m16 == 0 { 0x200 } else { m16 };
        return (sign << 15) | (0x1F << 10) | m16;
    }
    // Real exponent (unbiased).
    let e = exp - 127;
    if e < -14 {
        // Underflow -> +/- 0 (denormals flushed).
        return sign << 15;
    }
    if e > 15 {
        // Overflow -> +/- Inf.
        return (sign << 15) | (0x1F << 10);
    }
    // Rebias to f16 (bias 15) and shift mantissa.
    let e16 = (e + 15) as u16;
    // Round-to-nearest-even on the dropped 13 bits.
    let half = 0x1000_u32;
    let mant_round = mant + half - ((mant >> 13) & 0x1);
    let mut m16 = (mant_round >> 13) as u16 & 0x3FF;
    // Mantissa carried into the exponent (e.g. 0x7FF -> +1
    // exp + 0x000 mantissa).  If we overflowed the exponent
    // by this carry, saturate to Inf.
    let mut e16 = e16;
    if (mant_round >> 23) & 0x1 != 0 {
        e16 += 1;
        m16 = 0;
        if e16 >= 0x1F {
            return (sign << 15) | (0x1F << 10);
        }
    }
    (sign << 15) | (e16 << 10) | m16
}

/// `OpImageRead`: read a texel from a storage image at
/// integer coords.  Writes RGBA32F into `out_rgba[0..4]`.
///
/// # Safety
/// * `img` must be valid; `img.data` must point at
///   `>= img.height * img.stride_bytes` readable bytes.
/// * `out_rgba` must point at `>= 16` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_read_2d(
    img: *const ImageDesc,
    x: i32, y: i32,
    out_rgba: *mut f32,
) {
    let rgba = image_read_impl(&*img, x as u32, y as u32);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// `OpImageWrite`: write a texel to a storage image at
/// integer coords.  `in_rgba[0..4]` is the RGBA32F value;
/// narrower formats drop the unused lanes.
///
/// # Safety
/// * `img` must be valid; `img.data` must point at
///   `>= img.height * img.stride_bytes` writable bytes.
/// * `in_rgba` must point at `>= 16` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_write_2d(
    img: *const ImageDesc,
    x: i32, y: i32,
    in_rgba: *const f32,
) {
    let src = std::slice::from_raw_parts(in_rgba, 4);
    let rgba = [src[0], src[1], src[2], src[3]];
    image_write_impl(&*img, x as u32, y as u32, rgba);
}

/// Unpack one image3D texel to RGBA32F.
fn image_read_impl_3d(
    img: &ImageDesc, x: u32, y: u32, z: u32,
) -> [f32; 4] {
    let zc = z.min(img.depth.saturating_sub(1));
    let slice_off = zc as usize * img.slice_bytes as usize;
    // Reuse the 2D impl by temporarily rebasing data to the
    // start of the chosen Z slice.
    let mut i = *img;
    unsafe { i.data = img.data.add(slice_off); }
    image_read_impl(&i, x, y)
}

/// Pack an RGBA32F texel into an image3D.
fn image_write_impl_3d(
    img: &ImageDesc, x: u32, y: u32, z: u32, rgba: [f32; 4],
) {
    let zc = z.min(img.depth.saturating_sub(1));
    let slice_off = zc as usize * img.slice_bytes as usize;
    let mut i = *img;
    unsafe { i.data = img.data.add(slice_off); }
    image_write_impl(&i, x, y, rgba);
}

/// `OpImageRead` on an `image3D`: read a texel from a 3D
/// storage image at integer (x, y, z).  Writes RGBA32F into
/// `out_rgba[0..4]`.
///
/// # Safety
/// As for [`atrium_img_read_2d`]; additionally
/// `img.slice_bytes` must be set and `img.data` must point
/// at `>= img.depth * img.slice_bytes` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_read_3d(
    img: *const ImageDesc,
    x: i32, y: i32, z: i32,
    out_rgba: *mut f32,
) {
    let rgba = image_read_impl_3d(
        &*img, x as u32, y as u32, z as u32);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// `OpImageWrite` on an `image3D`: write a texel at integer
/// (x, y, z).
///
/// # Safety
/// As for [`atrium_img_write_2d`]; additionally
/// `img.slice_bytes` must be set and `img.data` must point
/// at `>= img.depth * img.slice_bytes` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_write_3d(
    img: *const ImageDesc,
    x: i32, y: i32, z: i32,
    in_rgba: *const f32,
) {
    let src = std::slice::from_raw_parts(in_rgba, 4);
    let rgba = [src[0], src[1], src[2], src[3]];
    image_write_impl_3d(
        &*img, x as u32, y as u32, z as u32, rgba);
}

/// Resolve a `(base ImageDesc, lod)` pair to the descriptor
/// that actually holds the texel data for that mip level.
/// Falls back to the base descriptor when `lod` is out of
/// range (or `mip_descs` is null), keeping behaviour
/// well-defined for ill-formed bindings.
#[inline]
unsafe fn pick_mip<'a>(img: &'a ImageDesc, lod: i32) -> &'a ImageDesc {
    if lod <= 0 || img.mip_count <= 1 || img.mip_descs.is_null() {
        return img;
    }
    let l = lod as u32;
    if l >= img.mip_count {
        return img;
    }
    &*img.mip_descs.add(l as usize)
}

/// `OpImageRead` with `Image-Operands::Lod` on an `image2D`.
///
/// # Safety
/// As for [`atrium_img_read_2d`]; additionally, when `lod > 0`,
/// `img.mip_descs[lod]` must be a valid `ImageDesc` for the
/// chosen mip level.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_read_2d_lod(
    img: *const ImageDesc,
    x: i32, y: i32, lod: i32,
    out_rgba: *mut f32,
) {
    let m = pick_mip(&*img, lod);
    let rgba = image_read_impl(m, x as u32, y as u32);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// `OpImageWrite` with `Image-Operands::Lod` on an `image2D`.
///
/// # Safety
/// As for [`atrium_img_write_2d`]; additionally, when `lod > 0`,
/// the descriptor at `img.mip_descs[lod]` is mutated.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_write_2d_lod(
    img: *const ImageDesc,
    x: i32, y: i32, lod: i32,
    in_rgba: *const f32,
) {
    let m = pick_mip(&*img, lod);
    let src = std::slice::from_raw_parts(in_rgba, 4);
    let rgba = [src[0], src[1], src[2], src[3]];
    image_write_impl(m, x as u32, y as u32, rgba);
}

/// `OpImageRead` with `Image-Operands::Lod` on an `image3D`.
///
/// # Safety
/// As for [`atrium_img_read_3d`]; mip-level selection mirrors
/// the 2D Lod helper.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_read_3d_lod(
    img: *const ImageDesc,
    x: i32, y: i32, z: i32, lod: i32,
    out_rgba: *mut f32,
) {
    let m = pick_mip(&*img, lod);
    let rgba = image_read_impl_3d(m, x as u32, y as u32, z as u32);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&rgba);
}

/// `OpImageWrite` with `Image-Operands::Lod` on an `image3D`.
///
/// # Safety
/// As for [`atrium_img_write_3d`]; mip-level selection mirrors
/// the 2D Lod helper.
#[no_mangle]
pub unsafe extern "C" fn atrium_img_write_3d_lod(
    img: *const ImageDesc,
    x: i32, y: i32, z: i32, lod: i32,
    in_rgba: *const f32,
) {
    let m = pick_mip(&*img, lod);
    let src = std::slice::from_raw_parts(in_rgba, 4);
    let rgba = [src[0], src[1], src[2], src[3]];
    image_write_impl_3d(m, x as u32, y as u32, z as u32, rgba);
}

/// Safe wrapper around [`atrium_img_read_2d`].
pub fn image_read_2d(
    data: &[u8],
    img: &ImageDesc,
    x: i32, y: i32,
) -> [f32; 4] {
    debug_assert!(data.len() >= (img.height as usize) * (img.stride_bytes as usize),
        "ImageDesc dimensions overrun the data slice");
    let mut i = *img;
    i.data = data.as_ptr() as *mut u8;
    image_read_impl(&i, x as u32, y as u32)
}

/// Safe wrapper around [`atrium_img_write_2d`].
pub fn image_write_2d(
    data: &mut [u8],
    img: &ImageDesc,
    x: i32, y: i32,
    rgba: [f32; 4],
) {
    debug_assert!(data.len() >= (img.height as usize) * (img.stride_bytes as usize),
        "ImageDesc dimensions overrun the data slice");
    let mut i = *img;
    i.data = data.as_mut_ptr();
    image_write_impl(&i, x as u32, y as u32, rgba);
}

#[inline]
fn unorm_to_u8(f: f32) -> u8 {
    // Clamp to [0,1] then round-to-nearest.
    (f.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

// ── Implementation (safe Rust, called from the FFI wrappers) ──

fn sample_2d_impl(t: &TexDesc, s: &SamplerDesc, u: f32, v: f32) -> [f32; 4] {
    // The "implicit LOD" decision (mag vs min filter) needs
    // fragment derivatives. v1 doesn't expose them yet, so
    // we always pick mag_filter — the common case for the
    // 1:1-mapped pixel passes the renderer is built for.
    let filter = filter_from_u32(s.mag_filter);
    let wrap_s = wrap_from_u32(s.wrap_s);
    let wrap_t = wrap_from_u32(s.wrap_t);
    // Map normalised UV → texel space. Vulkan/SPIR-V
    // convention: `(0,0)` is the top-left of texel
    // `(0,0)`'s top-left corner, `(1,1)` the bottom-right
    // of the last texel — so sample centres sit at
    // `(i+0.5, j+0.5)` and the continuous coordinate is
    // `u*w - 0.5`.
    let x = u * t.width as f32 - 0.5;
    let y = v * t.height as f32 - 0.5;
    match filter {
        FilterMode::Nearest => {
            let xi = x.round() as i32;
            let yi = y.round() as i32;
            let (xi, yi) = (
                apply_wrap(xi, t.width as i32, wrap_s),
                apply_wrap(yi, t.height as i32, wrap_t),
            );
            fetch_texel_impl(t, xi as u32, yi as u32)
        }
        FilterMode::Linear => {
            // Bilinear: 4 texel taps + bilerp.
            let x0 = x.floor() as i32;
            let y0 = y.floor() as i32;
            let fx = x - x0 as f32;
            let fy = y - y0 as f32;
            let x1 = x0 + 1;
            let y1 = y0 + 1;
            let x0w = apply_wrap(x0, t.width as i32, wrap_s) as u32;
            let x1w = apply_wrap(x1, t.width as i32, wrap_s) as u32;
            let y0w = apply_wrap(y0, t.height as i32, wrap_t) as u32;
            let y1w = apply_wrap(y1, t.height as i32, wrap_t) as u32;
            let t00 = fetch_texel_impl(t, x0w, y0w);
            let t10 = fetch_texel_impl(t, x1w, y0w);
            let t01 = fetch_texel_impl(t, x0w, y1w);
            let t11 = fetch_texel_impl(t, x1w, y1w);
            let mut out = [0.0f32; 4];
            for k in 0..4 {
                let top = t00[k] * (1.0 - fx) + t10[k] * fx;
                let bot = t01[k] * (1.0 - fx) + t11[k] * fx;
                out[k] = top * (1.0 - fy) + bot * fy;
            }
            out
        }
    }
}

/// Evaluate one shadow depth-comparison tap.
///
/// `compare_enable == 0` keeps the legacy convention
/// (`texel <= dref → lit`) that the frontend used to
/// synthesise inline, so pre-compareOp shaders are
/// unchanged.  When enabled, applies Vulkan's
/// `Dref <compareOp> texel` rule.
#[inline]
fn shadow_tap(texel_r: f32, dref: f32, compare_enable: u32, compare_op: u32) -> f32 {
    let pass = if compare_enable == 0 {
        texel_r <= dref
    } else {
        match compare_op {
            0 => false,            // NEVER
            1 => dref <  texel_r,  // LESS
            2 => dref == texel_r,  // EQUAL
            3 => dref <= texel_r,  // LESS_OR_EQUAL
            4 => dref >  texel_r,  // GREATER
            5 => dref != texel_r,  // NOT_EQUAL
            6 => dref >= texel_r,  // GREATER_OR_EQUAL
            7 => true,             // ALWAYS
            _ => dref <= texel_r,
        }
    };
    if pass { 1.0 } else { 0.0 }
}

/// Depth-comparison ("shadow") sample.  Returns the pass
/// fraction in [0, 1]: a per-texel compare of the sampled
/// depth against `dref`, PCF-filtered when the sampler uses
/// `Linear` filtering (4-tap bilinear blend of the 0/1
/// comparison results), or a single tap for `Nearest`.
fn sample_2d_dref_impl(t: &TexDesc, s: &SamplerDesc, u: f32, v: f32, dref: f32) -> f32 {
    let filter = filter_from_u32(s.mag_filter);
    let wrap_s = wrap_from_u32(s.wrap_s);
    let wrap_t = wrap_from_u32(s.wrap_t);
    let x = u * t.width as f32 - 0.5;
    let y = v * t.height as f32 - 0.5;
    match filter {
        FilterMode::Nearest => {
            let xi = apply_wrap(x.round() as i32, t.width as i32, wrap_s) as u32;
            let yi = apply_wrap(y.round() as i32, t.height as i32, wrap_t) as u32;
            let texel = fetch_texel_impl(t, xi, yi)[0];
            shadow_tap(texel, dref, s.compare_enable, s.compare_op)
        }
        FilterMode::Linear => {
            // PCF: compare each of the 4 taps, then bilerp
            // the 0/1 results (percentage-closer filtering).
            let x0 = x.floor() as i32;
            let y0 = y.floor() as i32;
            let fx = x - x0 as f32;
            let fy = y - y0 as f32;
            let x0w = apply_wrap(x0, t.width as i32, wrap_s) as u32;
            let x1w = apply_wrap(x0 + 1, t.width as i32, wrap_s) as u32;
            let y0w = apply_wrap(y0, t.height as i32, wrap_t) as u32;
            let y1w = apply_wrap(y0 + 1, t.height as i32, wrap_t) as u32;
            let p00 = shadow_tap(fetch_texel_impl(t, x0w, y0w)[0], dref, s.compare_enable, s.compare_op);
            let p10 = shadow_tap(fetch_texel_impl(t, x1w, y0w)[0], dref, s.compare_enable, s.compare_op);
            let p01 = shadow_tap(fetch_texel_impl(t, x0w, y1w)[0], dref, s.compare_enable, s.compare_op);
            let p11 = shadow_tap(fetch_texel_impl(t, x1w, y1w)[0], dref, s.compare_enable, s.compare_op);
            let top = p00 * (1.0 - fx) + p10 * fx;
            let bot = p01 * (1.0 - fx) + p11 * fx;
            top * (1.0 - fy) + bot * fy
        }
    }
}

/// `atrium_tex_sample_2d_dref` — depth-comparison sample
/// entry point (helper-table slot #8).  Writes the pass
/// fraction to `out_rgba[0]` (and replicates to .yzw so a
/// shader that reads the result as a vec4 sees a uniform
/// value); the frontend's `ImageSampleDref` result type is
/// f32 so backends read lane 0.
///
/// # Safety
/// As for `atrium_tex_sample_2d`.
#[no_mangle]
pub unsafe extern "C" fn atrium_tex_sample_2d_dref(
    tex: *const TexDesc,
    samp: *const SamplerDesc,
    u: f32, v: f32, dref: f32,
    out_rgba: *mut f32,
) {
    let frac = sample_2d_dref_impl(implicit_level(&*tex), &*samp, u, v, dref);
    let out = std::slice::from_raw_parts_mut(out_rgba, 4);
    out.copy_from_slice(&[frac, frac, frac, frac]);
}

fn fetch_texel_impl(t: &TexDesc, x: u32, y: u32) -> [f32; 4] {
    if t.data.is_null() {
        return [0.0; 4];
    }
    let Some((xc, _yc, row_off)) = checked_texel_coords(x, y, t.width, t.height, t.stride_bytes) else {
        return [0.0; 4];
    };
    let fmt = format_from_u32(t.format);
    unsafe {
        let row_ptr = t.data.add(row_off);
        match fmt {
            TexFormat::Rgba8Unorm => {
                let px_ptr = row_ptr.add(xc as usize * 4);
                [
                    u8_to_unorm(*px_ptr.add(0)),
                    u8_to_unorm(*px_ptr.add(1)),
                    u8_to_unorm(*px_ptr.add(2)),
                    u8_to_unorm(*px_ptr.add(3)),
                ]
            }
            TexFormat::Bgra8Unorm => {
                let px_ptr = row_ptr.add(xc as usize * 4);
                [
                    u8_to_unorm(*px_ptr.add(2)), // R from byte 2
                    u8_to_unorm(*px_ptr.add(1)), // G
                    u8_to_unorm(*px_ptr.add(0)), // B from byte 0
                    u8_to_unorm(*px_ptr.add(3)), // A
                ]
            }
            TexFormat::R8Unorm => {
                let r = u8_to_unorm(*row_ptr.add(xc as usize));
                [r, 0.0, 0.0, 1.0]
            }
            TexFormat::R32Float => {
                let px_ptr = row_ptr.add(xc as usize * 4) as *const f32;
                [px_ptr.read_unaligned(), 0.0, 0.0, 1.0]
            }
            TexFormat::Rgba32Float => {
                let px_ptr = row_ptr.add(xc as usize * 16) as *const f32;
                [
                    px_ptr.add(0).read_unaligned(),
                    px_ptr.add(1).read_unaligned(),
                    px_ptr.add(2).read_unaligned(),
                    px_ptr.add(3).read_unaligned(),
                ]
            }
            TexFormat::Rg8Unorm => {
                let px_ptr = row_ptr.add(xc as usize * 2);
                [
                    u8_to_unorm(*px_ptr.add(0)),
                    u8_to_unorm(*px_ptr.add(1)),
                    0.0, 1.0,
                ]
            }
            TexFormat::Rgba16Float => {
                let px_ptr = row_ptr.add(xc as usize * 8) as *const u16;
                [
                    f16_to_f32(px_ptr.add(0).read_unaligned()),
                    f16_to_f32(px_ptr.add(1).read_unaligned()),
                    f16_to_f32(px_ptr.add(2).read_unaligned()),
                    f16_to_f32(px_ptr.add(3).read_unaligned()),
                ]
            }
            TexFormat::Rgba8Srgb => {
                let px_ptr = row_ptr.add(xc as usize * 4);
                [
                    srgb_to_linear(*px_ptr.add(0)),
                    srgb_to_linear(*px_ptr.add(1)),
                    srgb_to_linear(*px_ptr.add(2)),
                    u8_to_unorm(*px_ptr.add(3)),  // A stays linear.
                ]
            }
            TexFormat::Bgra8Srgb => {
                let px_ptr = row_ptr.add(xc as usize * 4);
                [
                    srgb_to_linear(*px_ptr.add(2)), // R from byte 2
                    srgb_to_linear(*px_ptr.add(1)), // G
                    srgb_to_linear(*px_ptr.add(0)), // B from byte 0
                    u8_to_unorm(*px_ptr.add(3)),    // A linear
                ]
            }
            TexFormat::R16Float => {
                let px_ptr = row_ptr.add(xc as usize * 2) as *const u16;
                [f16_to_f32(px_ptr.read_unaligned()), 0.0, 0.0, 1.0]
            }
            TexFormat::Rg16Float => {
                let px_ptr = row_ptr.add(xc as usize * 4) as *const u16;
                [
                    f16_to_f32(px_ptr.add(0).read_unaligned()),
                    f16_to_f32(px_ptr.add(1).read_unaligned()),
                    0.0, 1.0,
                ]
            }
            TexFormat::R16Unorm => {
                let px_ptr = row_ptr.add(xc as usize * 2) as *const u16;
                [(px_ptr.read_unaligned() as f32) / 65535.0, 0.0, 0.0, 1.0]
            }
        }
    }
}

/// Convert a sRGB-encoded u8 (perceptual gamma 2.4) to a
/// linear f32 in [0, 1].  Standard sRGB transfer function:
///   c_lin = c / 12.92                       if c <= 0.04045
///         = ((c + 0.055) / 1.055) ^ 2.4    otherwise
/// where `c` is the unorm value (byte / 255).  No table —
/// the 256-entry LUT would be a perf win in tight loops but
/// the inline form keeps the code path branch-light and the
/// shader compiler's vectoriser still has room to work.
#[inline]
fn srgb_to_linear(b: u8) -> f32 {
    let c = b as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// IEEE 754 half-precision (1+5+10) to single-precision
/// (1+8+23) conversion via straight bit-shifting.  Normal
/// values: sign preserved, exponent rebiased (15 → 127, so
/// add 112), mantissa left-shifted by 13.  Special cases:
///   * Exp == 0 (zero/denormal) -> ±0.  (Denormals get
///     flushed to zero; matches the common GPU mediump
///     behaviour and is acceptable for HDR sampling
///     purposes.)
///   * Exp == 31 (Inf/NaN) -> propagate to f32 Inf/NaN with
///     mantissa preserved.
#[inline]
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) & 0x1;
    let exp  = ((h >> 10) as u32) & 0x1F;
    let mant = (h as u32) & 0x3FF;
    let bits = if exp == 0 {
        sign << 31
    } else if exp == 31 {
        (sign << 31) | (0xFF << 23) | (mant << 13)
    } else {
        (sign << 31) | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

#[inline] fn u8_to_unorm(b: u8) -> f32 { b as f32 / 255.0 }

#[inline]
fn apply_wrap(c: i32, n: i32, mode: WrapMode) -> i32 {
    if n <= 0 {
        return 0;
    }
    match mode {
        WrapMode::ClampToEdge => c.clamp(0, n - 1),
        WrapMode::Repeat => (c as i64).rem_euclid(n as i64) as i32,
        WrapMode::Mirror => {
            // Triangle wave with period 2n, evaluated in i64 so 2*n never overflows i32.
            let period = 2i64 * (n as i64);
            let m = (c as i64).rem_euclid(period);
            if m < n as i64 {
                m as i32
            } else {
                (period - 1 - m) as i32
            }
        }
    }
}

#[inline]
fn format_from_u32(v: u32) -> TexFormat {
    match v {
        0 => TexFormat::Rgba8Unorm,
        1 => TexFormat::Bgra8Unorm,
        2 => TexFormat::R8Unorm,
        3 => TexFormat::R32Float,
        4 => TexFormat::Rgba32Float,
        5 => TexFormat::Rg8Unorm,
        6 => TexFormat::Rgba16Float,
        7 => TexFormat::Rgba8Srgb,
        8 => TexFormat::Bgra8Srgb,
        9 => TexFormat::R16Float,
        10 => TexFormat::Rg16Float,
        11 => TexFormat::R16Unorm,
        // Defensive — a malformed descriptor falls back
        // to a recognisable garbage value rather than UB.
        _ => TexFormat::Rgba8Unorm,
    }
}

#[inline]
fn filter_from_u32(v: u32) -> FilterMode {
    if v == 1 { FilterMode::Linear } else { FilterMode::Nearest }
}

#[inline]
fn wrap_from_u32(v: u32) -> WrapMode {
    match v {
        1 => WrapMode::Repeat,
        2 => WrapMode::Mirror,
        _ => WrapMode::ClampToEdge,
    }
}

// ── Tests ─────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 2×2 checkerboard, RGBA8 unorm: red, green / blue, white.
    fn checker() -> (Vec<u8>, TexDesc) {
        // Row-major, 4 bytes per pixel, stride = 2*4 = 8.
        let pixels: Vec<u8> = vec![
            255,   0,   0, 255,   // (0,0) red
              0, 255,   0, 255,   // (1,0) green
              0,   0, 255, 255,   // (0,1) blue
            255, 255, 255, 255,   // (1,1) white
        ];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 2, height: 2, stride_bytes: 8,
            format: TexFormat::Rgba8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        (pixels, desc)
    }

    #[test]
    fn fetch_corners() {
        let (_pixels, desc) = checker();
        // 0,0 → red
        let p = fetch_texel_impl(&desc, 0, 0);
        assert!((p[0] - 1.0).abs() < 1e-6 && p[1] == 0.0 && p[2] == 0.0);
        // 1,1 → white
        let p = fetch_texel_impl(&desc, 1, 1);
        for k in 0..4 { assert!((p[k] - 1.0).abs() < 1e-6); }
    }

    #[test]
    fn nearest_sample_at_centre_is_exact_texel() {
        let (_pixels, desc) = checker();
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Nearest as u32,
            min_filter: FilterMode::Nearest as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        // Centre of texel (0,0) sits at u=0.25, v=0.25
        // (texel size 0.5 in normalised coords on a 2x2).
        let p = sample_2d_impl(&desc, &samp, 0.25, 0.25);
        assert!((p[0] - 1.0).abs() < 1e-6); // red
        // Centre of (1,1) at u=0.75, v=0.75 → white.
        let p = sample_2d_impl(&desc, &samp, 0.75, 0.75);
        for k in 0..4 { assert!((p[k] - 1.0).abs() < 1e-6); }
    }

    #[test]
    fn bilinear_at_geometric_centre_averages_four() {
        let (_pixels, desc) = checker();
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Linear as u32,
            min_filter: FilterMode::Linear as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        // u=v=0.5 lands exactly at the four-texel meeting
        // point: x = 0.5*2 - 0.5 = 0.5 → fx=0.5, x0=0,x1=1.
        // Same for y. Output should be the equal-weight
        // average of (red, green, blue, white).
        let p = sample_2d_impl(&desc, &samp, 0.5, 0.5);
        // avg R = (1+0+0+1)/4 = 0.5; G = (0+1+0+1)/4 = 0.5;
        // B = (0+0+1+1)/4 = 0.5; A = 1.
        for k in 0..3 { assert!((p[k] - 0.5).abs() < 1e-6,
            "lane {k}: got {}", p[k]); }
        assert!((p[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn bgra_decodes_swapped() {
        // Same pixels as `checker` but the descriptor says
        // BGRA — fetch should swap R/B.
        let pixels: Vec<u8> = vec![
            255,   0,   0, 255,   // (0,0): BGRA → R from byte2=0, B from byte0=255 → blue
              0, 255,   0, 255,
              0,   0, 255, 255,   // (0,1): BGRA → R=255, B=0 → red
            255, 255, 255, 255,
        ];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 2, height: 2, stride_bytes: 8,
            format: TexFormat::Bgra8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p0 = fetch_texel_impl(&desc, 0, 0);
        assert!(p0[0] == 0.0 && p0[2] == 1.0, "BGRA swap (0,0): {p0:?}");
        let p2 = fetch_texel_impl(&desc, 0, 1);
        assert!((p2[0] - 1.0).abs() < 1e-6 && p2[2] == 0.0,
                "BGRA swap (0,1): {p2:?}");
    }

    #[test]
    fn wrap_repeat() {
        // c=-1 with n=4, repeat → 3.
        assert_eq!(apply_wrap(-1, 4, WrapMode::Repeat), 3);
        // c=5 with n=4, repeat → 1.
        assert_eq!(apply_wrap(5, 4, WrapMode::Repeat), 1);
    }

    #[test]
    fn wrap_clamp() {
        assert_eq!(apply_wrap(-3, 4, WrapMode::ClampToEdge), 0);
        assert_eq!(apply_wrap(99, 4, WrapMode::ClampToEdge), 3);
    }

    #[test]
    fn wrap_mirror() {
        // n=4: indices flow 0,1,2,3,3,2,1,0,0,1,2,3,...
        // for c = 0..8 (one full mirror period).
        let n = 4;
        let expected = [0, 1, 2, 3, 3, 2, 1, 0];
        for (c, &e) in expected.iter().enumerate() {
            assert_eq!(apply_wrap(c as i32, n, WrapMode::Mirror), e,
                       "c={c}");
        }
        // And negative side: c=-1 → 0, c=-4 → 3, c=-5 → 3.
        assert_eq!(apply_wrap(-1, n, WrapMode::Mirror), 0);
        assert_eq!(apply_wrap(-4, n, WrapMode::Mirror), 3);

        // Arc 120: pin Mirror's behaviour multiple periods back.
        // The implementation does ((c % p) + p) % p with p=2n,
        // which only "works" because Rust's % is truncated --
        // a future Euclidean-rewrite needs to keep the right
        // sign convention.  Spot-check one and two full periods
        // back: c=-8 and c=-16 must alias to c=0 (period-2n).
        assert_eq!(apply_wrap(-8,  n, WrapMode::Mirror), 0,
            "c=-period must alias to c=0");
        assert_eq!(apply_wrap(-9,  n, WrapMode::Mirror), 0,
            "c=-period-1 must alias to c=-1 -> 0");
        assert_eq!(apply_wrap(-16, n, WrapMode::Mirror), 0,
            "c=-2*period must still alias to c=0");

        // Repeat at multi-period extremes -- same risk.
        assert_eq!(apply_wrap(-8,  n, WrapMode::Repeat), 0);
        assert_eq!(apply_wrap(-9,  n, WrapMode::Repeat), 3);
        assert_eq!(apply_wrap(-12, n, WrapMode::Repeat), 0);
    }

    #[test]
    fn gather_2d_returns_2x2_footprint() {
        // 2x2 RGBA8 image:
        //   (0, 0) red   (1, 0) green
        //   (0, 1) blue  (1, 1) white
        // textureGather centred at u=v=0.5 with the standard
        // GLSL ordering: { (0,1), (1,1), (1,0), (0,0) }.
        // Component 0 (R) -> { 0, 1, 0, 1 }
        // Component 1 (G) -> { 0, 1, 1, 0 }
        // Component 2 (B) -> { 1, 1, 0, 0 }
        let pixels: Vec<u8> = vec![
            255,   0,   0, 255,   // (0, 0) red
              0, 255,   0, 255,   // (1, 0) green
              0,   0, 255, 255,   // (0, 1) blue
            255, 255, 255, 255,   // (1, 1) white
        ];
        let tex = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 2, height: 2, stride_bytes: 8,
            format: TexFormat::Rgba8Unorm as u32,
            mip_count: 0, mip_descs: std::ptr::null(),
            depth: 1, slice_bytes: 0,
        };
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Nearest as u32,
            min_filter: FilterMode::Nearest as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let cases: &[(i32, [f32; 4])] = &[
            (0, [0.0, 1.0, 0.0, 1.0]),  // R
            (1, [0.0, 1.0, 1.0, 0.0]),  // G
            (2, [1.0, 1.0, 0.0, 0.0]),  // B
            (3, [1.0, 1.0, 1.0, 1.0]),  // A
        ];
        for &(component, want) in cases {
            let mut got = [0.0f32; 4];
            unsafe {
                atrium_tex_gather_2d(
                    &tex as *const _, &samp as *const _,
                    0.5, 0.5, component, got.as_mut_ptr());
            }
            assert_eq!(got, want,
                "gather component {component}: got {got:?}, want {want:?}");
        }
    }

    #[test]
    fn sample_cube_picks_right_face() {
        // 6 distinct 1x1 RGBA8 faces packed contiguously
        // (slice_bytes = 4 each):
        //   face 0 (+X) = red,   face 1 (-X) = green
        //   face 2 (+Y) = blue,  face 3 (-Y) = yellow
        //   face 4 (+Z) = cyan,  face 5 (-Z) = magenta
        let face_pixels: Vec<u8> = vec![
            255,   0,   0, 255,   // +X red
              0, 255,   0, 255,   // -X green
              0,   0, 255, 255,   // +Y blue
            255, 255,   0, 255,   // -Y yellow
              0, 255, 255, 255,   // +Z cyan
            255,   0, 255, 255,   // -Z magenta
        ];
        let tex = TexDesc {
            implicit_lod: 0.0,
            data: face_pixels.as_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32,
            mip_count: 0, mip_descs: std::ptr::null(),
            depth: 6, slice_bytes: 4,
        };
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Nearest as u32,
            min_filter: FilterMode::Nearest as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        // Direction vectors pointing along each principal axis.
        let cases: &[([f32; 3], [f32; 4])] = &[
            ([ 1.0,  0.0,  0.0], [1.0, 0.0, 0.0, 1.0]), // +X -> red
            ([-1.0,  0.0,  0.0], [0.0, 1.0, 0.0, 1.0]), // -X -> green
            ([ 0.0,  1.0,  0.0], [0.0, 0.0, 1.0, 1.0]), // +Y -> blue
            ([ 0.0, -1.0,  0.0], [1.0, 1.0, 0.0, 1.0]), // -Y -> yellow
            ([ 0.0,  0.0,  1.0], [0.0, 1.0, 1.0, 1.0]), // +Z -> cyan
            ([ 0.0,  0.0, -1.0], [1.0, 0.0, 1.0, 1.0]), // -Z -> magenta
        ];
        for &(dir, want) in cases {
            let mut got = [0.0f32; 4];
            unsafe {
                atrium_tex_sample_cube(
                    &tex as *const _, &samp as *const _,
                    dir[0], dir[1], dir[2], got.as_mut_ptr());
            }
            assert_eq!(got, want,
                "cube dir {dir:?}: got {got:?}, want {want:?}");
        }
    }

    #[test]
    fn sample_2d_lod_indirects_through_mip_descs() {
        // Two distinct 1×1 RGBA8 mip levels: mip 0 = red,
        // mip 1 = blue.  Build a base TexDesc with mip_count
        // = 2 + mip_descs pointing at the per-mip array, then
        // call atrium_tex_sample_2d_lod at LOD=0 and LOD=1
        // and assert the right mip is selected.
        let mip0_pixels: Vec<u8> = vec![255, 0, 0, 255];
        let mip1_pixels: Vec<u8> = vec![0, 0, 255, 255];
        let mip_array: Vec<TexDesc> = vec![
            TexDesc {
                implicit_lod: 0.0,
                data: mip0_pixels.as_ptr(),
                width: 1, height: 1, stride_bytes: 4,
                format: TexFormat::Rgba8Unorm as u32,
                depth: 1, slice_bytes: 0,
                mip_count: 0, mip_descs: std::ptr::null(),
            },
            TexDesc {
                implicit_lod: 0.0,
                data: mip1_pixels.as_ptr(),
                width: 1, height: 1, stride_bytes: 4,
                format: TexFormat::Rgba8Unorm as u32,
                depth: 1, slice_bytes: 0,
                mip_count: 0, mip_descs: std::ptr::null(),
            },
        ];
        let base = TexDesc {
            implicit_lod: 0.0,
            data: mip0_pixels.as_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 2,
            mip_descs: mip_array.as_ptr(),
        };
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Nearest as u32,
            min_filter: FilterMode::Nearest as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let mut out_mip0 = [0.0f32; 4];
        let mut out_mip1 = [0.0f32; 4];
        unsafe {
            atrium_tex_sample_2d_lod(
                &base as *const _, &samp as *const _,
                0.5, 0.5, 0.0, out_mip0.as_mut_ptr());
            atrium_tex_sample_2d_lod(
                &base as *const _, &samp as *const _,
                0.5, 0.5, 1.0, out_mip1.as_mut_ptr());
        }
        assert_eq!(out_mip0, [1.0, 0.0, 0.0, 1.0], "LOD 0 -> red");
        assert_eq!(out_mip1, [0.0, 0.0, 1.0, 1.0], "LOD 1 -> blue");
        // LOD out of range falls back to base.
        let mut out_oob = [0.0f32; 4];
        unsafe {
            atrium_tex_sample_2d_lod(
                &base as *const _, &samp as *const _,
                0.5, 0.5, 5.0, out_oob.as_mut_ptr());
        }
        assert_eq!(out_oob, [0.0, 0.0, 1.0, 1.0],
            "a LOD past the last level reads the last level (blue)");
        // LINEAR between levels blends the two by the LOD's fraction;
        // NEAREST takes the nearer, and both stop at the last level.
        let blended = SamplerDesc { mip_linear: 1, ..samp };
        for (lod, nearest, linear) in [
            (0.25, [1.0, 0.0, 0.0, 1.0], [0.75, 0.0, 0.25, 1.0]),
            (0.5, [1.0, 0.0, 0.0, 1.0], [0.5, 0.0, 0.5, 1.0]),
            (0.75, [0.0, 0.0, 1.0, 1.0], [0.25, 0.0, 0.75, 1.0]),
            (-1.0, [1.0, 0.0, 0.0, 1.0], [1.0, 0.0, 0.0, 1.0]),
            (7.5, [0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0, 1.0]),
        ] {
            let (mut n, mut l) = ([0.0f32; 4], [0.0f32; 4]);
            unsafe {
                atrium_tex_sample_2d_lod(&base, &samp, 0.5, 0.5, lod, n.as_mut_ptr());
                atrium_tex_sample_2d_lod(&base, &blended, 0.5, 0.5, lod, l.as_mut_ptr());
            }
            assert_eq!(n, nearest, "NEAREST at LOD {lod}");
            assert_eq!(l, linear, "LINEAR at LOD {lod}");
        }
        // The sampler clamps the LOD first, as Vulkan does: max_lod 0
        // pins an explicit LOD 1 to level 0.
        let pinned = SamplerDesc { max_lod: 0.0, ..samp };
        let mut out_pinned = [0.0f32; 4];
        unsafe {
            atrium_tex_sample_2d_lod(
                &base as *const _, &pinned as *const _,
                0.5, 0.5, 1.0, out_pinned.as_mut_ptr());
        }
        assert_eq!(out_pinned, [1.0, 0.0, 0.0, 1.0], "max_lod 0 -> level 0 (red)");
        let floored = SamplerDesc { min_lod: 1.0, ..samp };
        let mut out_floored = [0.0f32; 4];
        unsafe {
            atrium_tex_sample_2d_lod(
                &base as *const _, &floored as *const _,
                0.5, 0.5, 0.0, out_floored.as_mut_ptr());
        }
        assert_eq!(out_floored, [0.0, 0.0, 1.0, 1.0], "min_lod 1 -> level 1 (blue)");
        // A NaN on either side, or an inverted range, must not panic in
        // an extern "C" helper: level 0.
        for (lo, hi) in [(f32::NAN, 1000.0), (0.0, f32::NAN), (f32::NAN, f32::NAN), (2.0, 1.0)] {
            let odd = SamplerDesc { min_lod: lo, max_lod: hi, ..samp };
            let mut o = [0.0f32; 4];
            unsafe {
                atrium_tex_sample_2d_lod(&base as *const _, &odd as *const _, 0.5, 0.5, 1.0, o.as_mut_ptr());
            }
            assert_eq!(o, [1.0, 0.0, 0.0, 1.0], "min {lo} max {hi} -> level 0");
        }
        assert_eq!(clamp_lod(&samp, f32::NAN), 0.0);
    }

    #[test]
    fn descriptor_table_layout_round_trips() {
        // Two slots: binding 0 → (tex_a, samp_a), binding 1
        // → (tex_b, samp_b). After writing, decode each
        // 8-byte field as a u64 and verify it matches the
        // original pointer's `as usize` value.
        let (pixels, mut tex_a) = checker();
        // Suppress unused warnings — we hand `pixels` alive
        // through the borrow on tex_a.data.
        let _ = &pixels;
        let mut tex_b = tex_a;
        tex_b.width = 99; // make the descriptors distinguishable
        let samp_a = SamplerDesc {
            mip_linear: 0,
            mag_filter: FilterMode::Nearest as u32,
            min_filter: FilterMode::Nearest as u32,
            wrap_s: WrapMode::ClampToEdge as u32,
            wrap_t: WrapMode::ClampToEdge as u32,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let mut samp_b = samp_a;
        samp_b.mag_filter = FilterMode::Linear as u32;

        // Mutate-then-take-pointer so the addresses are
        // stable for the rest of the test.
        let tex_a_ptr  = &tex_a  as *const TexDesc;
        let tex_b_ptr  = &tex_b  as *const TexDesc;
        let samp_a_ptr = &samp_a as *const SamplerDesc;
        let samp_b_ptr = &samp_b as *const SamplerDesc;
        // `tex_a` / `samp_*` aren't actually mutated past
        // this point — silence the `mut` lint.
        let _ = &mut tex_a;

        let mut buf = descriptor_table_buffer(2);
        assert_eq!(buf.len(), UNIFORMS_DESC_BASE + 2 * DESC_SLOT_BYTES);
        unsafe {
            write_helper_pointers(&mut buf,
                atrium_tex_sample_2d, atrium_tex_fetch_2d,
                atrium_tex_sample_2d_lod,
                atrium_tex_sample_2d_array,
                atrium_tex_sample_cube,
                atrium_tex_gather_2d,
                atrium_tex_sample_2d_array_lod,
                atrium_tex_sample_cube_lod,
                atrium_tex_sample_2d_dref,
                atrium_deriv);
            write_descriptor_slot(&mut buf, 0, tex_a_ptr, samp_a_ptr);
            write_descriptor_slot(&mut buf, 1, tex_b_ptr, samp_b_ptr);
        }

        let read_u64 = |off: usize| u64::from_le_bytes(
            buf[off..off + 8].try_into().unwrap());
        // Helper header.
        assert_eq!(read_u64(0), atrium_tex_sample_2d as usize as u64);
        assert_eq!(read_u64(8), atrium_tex_fetch_2d  as usize as u64);
        // Descriptor slot 0 (binding 0).
        assert_eq!(read_u64(UNIFORMS_DESC_BASE),     tex_a_ptr  as usize as u64);
        assert_eq!(read_u64(UNIFORMS_DESC_BASE + 8), samp_a_ptr as usize as u64);
        // Descriptor slot 1 (binding 1).
        assert_eq!(read_u64(UNIFORMS_DESC_BASE + 16),
            tex_b_ptr  as usize as u64);
        assert_eq!(read_u64(UNIFORMS_DESC_BASE + 24),
            samp_b_ptr as usize as u64);
    }

    #[test]
    fn r8_replicates_to_red_alpha_one() {
        let pixels: Vec<u8> = vec![128, 200, 50, 255];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 4, height: 1, stride_bytes: 4,
            format: TexFormat::R8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 1, 0);
        assert!((p[0] - 200.0 / 255.0).abs() < 1e-6);
        assert!(p[1] == 0.0 && p[2] == 0.0);
        assert!((p[3] - 1.0).abs() < 1e-6);
    }

    /// Arc 66: R32Float sampling reads the f32 into the R lane;
    /// G/B = 0, A = 1.  HDR-friendly (no clamp to [0, 1]).
    #[test]
    fn r32float_loads_into_red() {
        let pixels: Vec<f32> = vec![-2.5, 3.14, 1.0e6, -0.0];
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 4)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 4, height: 1, stride_bytes: 16,
            format: TexFormat::R32Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p2 = fetch_texel_impl(&desc, 2, 0);
        assert_eq!(p2[0], 1.0e6);  // exact, no clamping.
        assert_eq!(p2[1], 0.0);
        assert_eq!(p2[2], 0.0);
        assert_eq!(p2[3], 1.0);
        let p0 = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p0[0], -2.5);   // negatives preserved.
    }

    /// Arc 67: Rg8Unorm sampling — 2 bytes/texel, R + G
    /// channels decoded; B=0, A=1.
    #[test]
    fn rg8unorm_two_channel_load() {
        // 2×1 image; texel (0,0) = (128, 64), (1,0) = (255, 0).
        let pixels: Vec<u8> = vec![128, 64, 255, 0];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 2, height: 1, stride_bytes: 4,
            format: TexFormat::Rg8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p0 = fetch_texel_impl(&desc, 0, 0);
        assert!((p0[0] - 128.0 / 255.0).abs() < 1e-6);
        assert!((p0[1] -  64.0 / 255.0).abs() < 1e-6);
        assert_eq!(p0[2], 0.0);
        assert_eq!(p0[3], 1.0);
        let p1 = fetch_texel_impl(&desc, 1, 0);
        assert!((p1[0] - 1.0).abs() < 1e-6);
        assert_eq!(p1[1], 0.0);
    }

    /// Arc 67: Rgba16Float sampling — round-trip f16 values
    /// chosen so each one has a finite f32 exact equivalent.
    #[test]
    fn rgba16float_decodes_to_f32() {
        // f16 bit patterns:
        //   0.0  -> 0x0000
        //   1.0  -> 0x3C00 (sign=0, exp=15, mant=0)
        //  -1.0  -> 0xBC00
        //   2.0  -> 0x4000
        let pixels: Vec<u16> = vec![0x0000, 0x3C00, 0xBC00, 0x4000];
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 2)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 1, height: 1, stride_bytes: 8,
            format: TexFormat::Rgba16Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p[0],  0.0);
        assert_eq!(p[1],  1.0);
        assert_eq!(p[2], -1.0);
        assert_eq!(p[3],  2.0);
    }

    /// Arc 68: sRGB sampling applies the de-gamma curve to
    /// R/G/B and keeps A linear.
    #[test]
    fn rgba8srgb_degammas_rgb_not_alpha() {
        // 1×1 texel with R=G=B=128 (mid-grey in sRGB), A=200.
        let pixels: Vec<u8> = vec![128, 128, 128, 200];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Srgb as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 0, 0);
        // sRGB 128/255 ≈ 0.5019 -> linear ≈ 0.21586.  Spec
        // tolerance is 1e-4 (the curve isn't a closed-form
        // exact match, but ±1e-4 catches the difference
        // between linear and de-gammaed).
        assert!((p[0] - 0.21586).abs() < 1e-4,
            "R sRGB->linear: got {} want ~0.21586", p[0]);
        assert!((p[1] - 0.21586).abs() < 1e-4);
        assert!((p[2] - 0.21586).abs() < 1e-4);
        // Alpha is *not* de-gammaed: 200/255 ≈ 0.7843.
        assert!((p[3] - 200.0 / 255.0).abs() < 1e-6,
            "A should stay linear: got {}", p[3]);
    }

    /// Arc 68: Bgra8Srgb swizzles the same way Bgra8Unorm does
    /// but applies the sRGB curve to the colour channels.
    #[test]
    fn bgra8srgb_swizzle_and_degamma() {
        // BGRA = (10, 128, 200, 255).  R should come from byte
        // 2 (200, de-gammaed); B from byte 0 (10, de-gammaed
        // -- 10/255 ≈ 0.0392 < 0.04045 boundary, so uses the
        // linear part of the curve).
        let pixels: Vec<u8> = vec![10, 128, 200, 255];
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: pixels.as_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Bgra8Srgb as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 0, 0);
        // R = de-gamma(200): ((200/255+0.055)/1.055)^2.4 ≈ 0.5775.
        assert!((p[0] - 0.5775).abs() < 1e-3,
            "R de-gamma(200/255): got {} want ~0.5775", p[0]);
        // G = de-gamma(128) ≈ 0.21586 (same as previous test).
        assert!((p[1] - 0.21586).abs() < 1e-4);
        // B = de-gamma(10/255) -- linear part: 0.0392 / 12.92.
        assert!((p[2] - (10.0/255.0)/12.92).abs() < 1e-6,
            "B linear-part: got {} want {}", p[2], (10.0/255.0)/12.92);
        assert!((p[3] - 1.0).abs() < 1e-6);
    }

    /// Arc 69: R16Float / Rg16Float -- single & two-channel
    /// half-float samplers reuse the same f16_to_f32 path.
    #[test]
    fn r16float_loads_into_red() {
        // f16 = 0xBE00 -> sign=1, exp=15, mant=0x200
        // = -(1 + 0x200/1024) * 2^0 = -1.5.
        let pixels: Vec<u16> = vec![0x3C00, 0xBE00];  // 1.0, -1.5
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 2)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 2, height: 1, stride_bytes: 4,
            format: TexFormat::R16Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p0 = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p0, [1.0, 0.0, 0.0, 1.0]);
        let p1 = fetch_texel_impl(&desc, 1, 0);
        assert_eq!(p1, [-1.5, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn rg16float_two_channel_decode() {
        // (R=2.0, G=-0.5).  f16 2.0 = 0x4000; -0.5 = 0xB800.
        let pixels: Vec<u16> = vec![0x4000, 0xB800];
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 2)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rg16Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p, [2.0, -0.5, 0.0, 1.0]);
    }

    /// Arc 123: pin `StorageFormat::bytes_per_texel`.  Drift
    /// on this table is silently catastrophic -- the texel
    /// addressing for image_write_impl / image_read_impl
    /// computes the byte offset as
    ///   data + z*slice + y*stride + x*bytes_per_texel
    /// so a wrong value (e.g. claiming Rgba16Float is 16
    /// instead of 8) would over-step the texel pointer and
    /// read/write the next pixel's bytes.  In the worst case
    /// (over-step a 16-byte Rgba32Float into the next row of
    /// an Rgba8Unorm image) the corruption looks like a
    /// shifted-image artefact, not a crash.
    #[test]
    fn storage_format_bytes_per_texel_pinned() {
        assert_eq!(StorageFormat::Rgba8Unorm  .bytes_per_texel(),  4);
        assert_eq!(StorageFormat::R32Float    .bytes_per_texel(),  4);
        assert_eq!(StorageFormat::Rgba32Float .bytes_per_texel(), 16);
        assert_eq!(StorageFormat::R32Uint     .bytes_per_texel(),  4);
        // Rgba16Float = 4 lanes * 2 bytes = 8 (NOT 16, which
        // is f32-sized; not 4, which is f16x2 only).
        assert_eq!(StorageFormat::Rgba16Float .bytes_per_texel(),  8);
    }

    /// Arc 122: pin the wire-format -> enum mapping for
    /// `TexFormat`, `StorageFormat`, and `WrapMode`.  Each
    /// enum has an explicit `#[repr(u32)]` discriminant and
    /// each `*_from_u32` is a hand-written match arm; without
    /// a pin test, dropping or reordering a variant would
    /// silently re-route sampling to the wrong format (e.g.
    /// shifting Rg16Float = 10 to a different value would
    /// make every blob compiled with the old discriminant
    /// sample as the new format -- a particularly painful
    /// failure mode because old + new code superficially
    /// works while shaders quietly read garbage).
    #[test]
    fn wire_format_round_trips_through_from_u32() {
        // TexFormat: explicit discriminant matches the wire-
        // value branch in format_from_u32.
        let cases: &[(u32, TexFormat)] = &[
            (0,  TexFormat::Rgba8Unorm),
            (1,  TexFormat::Bgra8Unorm),
            (2,  TexFormat::R8Unorm),
            (3,  TexFormat::R32Float),
            (4,  TexFormat::Rgba32Float),
            (5,  TexFormat::Rg8Unorm),
            (6,  TexFormat::Rgba16Float),
            (7,  TexFormat::Rgba8Srgb),
            (8,  TexFormat::Bgra8Srgb),
            (9,  TexFormat::R16Float),
            (10, TexFormat::Rg16Float),
            (11, TexFormat::R16Unorm),
        ];
        for &(v, want) in cases {
            assert_eq!(format_from_u32(v), want,
                "TexFormat from_u32({v}) want {want:?}");
            assert_eq!(want as u32, v,
                "TexFormat::{want:?} as u32 must equal {v}");
        }
        // Fallback: an unknown wire value must NOT panic --
        // it falls through to Rgba8Unorm (the safe default).
        assert_eq!(format_from_u32(99),  TexFormat::Rgba8Unorm);
        assert_eq!(format_from_u32(!0u32), TexFormat::Rgba8Unorm);

        // StorageFormat: same round-trip.
        let sf: &[(u32, StorageFormat)] = &[
            (0, StorageFormat::Rgba8Unorm),
            (1, StorageFormat::R32Float),
            (2, StorageFormat::Rgba32Float),
            (3, StorageFormat::R32Uint),
            (4, StorageFormat::Rgba16Float),
        ];
        for &(v, want) in sf {
            assert_eq!(storage_format_from_u32(v), want,
                "StorageFormat from_u32({v}) want {want:?}");
            assert_eq!(want as u32, v);
        }
        assert_eq!(storage_format_from_u32(99), StorageFormat::Rgba8Unorm);

        // WrapMode: 0 = Clamp, 1 = Repeat, 2 = Mirror.  Critical
        // because a re-route between Repeat and Mirror would
        // create visible discontinuities at tile boundaries on
        // every wrapping sampler.
        assert_eq!(wrap_from_u32(0), WrapMode::ClampToEdge);
        assert_eq!(wrap_from_u32(1), WrapMode::Repeat);
        assert_eq!(wrap_from_u32(2), WrapMode::Mirror);
        assert_eq!(wrap_from_u32(99), WrapMode::ClampToEdge,
            "unknown wrap mode falls back to ClampToEdge");
        assert_eq!(WrapMode::ClampToEdge as u32, 0);
        assert_eq!(WrapMode::Repeat      as u32, 1);
        assert_eq!(WrapMode::Mirror      as u32, 2);

        // FilterMode: just two values; pin them for symmetry.
        assert_eq!(filter_from_u32(0), FilterMode::Nearest);
        assert_eq!(filter_from_u32(1), FilterMode::Linear);
        assert_eq!(filter_from_u32(99), FilterMode::Nearest,
            "unknown filter falls back to Nearest");
    }

    /// Arc 121: pin the sRGB -> linear curve at its four
    /// canonical sample points + the linear/power boundary.
    /// The curve is hand-coded as
    ///   c <= 0.04045 -> c / 12.92
    ///   c >  0.04045 -> ((c + 0.055) / 1.055) ^ 2.4
    /// A drift in either constant would silently shift the
    /// brightness of every sRGB-sampled texture across the
    /// entire renderer -- the kind of change that "looks
    /// fine" until two assets composited together suddenly
    /// disagree.  byte 10 stays in the linear piece (10/255
    /// = 0.0392 < 0.04045), byte 11 crosses into the power
    /// curve (11/255 = 0.0431 > 0.04045); pinning both sides
    /// of the boundary catches an off-by-one re-fit too.
    #[test]
    fn srgb_to_linear_canonical_samples() {
        assert_eq!(srgb_to_linear(0),   0.0);
        let v255 = srgb_to_linear(255);
        assert!((v255 - 1.0).abs() < 1e-6, "byte 255 -> 1.0; got {v255}");
        // byte 128: well-known mid-gray crossing point of
        // sRGB; the linear value is ~0.2158605.
        let v128 = srgb_to_linear(128);
        assert!((v128 - 0.2158605).abs() < 1e-4,
            "byte 128 -> ~0.2158605; got {v128}");
        // Linear-piece side of the boundary (byte 10).
        let v10 = srgb_to_linear(10);
        let expect10: f32 = (10.0_f32 / 255.0) / 12.92;
        assert!((v10 - expect10).abs() < 1e-6,
            "byte 10 stays in linear piece; got {v10}");
        // Power-curve side of the boundary (byte 11).
        let v11 = srgb_to_linear(11);
        let c11: f32 = 11.0 / 255.0;
        let expect11: f32 = ((c11 + 0.055) / 1.055).powf(2.4);
        assert!((v11 - expect11).abs() < 1e-6,
            "byte 11 crosses into power curve; got {v11}");
    }

    /// Arc 70: R16Unorm -- classic 16-bit depth-buffer format.
    /// 0x8000 = 32768 should decode to ≈0.5; 0xFFFF should
    /// decode to exactly 1.0.
    #[test]
    fn r16unorm_depth_buffer_decode() {
        let pixels: Vec<u16> = vec![0x0000, 0x8000, 0xFFFF];
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 2)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 3, height: 1, stride_bytes: 6,
            format: TexFormat::R16Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p0 = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p0, [0.0, 0.0, 0.0, 1.0]);
        let p1 = fetch_texel_impl(&desc, 1, 0);
        assert!((p1[0] - 32768.0 / 65535.0).abs() < 1e-6);
        let p2 = fetch_texel_impl(&desc, 2, 0);
        assert_eq!(p2[0], 1.0);
    }

    /// Arc 67: f16->f32 directly, covering Inf and zero.
    #[test]
    fn f16_to_f32_special_cases() {
        assert_eq!(f16_to_f32(0x0000),  0.0);
        assert_eq!(f16_to_f32(0x8000),  -0.0_f32);  // -0
        assert_eq!(f16_to_f32(0x7C00),  f32::INFINITY);
        assert_eq!(f16_to_f32(0xFC00),  f32::NEG_INFINITY);
        assert!(f16_to_f32(0x7C01).is_nan());
        assert_eq!(f16_to_f32(0x3C00),  1.0);

        // Arc 119: pin the documented f16 denormal flush-to-zero
        // behaviour.  exp=0 + mant != 0 is an f16 subnormal;
        // we map it to +/- 0 to match mediump GPU behaviour
        // (acceptable per Vulkan's f16 precision rules and
        // safer for HDR sampling than producing huge-relative-
        // error subnormal f32 values).  If a future arc gains
        // proper subnormal conversion, this test will fail and
        // force a doc + caller-side review.
        assert_eq!(f16_to_f32(0x0001),  0.0);          // smallest +denorm
        assert_eq!(f16_to_f32(0x03FF),  0.0);          // largest  +denorm
        assert_eq!(f16_to_f32(0x8001), -0.0_f32);      // smallest -denorm

        // Negative NaN (sign=1, exp=31, mant!=0) preserves sign
        // through the mantissa lane.
        let neg_nan = f16_to_f32(0xFC01);
        assert!(neg_nan.is_nan(), "negative NaN preserved");
        assert!(neg_nan.is_sign_negative(),
            "f16 -NaN keeps its sign through the conversion");
    }

    /// Arc 66: Rgba32Float sampling — 16 bytes/texel, exact
    /// IEEE 754 round-trip per channel.
    #[test]
    fn rgba32float_exact_per_lane() {
        let pixels: Vec<f32> = vec![1.5, -2.5, 3.14, 1e10];
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                pixels.as_ptr() as *const u8, pixels.len() * 4)
        };
        let desc = TexDesc {
            implicit_lod: 0.0,
            data: bytes.as_ptr(),
            width: 1, height: 1, stride_bytes: 16,
            format: TexFormat::Rgba32Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let p = fetch_texel_impl(&desc, 0, 0);
        assert_eq!(p, [1.5, -2.5, 3.14, 1e10]);
    }

    #[test]
    fn storage_image_rgba8_write_then_read_roundtrips() {
        // 2×2 Rgba8Unorm image.
        let mut data = vec![0u8; 2 * 2 * 4];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 2, height: 2, stride_bytes: 8,
            format: StorageFormat::Rgba8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        // Write a distinct colour at (1,1).
        image_write_impl(&img, 1, 1, [1.0, 0.5, 0.25, 0.0]);
        let got = image_read_impl(&img, 1, 1);
        // u8 round-trip: 0.5 -> 128/255, 0.25 -> 64/255.
        assert!((got[0] - 1.0).abs() < 1e-6);
        assert!((got[1] - 128.0 / 255.0).abs() < 1e-6);
        assert!((got[2] -  64.0 / 255.0).abs() < 1e-6);
        assert!(got[3] == 0.0);
        // Untouched texel (0,0) stays zero.
        assert_eq!(image_read_impl(&img, 0, 0), [0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn storage_image_rgba32f_is_exact() {
        let mut data = vec![0u8; 1 * 1 * 16];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 1, height: 1, stride_bytes: 16,
            format: StorageFormat::Rgba32Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let v = [3.14159_f32, -2.71828, 1e9, -0.0];
        image_write_impl(&img, 0, 0, v);
        assert_eq!(image_read_impl(&img, 0, 0), v);
    }

    #[test]
    fn storage_image_r32f_keeps_red_only() {
        let mut data = vec![0u8; 4];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: StorageFormat::R32Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        image_write_impl(&img, 0, 0, [42.5, 99.0, 99.0, 99.0]);
        let got = image_read_impl(&img, 0, 0);
        assert_eq!(got[0], 42.5);
        assert_eq!(got[1], 0.0);
        assert_eq!(got[2], 0.0);
        assert_eq!(got[3], 1.0);
    }

    /// Arc 71: R32Uint storage image -- write a u32 bit
    /// pattern carried via OpBitcast and read it back through
    /// the same f32::from_bits / to_bits round-trip.
    #[test]
    fn storage_image_r32uint_roundtrip() {
        let mut data = vec![0u8; 4];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 1, height: 1, stride_bytes: 4,
            format: StorageFormat::R32Uint as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        // Pass u32 0xDEADBEEF through the f32 wire.
        let payload_u32 = 0xDEAD_BEEF_u32;
        let as_f32 = f32::from_bits(payload_u32);
        image_write_impl(&img, 0, 0, [as_f32, 0.0, 0.0, 0.0]);
        let got = image_read_impl(&img, 0, 0);
        assert_eq!(got[0].to_bits(), payload_u32,
            "u32 round-trip: got bits {:#x}", got[0].to_bits());
    }

    /// Arc 71: Rgba16Float storage round-trip via the f16↔f32
    /// converters.  Inputs chosen so each value is exactly
    /// f16-representable (no rounding).
    #[test]
    fn storage_image_rgba16f_roundtrip() {
        let mut data = vec![0u8; 8];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 1, height: 1, stride_bytes: 8,
            format: StorageFormat::Rgba16Float as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        image_write_impl(&img, 0, 0, [1.0, -2.0, 0.5, 0.0]);
        let got = image_read_impl(&img, 0, 0);
        assert_eq!(got, [1.0, -2.0, 0.5, 0.0]);
    }

    /// Arc 71: f32_to_f16 special cases -- saturate / round /
    /// flush-to-zero behaviours.
    #[test]
    fn f32_to_f16_special_cases() {
        // Round-trip a few representable values.
        assert_eq!(f32_to_f16(0.0),    0x0000);
        assert_eq!(f32_to_f16(-0.0),   0x8000);
        assert_eq!(f32_to_f16(1.0),    0x3C00);
        assert_eq!(f32_to_f16(-1.0),   0xBC00);
        assert_eq!(f32_to_f16(2.0),    0x4000);
        // Overflow saturates to +/- Inf.
        assert_eq!(f32_to_f16(1.0e10),     0x7C00); // +Inf
        assert_eq!(f32_to_f16(-1.0e10),    0xFC00); // -Inf
        // Inf maps to Inf.
        assert_eq!(f32_to_f16(f32::INFINITY),     0x7C00);
        assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xFC00);
        // NaN maps to a NaN (any non-zero mantissa).
        let nan_bits = f32_to_f16(f32::NAN);
        assert_eq!(nan_bits & 0x7C00, 0x7C00, "exp bits = all-1");
        assert!(nan_bits & 0x03FF != 0, "mantissa != 0");

        // Arc 119: pin the f16-side flush-to-zero contract for
        // f32 values that fall below the smallest f16 normal
        // (2^-14 ≈ 6.1e-5).  Any value with unbiased exponent
        // < -14 underflows; we flush to +/- 0.
        assert_eq!(f32_to_f16(1.0e-8),       0x0000);
        assert_eq!(f32_to_f16(-1.0e-8),      0x8000);
        // Right at the f16 normal-min boundary (exp = -14): the
        // value 2^-14 must encode as the smallest normal half
        // (sign=0, exp=1, mant=0).
        assert_eq!(f32_to_f16(2.0_f32.powi(-14)), 0x0400);
        // Just above the boundary: 2^-14 + epsilon must round
        // up but still produce a normal f16 (exp bits set).
        let half = f32_to_f16(2.0_f32.powi(-14) + 2.0_f32.powi(-23));
        assert_ne!(half & 0x7C00, 0,
            "near-boundary value must produce a normal f16, not zero");
    }

    #[test]
    fn storage_image_read_clamps_out_of_range() {
        let mut data = vec![0u8; 2 * 2 * 4];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: 2, height: 2, stride_bytes: 8,
            format: StorageFormat::Rgba8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        image_write_impl(&img, 1, 1, [1.0, 1.0, 1.0, 1.0]);
        // (5, 5) clamps to (1, 1).
        assert_eq!(image_read_impl(&img, 5, 5), image_read_impl(&img, 1, 1));
    }

    #[test]
    fn storage_image_3d_write_then_read_roundtrips() {
        // 2x2x2 R32Float image: write a distinct value at
        // each of the 8 texels, then read back through the
        // 3D path and verify slice_bytes folding works.
        let (w, h, d) = (2u32, 2u32, 2u32);
        let mut data = vec![0u8; (w * h * d * 4) as usize];
        let img = ImageDesc {
            data: data.as_mut_ptr(),
            width: w, height: h, stride_bytes: w * 4,
            format: StorageFormat::R32Float as u32,
            depth: d, slice_bytes: w * h * 4,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        for z in 0..d {
            for y in 0..h {
                for x in 0..w {
                    let v = (z * w * h + y * w + x) as f32 + 0.5;
                    image_write_impl_3d(
                        &img, x, y, z, [v, 0.0, 0.0, 0.0]);
                }
            }
        }
        for z in 0..d {
            for y in 0..h {
                for x in 0..w {
                    let got = image_read_impl_3d(&img, x, y, z);
                    let want = (z * w * h + y * w + x) as f32 + 0.5;
                    assert_eq!(got[0], want,
                        "texel ({x},{y},{z})");
                }
            }
        }
    }

    #[test]
    fn image_table_builder_round_trips() {
        let mut img = ImageDesc {
            data: std::ptr::null_mut(),
            width: 8, height: 8, stride_bytes: 32,
            format: StorageFormat::Rgba8Unorm as u32,
            depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
        };
        let mut buf = image_table_buffer(2);
        assert_eq!(buf.len(), IMG_TABLE_DESC_BASE + 2 * IMG_DESC_SLOT_BYTES);
        unsafe {
            write_image_helper_pointers(
                &mut buf,
                atrium_img_read_2d, atrium_img_write_2d,
                atrium_img_read_3d, atrium_img_write_3d,
                atrium_img_read_2d_lod, atrium_img_write_2d_lod,
                atrium_img_read_3d_lod, atrium_img_write_3d_lod);
            write_image_descriptor_slot(&mut buf, 1, &mut img as *const _);
        }
        let read_u64 = |off: usize| -> u64 {
            u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
        };
        assert_eq!(read_u64( 0), atrium_img_read_2d  as usize as u64);
        assert_eq!(read_u64( 8), atrium_img_write_2d as usize as u64);
        assert_eq!(read_u64(16), atrium_img_read_3d  as usize as u64);
        assert_eq!(read_u64(24), atrium_img_write_3d as usize as u64);
        assert_eq!(read_u64(32), atrium_img_read_2d_lod  as usize as u64);
        assert_eq!(read_u64(40), atrium_img_write_2d_lod as usize as u64);
        assert_eq!(read_u64(48), atrium_img_read_3d_lod  as usize as u64);
        assert_eq!(read_u64(56), atrium_img_write_3d_lod as usize as u64);
        assert_eq!(read_u64(IMG_TABLE_DESC_BASE + IMG_DESC_SLOT_BYTES),
            &img as *const ImageDesc as usize as u64);
    }

    /// Arc 35: sample a 2-layer sampler2DArray with an explicit
    /// LOD that selects mip 1 (a 1×1 distinct value per layer).
    #[test]
    fn sample_2d_array_lod_picks_mip_and_layer() {
        // Layer 0 mip 0: 2×2 all 0x10.  Layer 1 mip 0: all 0x20.
        // Layer 0 mip 1: 1×1 = 0x40.    Layer 1 mip 1: 1×1 = 0x80.
        let mut m0 = vec![0u8; 2 * 2 * 4 * 2]; // 2 layers @ 16 B
        for px in 0..4 { m0[px * 4..px * 4 + 4]
            .copy_from_slice(&[0x10, 0, 0, 0xFF]); }
        for px in 0..4 { m0[16 + px * 4..16 + px * 4 + 4]
            .copy_from_slice(&[0x20, 0, 0, 0xFF]); }
        let mut m1 = vec![0u8; 1 * 1 * 4 * 2]; // 2 layers @ 4 B
        m1[0..4].copy_from_slice(&[0x40, 0, 0, 0xFF]);
        m1[4..8].copy_from_slice(&[0x80, 0, 0, 0xFF]);
        let mip0 = TexDesc {
            implicit_lod: 0.0,
            data: m0.as_ptr(), width: 2, height: 2, stride_bytes: 8,
            format: TexFormat::Rgba8Unorm as u32, depth: 2,
            slice_bytes: 16, mip_count: 0, mip_descs: std::ptr::null(),
        };
        let mip1 = TexDesc {
            implicit_lod: 0.0,
            data: m1.as_ptr(), width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32, depth: 2,
            slice_bytes: 4, mip_count: 0, mip_descs: std::ptr::null(),
        };
        let mips = [mip0, mip1];
        let tex = TexDesc {
            implicit_lod: 0.0,
            data: m0.as_ptr(), width: 2, height: 2, stride_bytes: 8,
            format: TexFormat::Rgba8Unorm as u32, depth: 2,
            slice_bytes: 16, mip_count: 2, mip_descs: mips.as_ptr(),
        };
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: 0, min_filter: 0, wrap_s: 0, wrap_t: 0,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let mut rgba = [0f32; 4];
        unsafe { atrium_tex_sample_2d_array_lod(
            &tex, &samp, 0.5, 0.5, 0.0, 1.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 0x40 as f32 / 255.0).abs() < 1.0 / 256.0,
            "layer 0 mip 1 -> 0x40, got {}", rgba[0]);
        unsafe { atrium_tex_sample_2d_array_lod(
            &tex, &samp, 0.5, 0.5, 1.0, 1.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 0x80 as f32 / 255.0).abs() < 1.0 / 256.0,
            "layer 1 mip 1 -> 0x80, got {}", rgba[0]);
        // LOD 0 selects mip 0: distinct values per layer.
        unsafe { atrium_tex_sample_2d_array_lod(
            &tex, &samp, 0.5, 0.5, 0.0, 0.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 0x10 as f32 / 255.0).abs() < 1.0 / 256.0);
        unsafe { atrium_tex_sample_2d_array_lod(
            &tex, &samp, 0.5, 0.5, 1.0, 0.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 0x20 as f32 / 255.0).abs() < 1.0 / 256.0);
    }

    /// Arc 35: sample a cube with explicit LOD; major axis
    /// selection across mip levels.
    #[test]
    fn sample_cube_lod_picks_mip_and_face() {
        // 6 faces × 1×1 per mip, two mips.  Face N at mip 0
        // tagged with red=N*16; at mip 1 tagged with red=N*32.
        let mut m0 = vec![0u8; 6 * 4];
        let mut m1 = vec![0u8; 6 * 4];
        for f in 0..6 {
            m0[f * 4..f * 4 + 4]
                .copy_from_slice(&[(f as u8) * 16, 0, 0, 0xFF]);
            m1[f * 4..f * 4 + 4]
                .copy_from_slice(&[(f as u8) * 32, 0, 0, 0xFF]);
        }
        let mip0 = TexDesc {
            implicit_lod: 0.0,
            data: m0.as_ptr(), width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32, depth: 6,
            slice_bytes: 4, mip_count: 0, mip_descs: std::ptr::null(),
        };
        let mip1 = TexDesc {
            implicit_lod: 0.0,
            data: m1.as_ptr(), width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32, depth: 6,
            slice_bytes: 4, mip_count: 0, mip_descs: std::ptr::null(),
        };
        let mips = [mip0, mip1];
        let tex = TexDesc {
            implicit_lod: 0.0,
            data: m0.as_ptr(), width: 1, height: 1, stride_bytes: 4,
            format: TexFormat::Rgba8Unorm as u32, depth: 6,
            slice_bytes: 4, mip_count: 2, mip_descs: mips.as_ptr(),
        };
        let samp = SamplerDesc {
            mip_linear: 0,
            mag_filter: 0, min_filter: 0, wrap_s: 0, wrap_t: 0,
compare_enable: 0, compare_op: 0,
            min_lod: 0.0, max_lod: 1000.0,
        };
        let mut rgba = [0f32; 4];
        // +X face (idx 0), mip 1 -> 0
        unsafe { atrium_tex_sample_cube_lod(
            &tex, &samp, 1.0, 0.0, 0.0, 1.0, rgba.as_mut_ptr()); }
        assert!(rgba[0].abs() < 1.0 / 256.0, "+X mip 1 got {}", rgba[0]);
        // +Y face (idx 2), mip 1 -> 64
        unsafe { atrium_tex_sample_cube_lod(
            &tex, &samp, 0.0, 1.0, 0.0, 1.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 64.0 / 255.0).abs() < 1.0 / 256.0,
            "+Y mip 1 -> 64/255, got {}", rgba[0]);
        // -Z face (idx 5), mip 0 -> 80
        unsafe { atrium_tex_sample_cube_lod(
            &tex, &samp, 0.0, 0.0, -1.0, 0.0, rgba.as_mut_ptr()); }
        assert!((rgba[0] - 80.0 / 255.0).abs() < 1.0 / 256.0,
            "-Z mip 0 -> 80/255, got {}", rgba[0]);
    }

    #[test]
    fn thread_num_workgroups_roundtrip_and_clear() {
        clear_thread_num_workgroups();
        assert_eq!(thread_num_workgroups(), [1, 1, 1]);
        set_thread_num_workgroups([9, 4, 2]);
        assert_eq!(atrium_num_workgroups_x(), 9);
        assert_eq!(atrium_num_workgroups_y(), 4);
        assert_eq!(atrium_num_workgroups_z(), 2);
        let mut out = [0u32; 3];
        // SAFETY: `out` is a stack array of 3 initialized `u32` values.
        unsafe { atrium_num_workgroups(out.as_mut_ptr()); }
        assert_eq!(out, [9, 4, 2]);
        clear_thread_num_workgroups();
        assert_eq!(thread_num_workgroups(), [1, 1, 1]);
    }

    #[test]
    fn ssbo_table_header_populates_sink_and_num_workgroups_helper() {
        assert_eq!(SSBO_SINK_OFFSET, -16);
        assert_eq!(SSBO_NUM_WORKGROUPS_OFFSET, -8);

        let mut buf = [0u8; 32];
        let descs = [SsboDesc::of(&mut buf)];
        for table in [SsboTable::new(&[]), SsboTable::new(&descs)] {
            let ptr = table.as_ptr();
            // SAFETY: `SsboTable::new` always places two 8-byte header words
            // at offsets `SSBO_SINK_OFFSET` (-16) and `SSBO_NUM_WORKGROUPS_OFFSET` (-8).
            let (word0, word1) = unsafe {
                let w0 = ptr.offset(SSBO_SINK_OFFSET as isize).cast::<u64>().read_unaligned();
                let w1 = ptr
                    .offset(SSBO_NUM_WORKGROUPS_OFFSET as isize)
                    .cast::<u64>()
                    .read_unaligned();
                (w0, w1)
            };
            assert_ne!(word0, 0, "sink pointer must be non-null");
            assert_eq!(
                word1,
                atrium_num_workgroups as *const () as usize as u64,
                "word 1 must hold atrium_num_workgroups helper pointer"
            );

            set_thread_num_workgroups([7, 5, 3]);
            // SAFETY: `word1` was just verified to equal `atrium_num_workgroups`.
            let helper: unsafe extern "C" fn(*mut u32) = unsafe { std::mem::transmute(word1 as usize) };
            let mut out = [0u32; 3];
            // SAFETY: `out` has room for 3 `u32` elements.
            unsafe { helper(out.as_mut_ptr()) };
            assert_eq!(out, [7, 5, 3]);
            clear_thread_num_workgroups();
        }
    }

    #[test]
    fn atrium_deriv_uses_per_row_and_col_quad_differences() {
        // Non-linear quad values: f(0,0)=0, f(1,0)=1, f(0,1)=2, f(1,1)=6.
        let vals = [0.0f32, 1.0, 2.0, 6.0];
        quad_probe_begin();
        for (lane, &v) in vals.iter().enumerate() {
            quad_set_lane(lane);
            // SAFETY: thread-local quad state only, no pointers dereferenced.
            unsafe { atrium_deriv(v, 7, 2); }
        }
        quad_final_begin();
        quad_set_lane(2); // bottom-left: ddx = 6 - 2 = 4, ddy = 2 - 0 = 2
        // SAFETY: thread-local quad state only.
        let (dx2, dy2, fw2) = unsafe {
            (atrium_deriv(0.0, 7, 0), atrium_deriv(0.0, 7, 1), atrium_deriv(0.0, 7, 2))
        };
        assert_eq!(dx2, 4.0);
        assert_eq!(dy2, 2.0);
        assert_eq!(fw2, 6.0);
        quad_set_lane(3); // bottom-right: ddx = 6 - 2 = 4, ddy = 6 - 1 = 5
        // SAFETY: thread-local quad state only.
        let (dx3, dy3, fw3) = unsafe {
            (atrium_deriv(0.0, 7, 0), atrium_deriv(0.0, 7, 1), atrium_deriv(0.0, 7, 2))
        };
        assert_eq!(dx3, 4.0);
        assert_eq!(dy3, 5.0);
        assert_eq!(fw3, 9.0);
        quad_end();
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn wrap_and_table_and_texel_bounds_resist_degenerate_inputs() {
        for mode in [WrapMode::ClampToEdge, WrapMode::Repeat, WrapMode::Mirror] {
            assert_eq!(apply_wrap(-5, 0, mode), 0);
            assert_eq!(apply_wrap(5, -3, mode), 0);
            let w_max = apply_wrap(i32::MIN, i32::MAX, mode);
            assert!((0..i32::MAX).contains(&w_max));
        }
        assert_eq!(checked_table_bytes(UNIFORMS_DESC_BASE, usize::MAX, DESC_SLOT_BYTES), None);
        assert_eq!(
            checked_table_bytes(UNIFORMS_DESC_BASE, 2, DESC_SLOT_BYTES),
            Some(UNIFORMS_DESC_BASE + 2 * DESC_SLOT_BYTES)
        );
        assert_eq!(checked_texel_coords(0, 0, 0, 4, 16), None);
        assert_eq!(checked_texel_coords(0, 0, 4, 0, 16), None);
        assert_eq!(checked_texel_coords(99, 99, 4, 4, 16), Some((3, 3, 48)));
        let empty_tex = TexDesc {
            implicit_lod: 0.0,
            data: std::ptr::null(),
            width: 4,
            height: 4,
            stride_bytes: 16,
            format: 0,
            mip_count: 1,
            mip_descs: std::ptr::null(),
            depth: 1,
            slice_bytes: 0,
        };
        assert_eq!(fetch_texel_impl(&empty_tex, 0, 0), [0.0; 4]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn checked_table_bytes_no_overflow() {
        let base: usize = kani::any();
        let count: usize = kani::any();
        let slot: usize = kani::any();
        if let Some(total) = checked_table_bytes(base, count, slot) {
            assert!(total >= base);
        }
    }

    #[kani::proof]
    fn checked_texel_coords_in_bounds() {
        let x: u32 = kani::any();
        let y: u32 = kani::any();
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let stride: u32 = kani::any();
        if let Some((xc, yc, off)) = checked_texel_coords(x, y, w, h, stride) {
            assert!(w > 0 && h > 0);
            assert!(xc < w && yc < h);
            assert_eq!(off as u64, (yc as u64) * (stride as u64));
        } else {
            assert!(w == 0 || h == 0 || ((y.min(h.saturating_sub(1)) as u128) * (stride as u128) > usize::MAX as u128));
        }
    }

    #[kani::proof]
    fn apply_wrap_always_within_extent_or_zero() {
        let c: i32 = kani::any();
        let n_neg: i32 = kani::any();
        kani::assume(n_neg <= 0);
        for mode in [WrapMode::ClampToEdge, WrapMode::Repeat, WrapMode::Mirror] {
            assert_eq!(apply_wrap(c, n_neg, mode), 0);
            let r4 = apply_wrap(c, 4, mode);
            assert!((0..4).contains(&r4));
            let rmax = apply_wrap(c, i32::MAX, mode);
            assert!((0..i32::MAX).contains(&rmax));
        }
    }
}
