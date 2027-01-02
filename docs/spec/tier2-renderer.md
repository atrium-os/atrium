# Tier-2 Renderer — AOT software Vulkan for Atrium

> **Status.** Design v2. No code yet.
>
> **Companion docs.** Read `aqueduct-gpu.md` (the GPU dispatch
> protocol) and `atrium-pkg.md` (Atrium's bundle / install
> story) first. This spec defines the second renderer tier
> on the daemon side of aqueduct-gpu, and the AOT shader-
> compile pipeline that feeds it.
>
> **One-line summary.** Tier-2 is the software renderer for
> third-party Vulkan apps whose shaders aren't part of
> Atrium's built-in bundle catalog. SPIR-V is translated to
> a small SSA IR (`atrium-spv-ir`) and then compiled to
> native code by *two* backends: a bespoke ARM64/x86_64
> backend (leveraging the encoder from the `pptk` project)
> for performance, plus a Cranelift backend as a graceful-
> degradation fallback. A third reference path — a SPIR-V
> interpreter — exists only in the test harness as the
> differential-test oracle. All compilation happens in a
> jailed sub-process *before* the daemon dlopens the
> resulting `.so`. The daemon process never runs a compiler
> in its hot loop.

---

## 1. Why we're doing this

Tier-1 (`aqueduct-gpu-host/src/software/`, the tiny-skia
backend) handles Atrium-native bundle pipelines: rect,
path, textured-rect, glyph_run. That covers every drawable
in fresco-server's scene graph and every renderer the
in-tree Atrium apps need. When atrium-vk-icd routes a
third-party SPIR-V pipeline at it, tier-1 returns:

```
WARN aqueduct_gpu_host::backend: SoftwareBackend::submit_frame:
  pass into id(icd-runtime, 0x3) failed:
  tier-1 software renderer cannot handle ICD-runtime pipelines
  (third-party SPIR-V) — tier-2 territory
```

That structured rejection is the correct response — tier-1's
job is *Atrium's* shaders, and widening it would compromise
its main-loop simplicity. Tier-2 exists to take the rejection
path and turn it into pixels.

Three constraints shape the design:

1. **No JIT or interpreter in the renderer's hot path.**
   Every per-pixel shader call must be a regular function
   call into native code that was compiled by a defined
   pipeline at some point *before* the renderer launches.
   Interpretation is too slow (50–200× native) for any
   non-trivial fragment shader. JIT-in-process commits the
   daemon to W+X memory pages, complicates auditing, and
   couples codegen security to the renderer.

2. **Target the steady-state perf of hand-written ARM64
   code, not "credible-fallback" perf.** Past experience
   on a sibling project (PPTK — see §13) measured general-
   purpose AOT translation at <30% of hand-written native.
   For a software renderer in the pixel hot loop, that's
   the difference between "Atrium app at 30 FPS" and
   "Atrium app at 8 FPS." We need ≥80% of hand-written
   native, which means a bespoke backend that exploits
   the structure of shader code rather than a general-
   purpose compiler tuned for arbitrary input.

3. **Ship working code on day 1, then improve perf
   incrementally.** The bespoke backend will take months
   to cover the full SPIR-V opcode surface for the GLSL
   4.50 core subset that Khronos samples use. We can't
   block tier-2's first end-to-end demo on full bespoke
   coverage. The architectural answer is a second
   backend (Cranelift) that handles the long tail at
   acceptable-but-degraded perf, with bespoke taking over
   shader-by-shader as its op coverage widens.

These three constraints land us at the three-tier model in
§2.

---

## 2. The three-tier execution model

```
                                  SPIR-V module
                                       │
                                       ▼
                  ┌───────────────────────────────────────────┐
                  │  atrium-spv-frontend                      │
                  │  (rspirv parse + SSA construction +       │
                  │   structured-CFG recovery from            │
                  │   OpSelectionMerge / OpLoopMerge)         │
                  └───────────────────────────────────────────┘
                                       │
                                       ▼
                            atrium-spv-ir module
                                       │
              ┌────────────────────────┼─────────────────────────┐
              ▼                        ▼                         ▼
     ┌────────────────┐      ┌─────────────────┐      ┌──────────────────┐
     │  bespoke       │      │  Cranelift      │      │  interpreter     │
     │  ARM64/x86_64  │      │  fallback       │      │  (test-only;     │
     │  backend       │      │  (atrium-spv-ir │      │   walks SPIR-V   │
     │  (linear-scan  │      │   → cranelift   │      │   directly, no   │
     │   RA + ISel +  │      │   IR adapter,   │      │   shared         │
     │   pptk asm.rs) │      │   then          │      │   frontend with  │
     │                │      │   cranelift-    │      │   the production │
     │                │      │   object)       │      │   backends)      │
     └────────┬───────┘      └────────┬────────┘      └─────────┬────────┘
              │                       │                         │
              ▼                       ▼                         ▼
        .o → ld → .so          .o → ld → .so              in-process
              │                       │                  shader execution
              │                       │                  (cargo test only)
              └───────┬───────────────┘
                      ▼
        /var/atrium/shaders/v{N}/{hash}.so
                      │
                      ▼
       daemon dlopens at runtime, normal path
```

### Backend selection at compile time

`atrium-spv-compile` tries bespoke first. The bespoke
backend exposes a `can_handle(&atrium_spv_ir::Function) -> bool`
predicate; if it returns false (e.g., the function uses a
SPIR-V op the bespoke backend hasn't grown support for
yet), `atrium-spv-compile` falls back to the Cranelift
backend, which has wider coverage from day 1 because
Cranelift's IR is more general-purpose.

The resulting `.so` is identical in shape regardless of
which backend produced it — same exported symbols, same
ABI, same metadata struct (§4). The daemon doesn't know or
care which backend was used. The cache directory tracks
which backend produced each entry (in metadata) so we can
measure coverage and prioritise bespoke work, but
behaviourally it's transparent.

### Cache + on-demand compile

Two trigger points for compilation, both supported:

**(a) Install-time, driven by `atrium-pkg`** — the
happy path. When an Atrium-shipped app installs, `atrium-pkg`
scans the bundle's shader manifest, runs `atrium-spv-compile`
on each blob, and lands the resulting `.so` files in
`/var/atrium/shaders/v{N}/` before the app ever runs.
First launch is instant.

**(b) First-`vkCreateShaderModule`, on demand** — the
fallback. Apps that synthesize shaders at runtime or
weren't installed through `atrium-pkg` hit this path. The
vkCreate call blocks for the compile (bespoke ~50–200 ms,
Cranelift ~50–200 ms; comparable), then proceeds.

### Test path

The interpreter never ships. In `cargo test`, every test
shader is compiled three ways:

1. Bespoke output (if bespoke can_handle returns true)
2. Cranelift output
3. Interpreter "output" (just a function we can call with
   inputs to get the expected outputs)

The test harness drives the same inputs through all three
and compares pixel-for-pixel. Disagreement is a bug; the
disagreement pattern (which two of three agree) tells us
where the bug is (frontend, bespoke backend, Cranelift
adapter).

---

## 3. The five locked decisions

> Where this spec deviates from "obvious" it's deliberate.
> These are the five decisions whose alternatives were
> explicitly considered and rejected.

### D1. AOT, not JIT, not interpreter (in production)

**Decision.** All SPIR-V → native code generation happens
in `atrium-spv-compile`, in its own process, before the
daemon ever calls the shader. Output is a `.so` on disk.

**Why not JIT (LLVM/Cranelift in-process).** JIT is the
standard answer for SW Vulkan (llvmpipe). For Atrium it's
wrong because: runtime codegen in a privileged daemon is
a security concern (JIT'd pages are W+X by definition;
bugs in the codegen become RCE); the codegen latency is
paid every launch (no cross-run cache); LLVM is a
heavyweight dependency that prevents us from shipping the
daemon as a single self-contained Rust binary.

**Why not an interpreter (in production).** Per-pixel
fragment-shader work done by interpreting SPIR-V opcodes
is 50–200× slower than native. The whole point of tier-2
is to be a credible software renderer.

(The interpreter exists in the test harness — see D5.)

### D2. Bespoke ARM64/x86_64 backend for the fast path, Cranelift for the fallback

**Decision.** Two production backends:

- **Bespoke**: SSA IR (`atrium-spv-ir`) → linear-scan
  register allocator → hand-written instruction selector
  that emits through the `pptk-codegen-arm64::asm.rs`
  encoder (reused; see §13). x86_64 backend parallel
  structure; deferrable to v1.5 if we ship FreeBSD-ARM64
  only first. Output: object file via PPTK's encoder
  patterns; linked with system `ld` to produce the `.so`.

- **Cranelift fallback**: atrium-spv-ir → cranelift IR
  via a thin adapter (~1500 LoC) → `cranelift-object` →
  object file → `ld` → `.so`. Used when the bespoke
  backend's `can_handle` returns false.

**Why bespoke.** PPTK measured general-purpose AOT
translation at <30% of hand-written native on a different
workload (binary translation), but for SPIR-V → ARM64 the
adversarial conditions don't apply (we have full semantic
information, no x86 flag/calling-convention emulation
required). The achievable perf for shader-shape code with
a bespoke backend is 80–95% of hand-tuned native. For a
SW renderer that's the difference between viable and
not-viable.

**Why also Cranelift, not "just ship bespoke."** Bespoke
will take months to cover the full SPIR-V op surface.
Cranelift handles the long tail from day 1 at acceptable
(if slower) perf. Trading a 30 MB binary-size cost for
"working tier-2 from the first commit, with quality
ramping in over time" is the right call.

**Why not LLVM-as-library** (the third option). LLVM
would give ~95% of hand-written perf with ~6 weeks of
work, vs bespoke's 90% with ~20 weeks. The blocker is
policy: committing tier-2 to LLVM means LLVM is a
permanent base dependency, vs Cranelift's pure-Rust
self-contained nature. The atrium-mesa precedent shows
LLVM as a *transitional* layer is acceptable, but tier-2
is the long-term Vulkan story and shouldn't inherit
LLVM's release cadence + security disclosures + C++
surface area permanently.

### D3. Compilation runs in a jailed sub-process

**Decision.** `atrium-spv-compile` is a standalone
binary. It runs under Portcullis with FS capabilities
only for the input SPIR-V and output `.so` paths.

**Why a sub-process.** Two reasons. First: untrusted
SPIR-V is the input, and bugs in the translator/codegen
shouldn't reach the privileged daemon. Second: it makes
the daemon's `cargo` dependency tree strictly smaller —
no rspirv, no Cranelift, no pptk codegen libraries in
the daemon's link line; the daemon links only against
the runtime shader-cache + Tier2Backend dispatch.

**A failed compile is an error the app sees.** The upload is
still accepted, so a backend that does not run Tier-2 code is
unaffected. But on the Tier-2 backend (`Backend::executes_tier2_shaders`),
a pipeline that uses a shader whose compile failed is refused
at create, with the compiler's reason. The session is unchecked,
so the refusal travels as an async validation event. The client's
next `wait_fence` returns it as an error, and the ICD reports
`VK_ERROR_DEVICE_LOST` and prints the reason. Before this, a
compile the jail had stopped (an executor whose syscall filter
denies `rfork`) produced flat frames and no error.

### D4. Cache versioning lives in the path

**Decision.** Cache layout is
`/var/atrium/shaders/v{N}/<sha256>.so` where `N` is the
shader-ABI version. ABI changes bump `N`. Old versions'
directories become unreachable; first launch post-bump
recompiles transparently. A periodic
`atrium-pkg gc shader-cache` sweeps unused versions.

**Why path-based versioning.** Same playbook Tessera
uses for its content-addressed pack format. Lets
multiple ABI versions coexist during a daemon upgrade
transition.

### D5. Differential testing via a third (test-only) SPIR-V interpreter

**Decision.** A SPIR-V interpreter lives in the test
harness (`atrium-spv-tests/src/interpreter.rs`),
walking SPIR-V bytes directly — *no shared frontend
with the production backends.* Every test shader is
compiled all three ways (bespoke, Cranelift,
interpreter); outputs are compared pixel-for-pixel.

**Why have an interpreter even when we have two
production backends.** If bespoke and Cranelift share
the SPIR-V → atrium-spv-ir frontend, a bug in the
frontend produces wrong output in *both* backends —
they agree with each other but disagree with reality,
and a "compare bespoke vs Cranelift" test won't catch
it. The interpreter sidesteps this by reading SPIR-V
directly with no shared code. It's the only path that
can catch frontend-translation bugs.

**Why it doesn't violate D1.** D1 is about the renderer
process at production runtime. The interpreter only runs
in `cargo test`, in a developer's shell. The shipped
daemon never sees it.

---

## 4. The shader ABI

This is the load-bearing contract between every backend's
output and tier-2's rasterizer. The cache-version (D4)
protects this surface.

### 4.1 Exported symbols

A compiled shader `.so` exports exactly the symbols its
SPIR-V entry points declared, prefixed with `atrium_`:

```rust
// Vertex shader.
#[no_mangle]
pub unsafe extern "C" fn atrium_vs_main(
    in_attributes:    *const u8,
    in_attr_strides:  *const u32,
    uniforms:         *const u8,
    push_constants:   *const u8,
    vertex_index:     u32,
    instance_index:   u32,
    out_position:     *mut [f32; 4],
    out_varyings:     *mut u8,
    out_clip_distance: *mut f32,
);

// Fragment shader.
#[no_mangle]
pub unsafe extern "C" fn atrium_fs_main(
    in_varyings:    *const u8,
    uniforms:       *const u8,
    push_constants: *const u8,
    frag_coord:     [f32; 4],
    samples_mask:   u32,
    out_color:      *mut [f32; 4],
    out_depth:      *mut f32,
);

// Compute shader.
#[no_mangle]
pub unsafe extern "C" fn atrium_cs_main(
    uniforms:        *const u8,
    push_constants:  *const u8,
    workgroup_id:    [u32; 3],
    local_id:        [u32; 3],
);
```

Plus a metadata blob for ABI validation and layout
discovery:

```rust
#[no_mangle]
pub static ATRIUM_SHADER_METADATA: AtriumShaderMetadata = ...;

#[repr(C)]
pub struct AtriumShaderMetadata {
    pub abi_version:      u32,   // must == TIER2_SHADER_ABI_VERSION
    pub stage_kind:       u32,
    pub backend_kind:     u32,   // 0=bespoke, 1=cranelift (informational)
    pub attr_count:       u32,
    pub attr_offsets:     [u32; 16],
    pub attr_formats:     [u32; 16],   // VkFormat numeric
    pub varying_count:    u32,
    pub varying_offsets:  [u32; 16],
    pub varying_formats:  [u32; 16],
    pub uniform_size:     u32,
    pub local_size:       [u32; 3],
}
```

`backend_kind` lets the daemon's metrics distinguish how
many shaders are still on the Cranelift path vs bespoke
— operational visibility, not behavioural.

### 4.2 Layout rules

- **Vertex attributes** packed per-binding in declaration
  order; std430-style padding for alignment.
- **Varyings** packed in `location` order, std430-style.
  Perspective-correct interpolation coefficients computed
  by the rasterizer before the fragment shader sees
  `in_varyings`.
- **Uniforms** from all bound descriptor sets flattened
  into one contiguous block at `vkCmdBindDescriptorSets`
  time. Translator emits direct offsets at translate time.
- **Push constants** as a separate 128-byte block.
- **Sampled images** are special: translator emits calls
  into `atrium-spv-runtime::sample_image_2d` (or 1D/3D/
  cube variants) — a small Rust library tier-2 ships
  alongside the rasterizer.

### 4.3 Texture format reference

Both the sampler path (`TexFormat`) and the storage-image
path (`StorageFormat`) carry a stable u32 wire value baked
into compiled shaders, so any rebase of these enum
discriminants is a wire-format break.  Current set as of
Arc 73:

**Sampler side — `atrium_spv_runtime::TexFormat`** (12 variants):

| Value | Variant       | Bytes | Notes                                       |
|-------|---------------|-------|---------------------------------------------|
| 0     | Rgba8Unorm    | 4     | Channel order R,G,B,A.                      |
| 1     | Bgra8Unorm    | 4     | Matches the Atrium scanout buffer layout.   |
| 2     | R8Unorm       | 1     | Replicated to R; G=B=0, A=1.                |
| 3     | R32Float      | 4     | HDR-friendly; no clamping. Arc 66.          |
| 4     | Rgba32Float   | 16    | Exact f32 round-trip per channel. Arc 66.   |
| 5     | Rg8Unorm      | 2     | Normal maps / motion vectors. Arc 67.       |
| 6     | Rgba16Float   | 8     | HDR colour. f16↔f32 via inline. Arc 67.     |
| 7     | Rgba8Srgb     | 4     | sRGB→linear on read; A linear. Arc 68.      |
| 8     | Bgra8Srgb     | 4     | sRGB with BGRA swizzle. Arc 68.             |
| 9     | R16Float      | 2     | Single-channel HDR / depth. Arc 69.         |
| 10    | Rg16Float     | 4     | 2-channel HDR / motion vectors. Arc 69.     |
| 11    | R16Unorm      | 2     | Classic 16-bit depth buffer. Arc 70.        |

**Storage-image side — `atrium_spv_runtime::StorageFormat`** (5 variants):

| Value | Variant       | Bytes | Notes                                       |
|-------|---------------|-------|---------------------------------------------|
| 0     | Rgba8Unorm    | 4     | u8 round-trip via unorm.                    |
| 1     | R32Float      | 4     | Single-channel f32.                         |
| 2     | Rgba32Float   | 16    | Exact f32 per channel.                      |
| 3     | R32Uint       | 4     | Visibility / atomic. Bit-pattern via        |
|       |               |       | `f32::from_bits`/`to_bits`. Arc 71.         |
| 4     | Rgba16Float   | 8     | HDR intermediates. Round-to-nearest-even    |
|       |               |       | via `f32_to_f16`. Arc 71.                   |

Unrecognized wire values fall back to `Rgba8Unorm` defensively
(better than UB on a malformed descriptor).

### 4.4 ABI versioning

`TIER2_SHADER_ABI_VERSION` is a build-time `u32` constant
in both the daemon and every backend. Bumped when any of:
- a symbol name or function signature changes
- the metadata struct layout changes
- the per-shader runtime library's API changes
- the uniform/varying layout rules change

Mismatch on dlopen → daemon rejects the cached `.so`
and falls through to the cold-compile path under the
new `v{N}/`.

---

## 5. atrium-spv-ir — the internal IR

A small SSA-form IR designed for shader workloads. Shared
by both production backends so they consume the same
frontend output.

### 5.1 Shape

- **SSA form.** Every value is defined exactly once;
  phi nodes at block merge points. Standard SPIR-V
  shape.
- **Structured control flow.** Blocks are organised as
  `Block { kind: BlockKind, instructions: Vec<Inst> }`
  where `BlockKind` is one of `Linear`, `If { then, else,
  merge }`, `Loop { header, body, continue, merge }`,
  or `Switch { cases, default, merge }`. The frontend
  recovers this from SPIR-V's `OpSelectionMerge` /
  `OpLoopMerge` markers and refuses to compile
  unstructured CFGs (these don't come out of glslc
  anyway).
- **First-class vector types.** `Type::Vec2(f32)`,
  `Vec3(f32)`, `Vec4(f32)` are not lowered to scalar
  until very late (instruction selection). This is
  critical for SIMD codegen — late lowering preserves
  vectorisation information for the backend.
- **Numeric type set.** `i32`, `u32`, `i64` (rare),
  `u64` (rare), `f32`, `f64` (rare; many tier-2 targets
  may not implement). Bools represented as `i32` with
  the standard 0/1 convention.
- **Memory model.** Pointers represent typed slots into
  the uniform / push-constant blocks. No general-purpose
  heap; no aliasing concerns; all addresses are known at
  translate time from descriptor-set layout.
- **No exceptions, no GC, no dynamic dispatch.** The
  only "external" calls are texture-sample helpers
  (resolved at link time to `atrium-spv-runtime`) and
  the trio of derivative ops (dFdx / dFdy / fwidth),
  which the rasterizer provides via numerical estimates
  computed across pixel quads.

### 5.2 Why this shape

- **Bespoke backend stays simple.** Pattern-matching
  vector ops to NEON / AVX2 instructions is much easier
  when the IR carries first-class vec types. If we
  lowered to scalar early, we'd need an autovectoriser,
  and that's a deep rabbit hole.
- **Cranelift adapter stays simple.** Cranelift IR has
  vector types too; the adapter is a near-1:1 walk.
- **Interpreter stays simple.** Scalar walk over typed
  values; vector ops dispatch to per-lane scalar ops.

### 5.3 What it doesn't have

- **No general CFG.** Unstructured control flow gets
  rejected at the frontend, returning `VK_ERROR_INVALID_SHADER_NV`
  from `vkCreateShaderModule`. This is fine for ~99% of
  glslc output; the few corner cases (computed gotos,
  irreducible loops) aren't shapes shader compilers
  produce.
- **No SSA-deconstruction pass in the frontend.** Both
  backends are SSA-aware and handle phi nodes directly.
  Cranelift IR is SSA; bespoke's regalloc resolves phis
  during linear-scan as part of liveness analysis.

---

## 6. The compile pipeline

```
                        ┌──────────────────────────────────────┐
                        │  atrium-spv-compile (jailed binary)  │
                        │  ────────────────────────────────    │
                        │  1. Read SPIR-V from --input         │
                        │  2. atrium-spv-frontend: parse +     │
                        │     SSA + structured CFG → IR        │
                        │  3. Try bespoke backend:             │
                        │     bespoke::can_handle(&ir)?        │
                        │       yes: bespoke::compile(&ir)     │
                        │       no:  cranelift::compile(&ir)   │
                        │  4. Emit object file (.o)            │
                        │  5. spawn `ld` to link → .so         │
                        │  6. Generate PC-map sidecar (.pcmap) │
                        │  7. write both to --output dir       │
                        │  8. exit                             │
                        └──────────────────────────────────────┘
```

### 6.1 Crates

- **`atrium-spv-ir`** — the IR types (Function, Block,
  Inst, Type, Value, etc.). No backends, no parsing.
  Used by everything downstream.

- **`atrium-spv-frontend`** — SPIR-V → atrium-spv-ir.
  rspirv for the byte-level parse; our own SSA builder
  + structured-CFG recoverer on top.

- **`atrium-spv-backend-bespoke`** — atrium-spv-ir → object
  bytes. Contains the linear-scan regalloc, the instruction
  selector, and the ARM64 + x86_64 emitters. Depends on
  `pptk-codegen-arm64` for the ARM64 instruction-encoding
  primitives (the `asm.rs` layer; see §13).

- **`atrium-spv-backend-cranelift`** — atrium-spv-ir →
  cranelift IR → object bytes. Thin adapter layer; the
  heavy lifting is Cranelift's.

- **`atrium-spv-runtime`** — small `staticlib` linked
  into every compiled shader `.so`. Texture-sample
  kernels, derivative helpers, miscellaneous math.
  Surface area kept tiny to minimise ABI-version churn.

- **`atrium-spv-compile`** — the binary, glues the above.

- **`atrium-spv-tests`** — the test harness, including
  the SPIR-V interpreter and the differential-test
  framework.

### 6.2 Linker

Output is an object file (Mach-O on macOS dev hosts,
ELF on FreeBSD targets). `atrium-spv-compile` shells
out to the system `ld` (`/usr/bin/ld`) for the final
link. ~50 ms of `ld` startup is included in the
per-shader compile latency budget.

We do not bundle our own linker. System `ld` is
universally available, well-tested, and the only
external program tier-2 invokes.

---

## 7. The Tier2Backend interface

A new module `aqueduct-gpu-host/src/tier2/` parallel to
`software/`. Sketch:

```rust
pub struct Tier2Backend {
    shader_cache: Mutex<HashMap<ShaderHash, LoadedShader>>,
    pipelines:    Mutex<HashMap<ResourceId, Tier2Pipeline>>,
    rasterizer:   RefCell<Rasterizer>,
    metrics:      Tier2Metrics,
}

struct LoadedShader {
    handle:        libloading::Library,
    vs:            Option<unsafe extern "C" fn(...)>,
    fs:            Option<unsafe extern "C" fn(...)>,
    cs:            Option<unsafe extern "C" fn(...)>,
    metadata:      AtriumShaderMetadata,
    pc_map:        Option<PcMap>,    // for crash triage
}

struct Tier2Pipeline {
    vs:                  unsafe extern "C" fn(...),
    fs:                  unsafe extern "C" fn(...),
    raster_state:        RasterState,
    vertex_input:        VertexInputState,
    descriptor_layout:   DescriptorLayout,
}

impl Backend for Tier2Backend {
    fn identity(&self) -> BackendId { BackendId::new(GpuVendor::Software, 1) }
    // ... usual Backend trait methods.
    fn submit_frame(&self, ...) -> Result<(), String> {
        // Walks FrameOp stream like SoftwareBackend does,
        // but the BindPipeline / Draw* dispatch goes
        // through self.rasterizer.draw(...) which calls
        // the pipeline's vs/fs function pointers per
        // vertex/pixel.
    }
}
```

### Backend trait change

Tier-2 needs per-draw state tier-1 doesn't care about:
vertex buffer pointers + strides, full viewport, render-
target metadata. The existing `Backend` trait flattens
many of those. We'll bump the trait to pass the full
state, with tier-1 ignoring fields it doesn't care
about. One source of truth, no duplicated dispatch.

---

### 7.2 Wide colour targets, depth-only passes and sampled depth

Built 2026-12-24 so a real renderer (Ludus, [ludus.md](ludus.md) §9.4a)
runs on the CPU backend. The backend advertises `CAPS_WIDE_COLOR_TARGETS`
([aqueduct-gpu.md](aqueduct-gpu.md)).

- **Target kinds.** Each image records a `TargetKind` from its `VkFormat`:
  8-bit (the old path), `F32x1` (100), `F32x4` (109), `U32x1` (98/99),
  `U32x2` (101/102). Its pixel buffer is `width × height × bytes` of that
  kind, and image-to-buffer copies use the same stride.
- **Stores.** A pass with any wide attachment takes the scalar scatter
  only (the rect, span, SIMD and constant-colour fast paths are 8-bit
  only). A float target stores the shader's f32 lanes, blended in f32
  with coverage; an integer target stores the lanes' raw bits (the
  compiler writes `uvec` outputs bit-for-bit into the f32 output slots),
  never blended. The colour write mask applies to both.
- **Fragment outputs by location.** A fragment shader's `out_color`
  holds `FS_OUT_COLOR_SLOTS` (8) slots of four 32-bit lanes; Location L
  is slot L at byte `L × 16`, whatever the sizes of the outputs before it
  (the frontend lays a fragment-only module out that way and refuses an
  output past slot 7; a vertex shader's outputs stay packed). Every host
  call site passes a buffer of all 8 slots. An attachment whose location
  the shader does not write keeps its contents
  (`Tier2Registry::fs_color_slots`, from the SPIR-V).
- **8-bit formats in any slot.** RGBA8, sRGB, BGRA8 and BGRA sRGB are
  target kinds of their own, so an extra attachment stores in its own
  format: sRGB encoded on store, decoded to blend, blended in linear; BGRA
  swapped. A pass whose extra attachments are not plain RGBA8, or whose
  shader leaves attachment 0 unwritten, takes the scalar store.
- **Clears.** `BeginRenderPass`'s extended body (clear words at 12..28,
  flag `0x100`) and `ClearAttachments` carry the raw 16-byte
  `VkClearValue`; each attachment takes it in its own format. Colour slot
  0 is the pass target and slot k the k-th `BindColorAttachments` image;
  the depth aspect fills the bound depth image inside each rect.
- **Depth-only passes.** A pass with target id 0 and a depth image bound
  (a shadow map) rasterizes against a stand-in target of the depth image's
  size with no colour bytes. A pass that draws nothing into a wide or
  depth-only target is left as cleared (the legacy full-screen fill is
  for 8-bit targets only).
- **Kept depth.** Binding a pass's depth image clears it, once per pass,
  to the value the bind names, unless bit 1 of `BeginRenderPass`'s flags
  says the pass keeps its depth (loadOp LOAD or NONE). A depth pre-pass
  needs it.
- **Sampled depth.** A depth image bound as a combined image sampler
  samples as `R32Float`, one f32 a texel.
- **The table comes from the shader.** Whether a fragment shader gets a
  descriptor table, takes derivatives, and which image slots it reads come
  from its own SPIR-V (`Tier2Registry::fs_table_use`), never from the
  client: the shader calls through the table's pointers, so a client that
  said "no derivatives" must not make it call through uniform bytes. Every
  slot it reads holds a valid descriptor (a 1×1 zero texel when nothing is
  bound), and the no-draw full-screen fill skips shaders that need a table.
- **Indexed draws** take the same fragment bindings (uniforms, textures,
  derivatives) and the same effective stencil state as non-indexed ones.

**Fragment uniforms beside the descriptor table.** A fragment shader's
`uniforms` argument is the descriptor table (80-byte helper table, then a
16-byte slot per binding at `80 + 16 × binding`) whenever it samples a
texture or takes a derivative (`Function::fs_uniforms_is_descriptor_table`).
Its uniform block then sits at `FS_UNIFORMS_UBO_BASE` = 1104, after room
for 64 slots (`FS_TABLE_MAX_SLOTS_WITH_UBO`); all three backends
(bespoke x86-64, bespoke arm64, Cranelift) address it there, and the
daemon copies the block's bytes to that offset. Without the table the
block stays at offset 0. A table with more than 64 slots and a uniform
block bound skips the draw (a warning); a fragment shader reading an image
binding at or past 1,024 is refused when it is registered.

**Several uniform blocks, told apart by set and binding.** A vertex or
fragment stage may read up to `MAX_STAGE_UNIFORM_BLOCKS` (12, Vulkan's
required `maxPerStageDescriptorUniformBuffers`, which the ICD advertises)
blocks. Its
blocks, sorted by `(set, binding)` (`Function::uniform_block_order`), sit
one `UNIFORM_BLOCK_RANGE` (16 KiB) apart in its `uniforms` argument, from
offset 0 or from `FS_UNIFORMS_UBO_BASE` beside the table
(`Function::uniform_block_offset`); all three backends address them there.
The daemon keeps bound uniform descriptors by `(set, binding)` (binding a
set replaces only that set's), reads each stage's list from that shader's
own SPIR-V (`Tier2Registry::uniform_blocks`), and copies each block from
its descriptor's offset, at most its range and 16 KiB, zeros past that or
where nothing is bound (a warning). Each stage gets only its own blocks: a
block only the vertex stage reads is not seen by the fragment stage. A
module reading more than twelve blocks in one stage is refused when it is
registered; the arm64 backend's constant load offsets reach 64 KiB, so it
refuses a load past that (from the fourth block on) by name. A dynamic
index into a uniform array is clamped to the array by the frontend, so an
index past the last block's array reads its last element, never past the
blocks the host passes. A descriptor table reaching past
`FS_UNIFORMS_UBO_BASE` beside blocks the shader reads skips the draw (a
warning), and a `BindDescriptors` body that does not hold the writes it
counts is ignored whole. The clamp compares the index unsigned, so a
negative index clamps to the last element too. Open: compute shaders
still read one block at offset 0, whatever their set and binding; the
arm64 backend should build large constant offsets in a register rather
than refuse them; and a malformed frame op should fail the frame rather
than be skipped with a warning (it leaves earlier bindings in place).

**Sampled images, told apart by set and binding.** The CPU backends take
an image's table slot from the binding of its `ImageHandle`. When a
fragment shader's images all sit in one set, slot = binding (descriptor
arrays included). When they span several sets, the compiler runs
`atrium_spv_ir::assign_cpu_image_slots` after translating (CPU tiers
only; the rdna4 path is not touched): each distinct `(set, binding)`
gets slot k, its place in sorted order, and its handles are rewritten to
set 0, binding k. A descriptor array beside an image of another set has
no such layout and the module is refused, and so is a module with images
in several sets that holds another stage's entry point beside the
fragment one (the vertex table is still filled by binding). Compiled
blobs carry ABI v6 (`TIER2_SHADER_ABI_VERSION`), so a cached v5 blob,
which reads slot = binding, is never used against remapped slots. The daemon keeps bound images
by `(set, binding)` (binding a set replaces only that set's), runs the
same pass on the shader's own SPIR-V (`Tier2Registry::fs_image_slots`)
and fills slot k from the image the slot names, a zero texel where
nothing is bound; a shader the pass refuses draws nothing. Before this,
images were kept by binding alone, so a second set's binding 1 replaced
the first set's (Ludus's shadow map at set 0 binding 1 beside its
material set 1 bindings 0 to 4).

**A read at an explicit LOD follows the sampler's mipmap mode.** The
`_lod` helpers (2D, 2D array, cube; an implicit LOD reaches them as an
explicit one) clamp the LOD to the sampler's `[minLod, maxLod]`, then a
LINEAR sampler (`SamplerDesc::mip_linear`, from `mipmapMode`) blends the
two levels the LOD lies between by its fraction and a NEAREST one reads
the nearer (level `ceil(lod + 0.5) - 1`, so a half rounds down, as
Vulkan has it). A LOD past the last level reads the last level, as Vulkan
clamps it to `levelCount - 1`; before, it read level 0, and a LINEAR
sampler was read as NEAREST (Ludus's finish textures far off).

**A discarded fragment changes nothing.** The CPU fragment ABI has no
discard result, so on the CPU tiers the frontend lowers `OpKill` and
`OpTerminateInvocation` to a store of `FS_DISCARD_DEPTH_BITS` (a NaN
no arithmetic makes) to `out_depth`, through the FragDepth variable or
one it makes for the purpose, then a return (ABI v7). The daemon reads
whether a fragment shader can discard from its own SPIR-V
(`Tier2Registry::fs_discards`). Such a draw takes the per-pixel path,
with no span, SIMD, constant-colour, rect or texture-blit fast path,
and tests and writes depth and stencil after the shader runs, against
the interpolated depth unless the shader writes its own. A fragment
whose `out_depth` holds those bits writes no colour, depth or stencil;
points, lines and the full-screen fill drop it too. The 2x2 probe runs
that record derivatives write their own lanes' outputs, so the real
call starts again from zeroed colour and the interpolated depth. Before,
a discard was only a return: its depth was already written (early Z),
and the zeroed colour was stored. `OpDemoteToHelperInvocation` sets the
same mark and runs on, so its derivatives stay good; beside a
gl_FragDepth output, whose later store would clear the mark, it is
refused. `gl_HelperInvocation` still reads false. The CPU tier has no
occlusion queries, so no sample count can see a discarded fragment.
The cut-out tie rule agrees with the reference: a shader discards
where alpha < cutoff and fresco-3d keeps alpha >= cutoff, both
sampling at `u * w - 0.5`.

**Uniform and push-constant reads are bounded at compile time.** Loads
from either block carry no runtime check. Instead the frontend works out,
for every access chain into one, the largest byte it can reach (constant
offsets plus each dynamic index at its clamped maximum, through chained
access chains) and refuses the module if that passes
`UNIFORM_BLOCK_RANGE` (16 KiB, the ICD's `maxUniformBufferRange`) or
`PUSH_CONSTANT_RANGE` (128 bytes, `maxPushConstantsSize`), or if it
indexes an unsized array. The host always passes that many bytes: the
bound uniform buffer is padded with zeros (or cut) to 16 KiB for vertex
and fragment shaders alike, the fragment table runs 16 KiB past the
base for each block, and a pass's push constants are padded to 128 bytes from its
start.

## 8. The rasterizer

The other half of the renderer. Self-contained, no SPIR-V
or shader concerns; takes a Tier2Pipeline + draw call +
bound buffers and writes pixels.

### 8.1 Pipeline stages

```
  Index/draw walker  →  Vertex shading  →  Primitive assembly
        →  Clipping  →  Perspective divide + viewport
        →  Triangle setup (edge funcs, bbox, perspective-
                            correct interpolation coefs)
        →  Tiled rasteriser (8×8 or 16×16 tiles):
              interpolate varyings →
              depth test →
              fragment shader call →
              blend →
              colour / depth / stencil write
```

**`Flat` inputs.** The daemon reads which 4-byte varying lanes the
fragment shader takes through `Flat` inputs from its SPIR-V
(`Tier2Registry::fs_flat_lanes`), and keeps the provoking vertex's bits
for them before clipping. At every pixel those lanes get exactly those
bits; the interpolator's value for them is thrown away, so an integer
whose bits are a float NaN or denormal reaches the shader unchanged, also
on the pieces a clipped triangle becomes. The provoking vertex is
Vulkan's first-vertex choice: vertex 3t of list triangle t, vertex t of
strip triangle t, vertex t + 1 of fan triangle t (assembly records where
it sits in the reordered triple as `DrawTriangle::provoking_vertex`), and
the first vertex of a line. `NoPerspective` is still interpolated with
perspective.

**Interpolation keeps constants exact.** A triangle's varyings are kept as
the first vertex's value and the other two's differences from it
(`TriangleSetup::varying_plane`), and each pixel takes
`v0 + p1 (v1 - v0) + p2 (v2 - v0)` with `p1, p2` the perspective-correct
weights of vertices 1 and 2 (`TriangleSetup::perspective`, the same rule
in the eight-lane path). A lane equal at all three vertices is therefore
exactly that value at every pixel and its derivatives are exactly zero,
as llvmpipe's plane equations give. Interpolating `v / w` and dividing
again does not: it rounds a constant by about one part in 10^7, and a
shader that tests a sign against such a lane (a mesh normal lying in the
plane of a flat wall, against the wall's own facing from `dFdx`/`dFdy`)
flipped by rounding over a sixth of a frame
(`rasterizer_r2_constant_varying_stays_exact_under_perspective`). The
eight-lane path computes the same operations in the same order, so it
hands a fragment the same bits as the scalar path
(`interpolation_tests::simd_and_scalar_interpolate_the_same_bits`).

**Vertices are packed to the vertex shader's inputs.** The daemon reads
where the vertex stage's compiled code reads each Location input from its
SPIR-V (`Tier2Registry::vs_inputs`: location, offset, bytes, in Location
order) and packs every assembled vertex to exactly that record: an input
the pipeline gives no attribute is zeros, an attribute narrower than its
input is followed by zeros, and an attribute the shader does not read is
dropped. One zeroed record follows the last vertex. The layout is checked
before it is used (`checked_vs_inputs`): each input a 32-bit scalar or
vector of one to four components, at its own Location below
`MAX_VERTEX_INPUT_LOCATIONS` (16, the driver's `maxVertexInputAttributes`),
offsets packed in Location order; any other module, or one that does not
translate, gets no layout and its draws are skipped. A client's index
never addresses the packed buffer: assembly writes one record per output
slot (slot `v` of `vertex_count`), and the index only chooses which
source bytes fill it, each read checked against the end of its vertex
buffer (the draw fails past it); the vertex stage is handed slot `v`'s
record for `v < vertex_count` only. Vertices keep the
attribute packing only with no vertex shader bound, where nothing reads
them. Packed by the pipeline's attributes alone, an input with no
attribute (Ludus's mesh normal at Location 8 in a pipeline for meshes
without normals) read the next input's or the next vertex's bytes, and
past the last vertex memory the daemon had not written, so a frame
changed from run to run
(`tier2_backend_an_input_without_an_attribute_reads_zeros`).

**Varyings meet by location.** Each shader packs its own varyings in
location order, so a fragment shader that leaves out one its vertex
shader writes keeps the later ones at other offsets. The rasterizer moves
each vertex's varyings to where the fragment shader reads them
(`place_varyings`); a location nobody writes reads zeros. Shaders with two
varyings at one location (`component`) must still pack alike.

**Varyings are bounded.** A vertex shader's Location outputs and the
reach of a fragment shader's Location inputs are each at most
`MAX_VARYING_BYTES` (256, the driver's 64 components); a module past
either is refused when it is registered. A draw hands the fragment shader
as many lanes as it reads, zero past what the vertex shader wrote, so a
fragment shader reading more than its vertex shader wrote no longer reads
past the block (or through a null pointer). A module the registry can't
translate is refused too, since its bounds can't be read. A Location
input or output whose type has no varying layout (an array or a struct)
is refused by the frontend, so no index into one can reach past the
block. Open: interface blocks with a Location (`out VsOut { ... } o;`)
should be flattened into one varying per member rather than refused.

### 8.2 Performance budget

Aspirational, not blocking on first iteration:

- 1280×800 fullscreen quad with a 50-instruction fragment
  shader: target ~16 ms / frame on an M4 Max single core.
- Multi-thread the tile raster across N cores in iteration
  3; expect ~linear scaling up to memory bandwidth.
- SIMD-vectorise the per-pixel inner loop with `std::simd`
  in iteration 4 (4-wide or 8-wide pixel quads, calling
  the bespoke-backend's SIMD fs entry point).

First iteration is scalar single-thread; the architecture
makes those upgrades drop-in.

---

## 9. ARM64 codegen constraints

Lifted from PPTK's `crates/pptk-codegen-arm64/CONSTRAINTS.md`
(see §13) and adapted for our SSA IR → ARM64 path. These
are the gotchas the PPTK author hit in 100+ debugging
sessions; encoded here so we don't re-hit them.

### 9.1 PSTATE / NZCV semantics

- **Flag-setting forms.** ARM64 has separate ADD / ADDS
  variants; only ADDS updates NZCV. If subsequent code
  reads flags (e.g. via B.cond), the prior arithmetic
  *must* be the `-s` form. The instruction selector
  must track which IR values feed into branches and
  emit flag-setting forms for those producers.
- **Carry-flag polarity.** ARM64 SUBS sets C *inverted*
  from x86. For shader code (no x86 emulation involved)
  this doesn't matter directly, but it bites if we ever
  hand-write a sequence assuming x86 semantics. PPTK had
  to emit `CFINV` after ADDS to compensate; we don't,
  because shader code never has "expected x86 carry."
- **Narrow-register flag updates.** `AND w17, w0, #1`
  doesn't update flags. `ANDS w17, w0, #1` does. The
  selector must use the `-s` form when feeding flags.

### 9.2 Immediate encoding

- **Logical immediates** (used by AND/ORR/EOR) must be
  one of 5334 representable "bit-mask" patterns. Random
  constants don't fit; emit `MOV` to a scratch register
  first.
- **Arithmetic immediates** (used by ADD/SUB/CMP) are
  12 bits unsigned, optionally shifted by 12. Larger
  constants need `MOV` + register form.
- **Load/store offsets.** Unsigned 12-bit scaled by
  element size. Larger offsets need address materialisation.
- The encoder (`pptk asm.rs`) asserts on invalid
  immediates rather than silently truncating. Selector
  must materialise constants before calling encoder.

### 9.3 Addressing modes

- ARM64 has rich addressing modes
  (`[Xn, Xm, lsl #imm]`, `[Xn, #imm]!`, `[Xn], #imm`)
  but the encoder only supports the subset PPTK needed.
  Our selector should prefer the base+offset form for
  simplicity; pre/post-index variants are perf wins for
  loop-carried address increments and can come later.

### 9.4 Branch reach

- B and BL have ±128 MB range (26-bit signed PC-relative).
- B.cond has ±1 MB range (19-bit signed).
- Per-shader `.so` sizes are tiny (<1 MB typically), so
  both fit comfortably. Cross-function calls within the
  same `.so` are direct; calls into `atrium-spv-runtime`
  go through the GOT and have unbounded range.

### 9.5 SIMD lowering

- NEON 128-bit registers `v0`-`v31`. `vec4<f32>` maps to
  one register; `vec3<f32>` uses a 4-lane register with
  the high lane ignored (waste but simple).
- `vec2<f32>` uses the low 64 bits (instructions like
  `FADD v0.2s, v1.2s, v2.2s`).
- Per-lane element selectors (e.g. `OpVectorExtractDynamic`)
  with a non-constant index require `DUP` + lane-extract
  patterns. Constant-index extracts use `MOV.S w_dst, vN.s[i]`.

### 9.6 Encoder gaps to fill

PPTK's `asm.rs` covers the x86 subset 7-Zip needs. For
shaders we additionally need:

- **NEON shuffle/permute** (`TBL`, `TBX`, `ZIP1/ZIP2`,
  `UZP1/UZP2`, `EXT`) — for swizzles like `.xyzw → .wxyz`.
- **NEON dup-from-scalar** (`DUP V, W`) — for splatting a
  uniform value across a vector.
- **Floating-point conversions** (`SCVTF`, `FCVTZS`) —
  int↔float casts in shaders.
- **Reciprocal / reciprocal-sqrt approximations** (`FRECPE`,
  `FRSQRTE` + Newton-Raphson refinement) — for `1.0/x`
  and `inversesqrt`.
- **Min/max/abs** (`FMIN`, `FMAX`, `FABS`) — every shader
  uses these.

Estimated ~1–2 weeks of additive encoder work, layered on
top of PPTK's solid foundation. Not a rewrite.

---

## 10. PC-map sidecar + differential test harness

Two pieces of infrastructure that PPTK's runbook
identifies as their biggest hindsight regret — "should
have had this from day 1."

### 10.1 PC-map sidecar

Every compiled shader `.so` ships with a `.pcmap` sidecar:

```rust
#[repr(C)]
pub struct PcMap {
    pub entries: Vec<PcMapEntry>,
}

#[repr(C)]
pub struct PcMapEntry {
    pub spirv_offset:    u32,   // byte offset into source SPIR-V
    pub host_offset:     u32,   // byte offset into the .so's __text
}
```

Generated by the bespoke backend during instruction
emission (we already know which IR instruction we're
emitting; the IR carries provenance to the SPIR-V offset
that produced it). Cranelift backend generates a less-
precise map (per-function granularity).

When a shader crashes (SIGSEGV, SIGILL) or produces
unexpected pixels, the daemon's crash handler reads the
faulting PC, subtracts the `.so` base, looks up the
`.pcmap`, and reports "shader %s, SPIR-V offset 0x%x"
in the log instead of just a raw PC. PPTK explicitly
wishes they had this from day 1.

### 10.2 Differential test harness

In `atrium-spv-tests`:

```rust
/// Compile a SPIR-V shader through all three backends,
/// run with given inputs, and assert pixel-for-pixel
/// agreement.
fn assert_shader_agrees(
    spirv: &[u8],
    inputs: ShaderInputs,
    tolerance: ColorTolerance,
);
```

Internally:
1. Spawn `atrium-spv-compile` to produce bespoke `.so`
   (if `can_handle` allows).
2. Spawn `atrium-spv-compile` with `--backend cranelift`
   to produce Cranelift `.so`.
3. Walk SPIR-V via the in-process interpreter.
4. Compare outputs.

Disagreement pattern → bug location:
- Bespoke ≠ Cranelift, both = interpreter: **bespoke
  backend bug.**
- Bespoke = Cranelift, both ≠ interpreter: **frontend
  bug** (both production paths inherit the bug from
  shared frontend).
- Bespoke ≠ Cranelift ≠ interpreter: **probably
  multiple bugs** (rare; investigate carefully).
- All three agree: shader works ✓.

This harness IS the project's debugging infrastructure.
Every bug report should be reproducible as a failing
`assert_shader_agrees` test.

---

## 11. Implementation phases

The infrastructure-first ordering reflects PPTK's
hindsight regret. The dependencies are pretty linear
through phase 6; phase 7 (rasterizer) can land in
parallel with phases 3–5.

| Phase | Work | Est. |
|---|---|---|
| **0** | **Infrastructure.** SPIR-V interpreter (~1500 LoC, test-only). PC-map sidecar format + reader. Differential-test harness. Lift PPTK's CONSTRAINTS.md into `docs/spec/tier2-shader-codegen-constraints.md`. Stand up `atrium-spv-ir` crate with the basic types. | 3 wk |
| **1** | `atrium-spv-frontend`: rspirv parse → atrium-spv-ir SSA construction → structured CFG recovery. Tests use the interpreter to verify roundtrip semantics. | 3 wk |
| **2** | `atrium-spv-backend-cranelift`: atrium-spv-ir → cranelift IR → object → ld → .so. Establishes the working-shader-end-to-end demo and the production fallback. End-to-end VM render of a constant-colour fullscreen quad. | 3 wk |
| **3** | `atrium-spv-backend-bespoke` skeleton: linear-scan regalloc + instruction selector + ARM64 emitter (via pptk-codegen-arm64's asm.rs). Initially handles only a narrow op subset (`+`, `*`, constants). Differential tests pass for the supported ops. | 4 wk |
| **4** | x86_64 backend (selector + encoder). Deferrable if FreeBSD-ARM64-only for v1. | 3 wk |
| **5** | ELF object writer (parallel to pptk-macho). Reuse pptk-codegen-common's Reloc enum. | 1 wk |
| **6** | `Tier2Backend` skeleton + `atrium-spv-compile` binary + Portcullis jail setup + cache + dlopen plumbing. | 2 wk |
| **7** | Rasterizer (scalar single-thread, single colour attachment, no depth). End-to-end VM render with a textured triangle. | 3 wk |
| **8** | NEON encoder extensions (§9.6) + SIMD lowering in bespoke selector. 4-wide pixel quads. | 2 wk |
| **9** | Texture sampling (atrium-spv-runtime kernels), derivatives, broaden SPIR-V coverage. Iterative; one Khronos sample at a time. | open |
| **10** | atrium-pkg install-time shader-precompile hook. | 1 wk |

**Phases 0–8: ~24 weeks of focused work** to first end-
to-end render with SIMD. Working tier-2 (Cranelift only,
scalar rasterizer) demo possible at the ~11-week mark
after phases 0+1+2+6+7. Bespoke perf ramps in shader-by-
shader through phases 3, 8, 9.

Without phase 4 (x86_64), ~21 weeks. Worth considering
as the v1 scope, with x86_64 added later when we want
tier-2 on macOS dev hosts outside the VM.

---

## 12. Open questions

- **Bundle x86_64 in v1, or ship FreeBSD-ARM64-only?**
  Saves 3 weeks if deferred. Cost: can't dev-iterate on
  macOS host outside the VM. Probably worth deferring;
  the VM is the production target anyway.

- **Cranelift cache poisoning.** If a Cranelift backend
  bug produces wrong output, the cache holds the wrong
  `.so` until the ABI bumps. Mitigation: tests run
  every CI pass; bugs surface fast. Worst case: bump
  the ABI version even for a Cranelift-only fix to
  invalidate stale caches.

- **PPTK encoder version pinning.** We depend on pptk-
  codegen-arm64 as a path dep (since both are in the
  Atrium tree). When PPTK lands a new release, do we
  pull it in automatically or pin to a known-tested
  rev? Recommend: pin to a sha in our Cargo.toml,
  refresh deliberately.

- **Compute-shader workgroup execution model.** Tier-2's
  rasterizer parallelises across tiles for graphics.
  Compute shaders need their own dispatcher; first cut
  is scalar per-invocation iteration.

- **What does cargo's link line look like?** rustc
  built-in linker, or shell out to system ld? PPTK uses
  the system `ld`. We probably do too — keep the
  toolchain dependency minimal.

- **Validation-layer hostility.** Apps with
  `VK_LAYER_KHRONOS_validation` loaded will probe a lot
  of state. Tier-2 should pass the layer's tests as
  much as possible; worth running CI against it from
  phase 6.

---

## 13. Relationships to other components

- **atrium-vk-icd.** Already routes third-party
  shaders as `id(icd-runtime, *)`. No code changes
  required to start hitting tier-2; the dispatch
  decision is daemon-side.

- **aqueduct-gpu protocol.** No new opcodes for tier-2's
  steady state. Phase 9 may add `READ_BUFFER_FOR_DISPATCH`
  for vkCmdDispatchIndirect.

- **atrium-pkg.** Owns the install-time shader-precompile
  hook (phase 10). Bundle manifest gets a
  `shaders: [...]` array.

- **Portcullis / jails.** `atrium-spv-compile` runs in a
  jail with FS caps for input/output paths only.

- **Tessera.** `/var/atrium/shaders/v{N}/` lives on a
  Tessera-backed volume; cache eviction integrates with
  the standard Tessera GC policy.

- **PPTK.** The pptk project (under `/Users/girivs/src/pptk`)
  provides:
  - `pptk-codegen-arm64::asm.rs` — the ARM64 instruction
    encoder we link as a path dep.
  - `pptk-codegen-common::Reloc` — relocation enum we reuse.
  - `pptk-macho` — Mach-O object emitter; useful for
    macOS dev iteration. ELF emitter (phase 5) is our
    own work but follows the same architectural
    pattern.
  - `CONSTRAINTS.md` — the gotchas catalogue we adapt
    in §9 and `docs/spec/tier2-shader-codegen-constraints.md`.
  - The runbook (`debug/NEXT_SESSION.md`) — read by the
    spec author at design time; supplied the
    infrastructure-first phase 0 ordering, the dual-
    backend oracle insight, and many specific gotcha
    rules. *Not* a runtime dependency.

  We do NOT reuse: the PE loader, the x86→ARM64
  lowering tables, the pinned-register convention, the
  PE-mirror / IAT-shim / segment-handling code, or the
  pptk-lift pipeline. Tier-2's architecture differs in
  having an actual IR and an actual register allocator;
  PPTK's pipeline shape doesn't transfer.

- **Future tier-3 (real GPU).** When native atrium-gpu
  drivers land at D5+, they'll have their own
  shader-compile pipeline (probably HW vendor-specific).
  Tier-2 stays as the universal-compatibility software
  fallback, the way Mesa's llvmpipe stays alongside
  vendor drivers.

---

## 14. What we are NOT building

- A JIT in the renderer process. Period.
- A SPIR-V interpreter in production.
- A general OpenGL ES path.
- A GPU-shaped tile binner with vertex pre-pass. Tier-2
  is a forward immediate-mode rasterizer.
- Vulkan extensions beyond core 1.3 plus what
  atrium-vk-icd already advertises. Ray tracing, mesh
  shaders, video — all out of scope.
- A custom linker. We shell out to system `ld`.
- Sparse memory. Already stubbed at the ICD layer.
- Tier-2 on macOS host for dev iteration in v1 (deferred
  to v1.5 if we ship FreeBSD-ARM64-only).

---

## 15. Status / next steps

Phases 0–7 landed; the stack runs end-to-end through
both backends.  As of 2026-05-21 the compute path
specifically supports:

**Frontend (atrium-spv-frontend):**

- Full SPIR-V interface discovery (entry points, uniforms,
  push-constants, vertex inputs, varyings, descriptor
  bindings).
- BuiltIn dispatch for WorkgroupId, LocalInvocationId,
  GlobalInvocationId, LocalInvocationIndex, WorkgroupSize,
  VertexIndex, InstanceIndex.
- AccessChain with constant-index struct + array walks
  and a single trailing dynamic index into
  RuntimeArray/Array (Op::PtrOffsetDynamic).
- Subgroup ops at `subgroupSize=1`: each workgroup runs
  serially on one CPU thread, so every workgroup contains
  exactly one subgroup of size 1.  All `OpGroupNonUniform*`
  ops lower to trivial expressions at frontend time:
  `Elect`/`AllEqual` → ConstantTrue; `All`/`Any`/`Broadcast`
  /`BroadcastFirst`/`Shuffle*` → source value;
  `Ballot(p)` → uvec4(p?1:0, 0, 0, 0); arithmetic/bitwise/
  logical reductions with `Reduce` or `InclusiveScan` →
  source value; with `ExclusiveScan` → the operation's
  identity element (0 for Add/Or/Xor, 1 for Mul, ~0 for
  And, INT_MAX/MIN for SMin/SMax, +∞/-∞ for FMin/FMax, etc).
  `ClusteredReduce` is rejected.  Real parallelism for these
  ops is a separate later arc (would require dispatching
  multiple invocations per "subgroup" with cross-invocation
  buffering).
- Specialization constants: `OpSpecConstant{,True,False,
  Composite}` are translated to regular constants.  The
  frontend exposes both `translate(spv)` (uses declared
  defaults) and `translate_with_spec_overrides(spv,
  &SpecOverrides)` where `SpecOverrides` is a
  `HashMap<u32 /* SpecId */, u32 /* 32-bit bit pattern */>`.
  Overrides are applied by rewriting the matching
  `OpSpecConstant*` instruction in place and re-tagging it
  as a plain `OpConstant*` before the constants pass.
  `atrium-spv-compile` exposes the mechanism via
  `--spec-const SPECID=VALUE` (repeatable; accepts decimal,
  hex `0x...`, signed `-N`, or float `f:N.N` literals) and
  mixes the overrides into the cache hash when present so
  specialised builds don't collide with the default-value
  build in the cache.  `atrium-spv-loader::ShaderCache` and
  `Tier2Registry` both expose `*_with_spec_overrides`
  variants that route the overrides through to
  `atrium-spv-compile --spec-const` and key the in-process
  registry by the spec-aware hash, so two pipelines
  specialising the same SPIR-V land on distinct
  `Tier2ShaderId`s backed by distinct compiled artifacts.
  Verified end-to-end by a test that runs the same fragment
  shader at two override settings and observes the runtime
  colour change.  `atrium-vk-icd` now parses the `VkSpecializationInfo`
  attached to `VkPipelineShaderStageCreateInfo` and forwards
  every `(constantID, value)` entry on the pipeline-create
  envelope (Tier2ComputeStateBlob's `spec_overrides` field).
  The daemon's session handler retains the original SPIR-V
  per `Tier2ShaderId` so it can call
  `Tier2Registry::register_with_spec_overrides` at pipeline-
  create time without the ICD re-uploading the module.  End-
  to-end verified by a test that dispatches a shader writing
  a `OpSpecConstant uint` to an SSBO under
  `VkSpecializationInfo {0 -> 0xCAFEBABE}` and observes the
  override value land in `ssbo[0]` (vs the SPIR-V default).
  `OpSpecConstantOp` is folded at frontend constant-context
  build time: the sub-opcode + operand-id list is evaluated
  in Rust against the already-resolved constants, and the
  result enters the constants map as a regular constant.
  Supported sub-opcodes cover the set glslang emits for
  arithmetic / bitwise / shift / compare / Select on integer
  spec constants (IAdd, ISub, IMul, S/UDiv, S/UMod, SNegate,
  Bitwise{And,Or,Xor}, Shift{Left,Right{Logical,Arithmetic}},
  IEqual, INotEqual, S/ULessThan{,Equal}, S/UGreaterThan{,Equal},
  Logical{And,Or,Equal,NotEqual,Not}, Select).
- Atomic ops: AtomicIAdd, ISub, IIncrement, IDecrement,
  And, Or, Xor, Exchange, Load, Store,
  CompareExchange, SMin/SMax/UMin/UMax — all lowered to
  ARMv8.1 LSE instructions (LDADDAL, LDSETAL, LDCLRAL +
  MVN-for-AND, LDEORAL, SWPAL, LDSMAXAL/LDSMINAL/
  LDUMAXAL/LDUMINAL, CASAL) so they are race-safe under
  workgroup-parallel dispatch.
- Core bitwise ops: BitwiseAnd/Or/Xor, Not,
  ShiftLeft/RightLogical/RightArithmetic, BitReverse,
  BitCount (SWAR popcount synthesised at IR level).
- Float classification: IsNan (FUnordNe(x, x)) and IsInf
  (FOrdEq(|x|, +∞)) — both synthesised onto the existing
  compare ops.
- Workgroup-shared memory: `StorageClass::Workgroup`
  OpVariables are packed into a per-workgroup scratch
  buffer; the frontend records each var's byte offset
  (`Function::workgroup_var_offset`) and the total size
  (`Function::workgroup_size`).  `aggregate_type_size`
  sizes scalars, vectors, arrays, matrices and structs
  recursively (array lengths resolved from their OpConstant).
  The dispatcher allocates one buffer per worker thread,
  zeroes it per workgroup, and passes its base as the 10th
  cs_main argument (`workgroup_buf`, AAPCS64 stack slot
  SP+8).  Array indexing rides the existing AccessChain +
  Op::PtrOffsetDynamic path.
- Barriers (ControlBarrier, MemoryBarrier) — no-ops: the
  dispatcher runs a workgroup's invocations serially on one
  thread, so the causal order is already total within a
  workgroup and a barrier needs no codegen.
- Storage images: `OpImageRead` / `OpImageWrite` on 2D
  `image2D` bindings.  Both lower to a v1-ABI call into the
  runtime (`atrium_img_read_2d` / `atrium_img_write_2d`)
  through a compute image descriptor table — a SEPARATE
  table from the fragment uniforms table, passed in the X0
  (`uniforms`) cs_main slot: 16-byte helper header +
  8-byte `ImageDesc*` slots.  The bespoke backend stashes
  the table base in callee-saved X19 (helper calls clobber
  caller-saved regs) and spills live V-regs + caller-saved
  int regs across the call; Cranelift's call_indirect
  handles spilling itself.  The dispatcher builds the
  table from images bound either via the direct
  `bind_compute_storage_image` API or via the real Vulkan
  descriptor path (`vkCreateImage` + `vkBindImageMemory` +
  `vkCreateImageView` + `vkUpdateDescriptorSets` +
  `vkCmdBindDescriptorSets` → the `BindDescriptors` FrameOp,
  parsed in `execute_compute_ops` for STORAGE_IMAGE writes).
  Multi-binding SSBO + storage-image co-use works: the
  SSBO base registers (X12..X17) are caller-saved and the
  image-helper `blr` clobbers them, so the lowering
  re-loads each from the descriptor table (X2, itself
  saved/restored) after every image call.
- Atomic storage-image ops: `OpImageTexelPointer` forms a
  raw byte pointer to one texel
  (`data + z*slice_bytes + y*stride_bytes + x*4`, computed
  inline off the descriptor table — no helper call); a
  following `OpAtomic*` then read-modify-writes it.
  `imageAtomicAdd` / `imageAtomicCompareSwap` and friends on
  R32 storage images work this way.  Cross-backend: bespoke
  uses ARMv8.1 LSE for race safety under workgroup-parallel
  dispatch, Cranelift's path lowers to a non-atomic
  load+op+store on the same address (same as its SSBO
  atomics — single-threaded under the Cranelift dispatcher).
- 3D storage images: `image3D` `OpImageRead` /
  `OpImageWrite` route to dedicated 3D helpers
  (`atrium_img_read_3d` / `atrium_img_write_3d`), selected
  by coord-lane count (2 → image2D, 3 → image3D).  The
  image-table helper header doubles to 32 B
  (`read_2d @ #0`, `write_2d @ #8`, `read_3d @ #16`,
  `write_3d @ #24`) and the descriptor base shifts to #32.
  The 3D helper signature passes `z` in W3 and the rgba
  scratch slot in X4 (vs X3 for 2D).  `OpImageTexelPointer`
  with a 3-lane coord folds in `z*slice_bytes` for the
  inline texel-address path.  `ImageDesc` carries `depth` +
  `slice_bytes` (appended after the v1 2D fields).
  `OpImageQuerySize` reads `(width, height [, depth])`
  directly off the `ImageDesc` (fields @ #8 / #12 / #24) —
  no helper call; returns uvec2 for image2D, uvec3 for
  image3D.  Both backends.
- `image2DArray` storage images share the image3D code
  path: a 3-lane coord routes to the 3D helper / texel-
  pointer arithmetic, with the `ImageDesc.depth` field
  carrying the layer count and `slice_bytes` the per-
  layer byte stride.  No additional IR or backend work
  was required — verified end-to-end by a differential
  test that writes (x, y, layer, 1.0) per invocation on
  a 2×2×3 array and reads back identical bytes from both
  backends.
  Mip-level *sampling* (the sampler-side counterpart of
  the storage-image work below) is also wired: `TexDesc`
  carries the same `mip_count` + `mip_descs` shape;
  `atrium_tex_sample_2d_lod(tex, samp, u, v, lod, out)` is
  the new helper (uniforms-table slot #16); the
  `atrium_tex_fetch_2d` helper now also honours its `lod`
  parameter.  `UNIFORMS_DESC_BASE` grew 16 → 24.  Both
  backends route `OpImageSampleExplicitLod` through the
  new helper with the LOD passed in V2 (bespoke) or as
  an extra `f32` call arg (Cranelift).
  `sampler2DArray` (Arc 30) sampling: 3-lane coord routes
  to `atrium_tex_sample_2d_array` (helper @ #24) with the
  layer `f32` in V2 / extra-arg position.  `TexDesc` gains
  `depth` + `slice_bytes` for per-layer addressing.
  `samplerCube` (Arc 31) sampling: 3-lane direction routes
  to `atrium_tex_sample_cube` (helper @ #32); the helper
  does the standard major-axis face selection (+X/-X/+Y/
  -Y/+Z/-Z) and (sc/ma, tc/ma) remap.  Cube/array dispatch
  is by `sampled_image.ty`'s `ImageDimensionality::Cube`
  flag rather than coord-lane count.
  `textureGather(sampler2D, uv, component)` (Arc 32):
  `OpImageGather` lowers to a new `Op::ImageGather`
  emitted by the frontend; both backends route through
  `atrium_tex_gather_2d` (helper @ #40) which fetches the
  four texels around the bilinear footprint and packs the
  chosen channel into a vec4 in GLSL order `{(0,1),(1,1),
  (1,0),(0,0)}`.  Wrap modes honoured; component clamped
  `0..3`.  `UNIFORMS_DESC_BASE` grew 24 → 32 → 40 → 48.
  Array/Cube + ExplicitLod combos (Arc 35): two new helpers
  `atrium_tex_sample_2d_array_lod` (#48) and
  `atrium_tex_sample_cube_lod` (#56) combine the Arc 29
  `pick_tex_mip()` mip-indirection with the Arc 30 / Arc 31
  layer-or-face selection.  Helper-table grew 48 → 64 B;
  `UNIFORMS_DESC_BASE` grew 48 → 64.  Bespoke routes the
  call with a four-source parallel copy (V0=u, V1=v,
  V2=third, V3=lod) staged through scratch V4..V7;
  Cranelift extends the existing `call_indirect` signature
  with two `f32` arg slots.  `texture(sampler2DArray,
  vec3(u, v, layer), lod)` and `texture(samplerCube,
  vec3(dir), lod)` now compile through both backends.
  `Image-Operands::Bias` (Arc 36): GLSL `texture(sampler2D,
  uv, bias)` lowers to `OpImageSampleImplicitLod` with the
  `Bias` image-operand.  The frontend keeps the bias
  (`Op::ImageSampleBias`; the GPU compilers use it as one).
  Each CPU backend adds it to the pixel's implicit level and
  samples there with the `*_lod` helper, which applies the
  sampler's clamp.  The rasterizer works that level out from
  the derivatives of varying lanes 0 and 1, scaled by the
  texture's size, and leaves it in `TexDesc::implicit_lod`.
  **Gap:** it does so only for the texture at binding 0, when
  that has more than one level.  Elsewhere the implicit level
  is 0, so the bias alone is the level.
  **Not supported on the CPU renderer: `gl_SampleMask`.** A
  shader that writes it is refused by name, since the CPU
  backends have no argument for it.  If a real shader needs
  it, it could be a discard when bit 0 is clear.
  Projective texturing (Arc 37): `OpImageSampleProjImplicitLod`
  / `OpImageSampleProjExplicitLod` lower at the frontend with
  `Op::VectorExtract` (per-lane peel) + `Op::FDiv` (per-lane
  divide by the last lane `q`) + `Op::ConstVec` (rebuild the
  smaller coord), then dispatch as a normal sample.  Interpreter
  mirrors the divide.  No new helpers, no backend changes.
  Currently 2D-Proj only (vec3→vec2 coord); cube/3D-Proj
  paths are gated by the unsupported divided-lane-count error.
  `textureQueryLod` / `textureSamples` (Arc 38): both lower
  at the frontend to constants — `OpImageQueryLod` →
  `Op::ConstVec([0.0, 0.0])` (no derivatives, so lod = 0 and
  clamped-lod = 0); `OpImageQuerySamples` → `Op::ConstInt(1)`
  (no MSAA).  Interpreter adds matching `Op::ImageQueryLod`
  + `Op::ImageQuerySamples` short-circuits so all three
  runners agree.  No backend changes.
  Shadow samplers (Arc 40): `OpImageSampleDref{Implicit,Explicit}Lod`
  lower entirely at the frontend with no new runtime helpers
  or backend changes.  The op decomposes into:
    `r       = ImageSample{Implicit,Explicit}Lod(coord)`
    `r0      = VectorExtract(r, 0)`
    `cond    = FOrdLe(r0, dref)`
    `result  = Select(cond, 1.0, 0.0)`
  GLSL's `texture(sampler2DShadow, vec3(s, t, dref))` returns
  scalar f32; vec4 results would require a splat and are
  gated Unsupported for now.  Compare op is LESS-OR-EQUAL
  (the canonical shadow case); other compare modes need a
  SamplerDesc field — wire-format work, deferred.
  ConstOffset / Offset on `OpImageFetch` (Arc 41): pure
  frontend lowering.  `texelFetch(tex, coord, lod, offset)`
  → decompose coord and offset into scalar lanes with
  `Op::VectorExtract`, add lane-wise via `Op::IAdd`, rebuild
  the integer coord with `Op::ConstVec`, then dispatch the
  regular `Op::ImageFetch`.  Backends only know scalar IAdd
  so the lane decomposition is mandatory.  Interpreter
  mirrors the offset application.  Grad image-operand is
  rejected (only for ImageSample anyway).  Sample (MSAA) +
  Offset image operand for `OpImageSample*` are deferred.
  Projective shadow samplers (Arc 42): `OpImageSampleProjDref{Implicit,
  Explicit}Lod` compose Arc 37 (proj divide) + Arc 40 (dref
  compare) at the frontend.  Coord lanes ÷ last lane, sample,
  extract R, FOrdLe vs dref, Select 1.0/0.0.  Interpreter
  mirrors the divide + compare in one arm.  Bespoke also
  passes after the Arc 44 regalloc fix below.
  ConstOffset / Offset on `OpImageRead` / `OpImageWrite`
  (Arc 43): same lane-decomposition pattern as Arc 41's
  `OpImageFetch` path.  Factored into a shared
  `lane_add_int_vec()` helper that all three storage-image
  ops (Fetch / Read / Write) now share.  Bespoke + Cranelift
  both honor the offset; new
  `differential_image_write_const_offset` test verifies a
  `gid + ivec2(1, 0)` write produces a column-shifted output.
  Bespoke dead-vector cleanup fix (Arc 44): the cleanup that
  reclaims lane scalars when a `vectors` entry dies only
  checked whether *another currently-live `vectors` entry*
  referenced the lane.id; a downstream future ConstVec
  consumer hadn't yet emitted, so its reference was missed and
  the lane scalar was freed prematurely.  Added a
  `last_use[lane.id] >= i` guard so any lane with a future
  use stays alive.  Surfaced by the ProjDref pattern where
  `c_one` is shared between a constant_composite `uvq` and a
  later vec4 `pixel = vec4(compare, 0, 0, c_one)`: when uvq
  died (post-extract), pixel hadn't been emitted yet, and
  c_one got freed.
  Logical / Any / All (Arc 46): five missing scalar logical
  opcodes and the two vec-bool reductions now compile via
  pure frontend lowering.
    `OpLogicalAnd(a, b)`     → `INe(BitAnd(a, b), 0)`
    `OpLogicalOr(a, b)`      → `INe(BitOr(a, b), 0)`
    `OpLogicalEqual(a, b)`   → `IEq(a, b)`
    `OpLogicalNotEqual(a, b)`→ `INe(a, b)`
    `OpLogicalNot(b)`        → `IEq(b, 0)`
    `OpAny(v)`               → `INe(fold BitOr  across lanes, 0)`
    `OpAll(v)`               → `INe(fold BitAnd across lanes, 0)`
  The final `INe/IEq` step lifts the i32-backed boolean into
  the bespoke backend's `bools` map so a downstream `OpSelect`
  or branch finds it.  `bvec<N>` types are now accepted in
  `OpTypeVector` by aliasing element kind `Bool` to `U32` —
  same bit layout, no separate bool-vec lane class needed.
  Bit-field ops (Arc 47): `OpBitFieldUExtract`,
  `OpBitFieldSExtract`, `OpBitFieldInsert` compile via pure
  frontend lowering using the existing `LShr` / `Shl` / `AShr`
  / `BitAnd` / `BitOr` / `BitNot` / `ISub` ops.  UExtract uses
  `(base >> offset) & ((1 << count) - 1)`; SExtract uses
  `(base << (32 - offset - count)) >> (32 - count)` with the
  arithmetic right shift sign-extending; Insert uses the
  standard mask-clear / mask-place / OR sequence.  Only 32-bit
  operands in v1.
  Floating-point remainder (Arc 48): `OpFRem` (truncated,
  same sign as `x`) and `OpFMod` (floored, same sign as `y`)
  compile via pure frontend lowering.  Both expand to
  `x - y * round(x / y)` where the rounding op is `FTrunc`
  for FRem and `FFloor` for FMod.  The backends never see a
  native `Op::FRem` from this path; everything goes through
  `FDiv` + `FTrunc/FFloor` + `FMul` + `FSub`.
  Signed integer remainder (Arc 49): `OpSRem` (truncated;
  same sign as dividend) compiles via pure frontend lowering
  as `x - y * (x sdiv y)`, using the existing `Op::SDiv` /
  `Op::IMul` / `Op::ISub`.  `OpSMod` (floored; same sign as
  divisor) is also now lowered at the frontend (Arc 50)
  rather than emitting `Op::SMod` and relying on the
  bespoke's incomplete native arm.  The lowering applies
  the standard sign-adjust on top of SRem, using bit-trick
  computations (`>> 31` for sign bits, `r | -r` for nonzero
  detection) so the cond stays in the int/bool pipelines
  the bespoke already handles.
  Runtime-indexed vector access (Arc 51):
  `OpVectorExtractDynamic` and `OpVectorInsertDynamic`
  compile via pure frontend lowering as chains of `Op::Select`
  on statically-extracted lanes.
    Extract(v, idx) → right-fold (idx == k) ? v[k] : acc.
    Insert(v, val, idx) → per lane `new[k] = (idx == k) ? val : v[k]`,
       rebuilt via `ConstVec`.
  Only F32 / I32 / U32 lane types in v1.
  Static composite insert + alias ops (Arc 52):
    `OpCompositeInsert(value, composite, index)` -- pure
       frontend lowering: per-lane `VectorExtract` of the
       source, replace lane `index` with `value`, rebuild via
       `ConstVec`.  Single-level vector inserts only.
    `OpCopyObject(src)` -- aliases the SPIR-V Result Id to
       `src` directly via `id_map`.  No new IR Value, no new
       instruction.
    `OpUndef` -- materializes as `ConstFloat 0.0` / `ConstInt 0`
       per the result type.  Bool maps to int 0.
  Spec-constant LocalSize (Arc 53): `OpExecutionModeId` with
  `LocalSizeId` mode reads three id-ref operands referencing
  resolved specialization constants and folds them to the
  literal `(x, y, z)` LocalSize tuple stored in
  `InterfaceContext::local_sizes`.  Threaded through the new
  `InterfaceContext::build_with_constants()` entry which the
  frontend's main pass uses; the no-constants path stays
  available for callers that don't yet have a constants ctx.
  NOTE (Arc 78): the rspirv 0.13 loader currently refuses
  modules containing `OpExecutionModeId` outright (its
  dispatch table only knows `OpExecutionMode`).  The Arc 53
  branch in `interface.rs` is therefore defensive — it
  lights up only if a future rspirv release admits
  `OpExecutionModeId` into `module.execution_modes`.  Direct
  integration tests would need to bypass rspirv's loader.
  Shadow gather (Arc 54): `OpImageDrefGather` compiles as a
  composition of Arc 32 (`OpImageGather`, component=0) +
  Arc 40 (Dref compare per lane).  Fetches red channel of the
  2×2 footprint via the existing `atrium_tex_gather_2d` helper,
  then per-lane `FOrdLe(gather[k], dref)` + `Select(cond, 1.0,
  0.0)`.  Result rebuilt via `ConstVec`.  No new runtime
  helpers; no backend changes.  Interpreter still doesn't
  know the Dref-Gather opcode (it reports Unsupported), so
  the test runs bespoke + cranelift agreement only.
  F16 round-trip quantization (Arc 55): `OpQuantizeToF16`
  compiles via pure frontend lowering as
  `Bitcast(u32, x) & 0xFFFFE000`, then `Bitcast(f32, ...)`.
  Drops the bottom 13 bits of the f32 mantissa to match f16's
  10-bit mantissa width.  Truncating round; IEEE 754 round-
  to-nearest-even is not implemented.  Values outside f16
  dynamic range are NOT clamped to ±Inf.  Real shaders use
  QuantizeToF16 mostly for mediump round-trip compat, which
  truncation already captures for in-range values.
  Spec-constant dispatcher fix (Arc 56): the
  `translate_spec_constant_op()` sub-opcode literal table
  had a one-off in the Logical/Select range — 167/168/169 were
  mapped to LogicalEqual / LogicalAnd / LogicalNot.  Per the
  SPIR-V spec the correct mapping is 164=LogicalEqual,
  165=LogicalNotEqual, 166=LogicalOr, 167=LogicalAnd,
  168=LogicalNot, 169=Select.  A spec-const
  `LogicalAnd(false, false)` would previously dispatch to
  LogicalEqual and return 1 (wrong; expected 0).  Select via
  spec-const ternary was unreachable (mapped at `169169`).
  Width-conversion ops (Arc 57): `OpSConvert` /
  `OpUConvert` / `OpFConvert` are accepted at the frontend
  via a zero-cost `id_map` alias when source and result
  types match (v1 supports only 32-bit scalars, so this is
  the only legal case here).  Width-changing conversions
  (f16↔f32, i64↔i32) are rejected with a clear `Unsupported`
  diagnostic rather than falling through the catchall.
  Debug-info opcodes (Arc 59): `OpLine`, `OpNoLine`,
  `OpName`, `OpMemberName`, `OpSource{,Continued,Extension}`,
  `OpString`, and `OpModuleProcessed` are now silently
  ignored.  Most are module-level and never reach the
  function translator, but `OpLine`/`OpNoLine` can appear
  *between* real instructions inside function blocks when
  glslang is invoked with `-g`; previously these would die
  in the catchall.
  Block terminators (Arc 60): `OpUnreachable`, `OpKill`,
  `OpTerminateInvocation` all lower as `Op::Return`.
  Unreachable was a real catchall failure for any shader with
  an unreachable default case; Kill / TerminateInvocation
  are fragment-discard ops we don't have a true pipeline
  path for in v1, so a quiet Return is the pragmatic mapping
  (the caller's output buffer contains whatever the shader
  wrote prior to the discard).
  Cranelift `Op::SMod` correctness (Arc 63): the dead-code
  Cranelift backend path for `Op::SMod` was using `srem`
  (truncated, same sign as dividend) — SRem semantics, not
  SMod's floored remainder.  Effectively unreachable since
  Arc 50 lowers OpSMod with the sign-adjust at the frontend,
  but fixed in-place so hand-crafted IR modules that emit
  `Op::SMod` directly compute the correct floored result.
  Bespoke still has no native `Op::SMod` arm at all (relies
  on the frontend lowering); that's deferred.
  `OpAtomicCompareExchangeWeak` (Arc 64): aliased to the
  existing `OpAtomicCompareExchange` handler.  The "weak"
  qualifier permits spurious CAS failure in SPIR-V semantics,
  but every architecture we target (LSE CAS on ARM64; lock
  cmpxchg on x86_64) provides a strong CAS, so both opcodes
  route to the same `Op::AtomicCompareExchange` IR variant.
  Fragment helper-invocation ops (Arc 65):
    `OpDemoteToHelperInvocation` — no-op at the frontend.
       (Real GLSL semantics keep the invocation running but
       drop its writes; Tier-2 has no helper-invocation
       pipeline state to model.)
    `OpIsHelperInvocationEXT` — lowers to `Op::ConstInt 0`
       (false; Tier-2 has no helpers in its serial
       dispatcher).
  Closes another catchall failure path for shaders that use
  fragment-derivative-aware control flow.
  Sampler-side HDR formats (Arc 66): two new `TexFormat`
  variants are accepted by `fetch_texel_impl`:
    `TexFormat::R32Float = 3` — single-channel f32; goes into
       the R lane, G/B=0, A=1.  Common for depth textures,
       HDR luminance, and scalar data textures.
    `TexFormat::Rgba32Float = 4` — 4×f32 IEEE 754;
       byte-exact round-trip per channel.  Common for HDR
       colour render targets, intermediate buffers, and data
       textures.
  Both formats bypass the u8-unorm clamping path entirely
  (negative + out-of-range values are preserved exactly).
  Two new runtime unit tests pin the round-trip.
  Two-channel + HDR-half formats (Arc 67):
    `TexFormat::Rg8Unorm = 5` — 2×u8 unorm (2 bytes/texel).
       Channel order R,G; B=0, A=1.  Used for normal maps,
       motion vectors, screen-space UVs.
    `TexFormat::Rgba16Float = 6` — 4×f16 IEEE 754 (8 bytes
       /texel).  Decoded to f32 on read via a tiny inline
       converter that handles ±0, Inf, and NaN.  Denormals
       flush to zero (matches the common GPU mediump
       behaviour).  Used for HDR colour render targets.
  Three new unit tests cover both formats end-to-end + the
  f16→f32 converter's special-case branches.
  sRGB texture formats (Arc 68):
    `TexFormat::Rgba8Srgb = 7` — 4×u8 sRGB.  Identical wire
       layout to `Rgba8Unorm` but R/G/B go through the
       sRGB→linear de-gamma curve on read; A stays linear.
    `TexFormat::Bgra8Srgb = 8` — same but BGRA channel
       order, matching Vulkan `VK_FORMAT_B8G8R8A8_SRGB`.
  De-gamma uses the standard sRGB transfer function:
    `c_lin = c / 12.92`              if `c ≤ 0.04045`
    `      = ((c + 0.055) / 1.055)^2.4`   otherwise
  Inline (no LUT) — branch-light and lets the shader
  compiler's vectoriser keep working.  Two new unit tests
  cover the curve at boundary (linear-piece) and mid-range
  values, plus the alpha-stays-linear guarantee.
  Single / two-channel half-float (Arc 69):
    `TexFormat::R16Float = 9` — 1×f16 (2 bytes/texel).
       Decoded into R lane; G=B=0, A=1.  Common for depth-
       buffer reads in tone mapping, low-precision masks,
       per-pixel scalar HDR data.
    `TexFormat::Rg16Float = 10` — 2×f16 (4 bytes/texel).
       Decoded into R,G; B=0, A=1.  Common for motion
       vectors, screen-space UV offsets, 2-channel HDR
       data.
  Both reuse the inline `f16_to_f32` converter from Arc 67.
  Sampler-side `TexFormat` enum now covers 11 variants
  (Rgba/Bgra/R 8-Unorm, R/Rgba 32-Float, Rg 8-Unorm, Rgba 16-
  Float, Rgba/Bgra 8-Srgb, R/Rg 16-Float).
  16-bit depth-buffer format (Arc 70):
    `TexFormat::R16Unorm = 11` — 1×u16 unorm (2 bytes/texel).
    Decoded as `r = value / 65535.0` into the R lane; G=B=0,
    A=1.  0x8000 reads as ≈0.5, 0xFFFF as exactly 1.0.  The
    classic 16-bit depth-buffer format — common for shadow
    maps, depth-peeling intermediate buffers, and any pass
    that needs a tighter depth range than D24/D32 affords.
  Storage-image formats expansion (Arc 71): two new
  `StorageFormat` variants mirror common Vulkan compute uses.
    `StorageFormat::R32Uint = 3` — 1×u32 (4 bytes/texel).
       Read into R lane via `f32::from_bits`, write via
       `to_bits` — the shader carries the integer through
       `OpBitcast`.  Used for visibility buffers, atomic
       counters, any 32-bit per-pixel integer storage.
    `StorageFormat::Rgba16Float = 4` — 4×f16 (8 bytes/texel).
       Round-trips through the same `f16_to_f32` /
       `f32_to_f16` converters used by the sampler side.
       Common for HDR intermediate render targets in compute
       pipelines.
  Adds `f32_to_f16` inline: round-to-nearest-even on the
  dropped 13 mantissa bits, saturates out-of-range finite
  values to ±Inf (matches GLSL `packHalf2x16`), flushes
  denormals to zero, propagates Inf / NaN.
  Three new unit tests pin u32 bit-pattern round-trip,
  Rgba16f vec4 round-trip, and `f32_to_f16` boundary cases.
  End-to-end Rgba32Float fragment-shader test (Arc 72):
    `texture_sample_rgba32f_exact_roundtrip` builds the same
    1-tap shader the centre-RGBW test uses but with a 1×1
    `Rgba32Float` texture carrying HDR values (-3.14, 0,
    25.5, 1e-6).  Exact bit-for-bit round-trip across all
    three runners — proves the new wire format value reaches
    end-to-end through compiled SPIR-V.
  ICD `bpp_for_vk_format` fix (Arc 73): the existing
  bytes-per-pixel table in `atrium-vk-icd` was a hand-typed
  numeric-literal map with several errors — `100 => 8` but
  `VK_FORMAT_R32_SFLOAT` is 4 bytes; `106 | 109..=124 => 16`
  swept in formats as varied as `R16_SFLOAT` (2 bytes) and
  `D32_SFLOAT_S8_UINT` (5 bytes).  Rewritten against
  `ash::vk::Format` constants so the dispatch goes through
  symbolic names; covers 1-, 2-, 3-, 4-, 6-, 8-, 12-, and
  16-byte rows.  Pinned by a new unit test
  `bpp_for_vk_format_matches_spec` that walks 18 formats
  spanning the depth-stencil + sRGB + HDR families.  ICD
  test count 36 → 37.
  `Op::SampledImageQuerySizeLod { image, lod }` is emitted
  by the frontend for `OpImageQuerySizeLod`.  Both backends
  read TexDesc.width @ #8 / height @ #12 directly off the
  X1-anchored uniforms table -- no helper call.  The LOD
  operand is captured for liveness but ignored at codegen
  (single-mip TexDesc); real multi-mip would indirect
  through `mip_descs[lod]`.
  Pixel-quad derivatives (Arc 33): `OpDPdx` / `OpDPdy` /
  `OpFwidth` (+ Fine / Coarse variants) lower at the frontend
  to a zero of the result type (no 2×2 quad in the
  dispatcher).  Shaders that defensively use derivatives
  compile; sampler implicit-LOD continues to collapse to
  mip 0.  Real quad dispatch is a dispatcher refactor and
  is deferred.
  MVP scope: Rgba8Unorm / R32Float / Rgba32Float.  Mip-
  level storage images are supported via `OpImageRead` /
  `OpImageWrite` with `Image-Operands::Lod`: the runtime
  carries `mip_count` + `mip_descs` (pointer to a per-mip
  `ImageDesc` array) on the base descriptor; four new
  helpers (`atrium_img_read_2d_lod` / `..._write_2d_lod` /
  `..._read_3d_lod` / `..._write_3d_lod`) indirect through
  `mip_descs[lod]` when `lod < mip_count`.  The image-table
  helper header grew 32 → 64 B; both backends emit the
  shifted helper-offsets + extra Lod register
  (W3 / W4 / X4 / X5 depending on dim × lod).
- GLSL.std.450 ExtInst dispatch for: FAbs, SAbs, Floor,
  Ceil, Trunc, Fract, FSign, FMod, Sqrt, InverseSqrt,
  FMin, FMax, FClamp, FMix, Step, SmoothStep, Length,
  Distance, Normalize, Reflect, Cross, Sin, Cos, Tan,
  Exp, Exp2, Log, Log2, Pow, Atan, Asin, Acos, Atan2,
  Sinh, Cosh, Tanh, Asinh, Acosh, Atanh,
  SMin, UMin, SMax, UMax, SClamp, UClamp,
  FindILsb, FindSMsb, FindUMsb,
  NMin, NMax, NClamp, PackHalf2x16, UnpackHalf2x16.
  PackHalf2x16/UnpackHalf2x16 lower to the ARM FCVT
  half-precision instructions on the bespoke backend
  (f16 is internal to the op — never an IR type); they
  are bespoke-only, since Cranelift's aarch64 backend does
  not ISLE-lower f16 conversion.
  Sin/Cos/Tan use Horner-form Taylor on a range-reduced
  argument (x → x_red ∈ [-π/2, π/2] mod π, with (-1)^k
  parity sign), so the full real line is accepted at ~6
  ULPs near the reduced domain.  Exp/Exp2 use 5-term
  Horner-form Taylor on a fractional residual (r ∈
  [-0.5, 0.5]) combined with IEEE-754 exponent
  reconstruction (Op::Bitcast f32↔i32 + Op::Shl).
  Log/Log2 use Mineiro-style mantissa-split + 1 FDiv
  rational approximation (~4e-4 relative error). Pow
  is just Exp2(y * Log2(x)).  Atan uses a 6-coefficient
  Horner minimax on [-1, 1] with reciprocal range
  reduction (sign(x)*π/2 - atan(1/x) when |x|>1), so
  the full real line is accepted at ~5e-7.  Asin =
  Atan(x / sqrt(1-x²)); Acos = π/2 - Asin.
  Atan2(y, x) = Atan(y/x) + quadrant bias (±π or 0
  selected on sign(x) × sign(y) via Op::Select); the
  x=0 case rides through Atan's reciprocal branch.
  Sinh/Cosh/Tanh decompose into Exp(x) ± Exp(-x);
  Asinh/Acosh/Atanh into Log(x + sqrt(x²±1)) or
  0.5·Log((1+x)/(1-x)).  SMin/UMin/SMax/UMax/SClamp/UClamp
  lower to Op::Select on the corresponding signed or
  unsigned ordered compare (SLt/ULt/SGt/UGt).
  FindILsb/FindSMsb/FindUMsb lower to new IR Op::Clz +
  Op::Rbit (ARM64 CLZ/RBIT, Cranelift clz/bitrev) with
  Select guards for the x=0 and x<0 corner cases.
  NMin/NMax/NClamp alias to FMin/FMax/FClamp; the IEEE
  754-2008 NaN-suppression semantic (NMin(NaN, x) = x)
  is deferred -- workloads that need it can lower to
  FMINNM/FMAXNM in a follow-up.

**Bespoke backend (atrium-spv-backend-bespoke):**

- Single-pass ISel + linear-scan regalloc, scalar f32 +
  i32 + NEON-packed vec4f.
- Compute calling convention with 1–6 SSBO bindings via a
  descriptor-table prologue (X16, X17, X13, X14, X15, X12
  pre-loaded from X2).
- Op::PtrOffsetDynamic via lsl + add.
- All listed atomics via ARMv8.1 LSE instructions
  (LDADDAL / LDSETAL / LDCLRAL+MVN / LDEORAL / SWPAL /
  LDSMINAL / LDSMAXAL / LDUMINAL / LDUMAXAL / CASAL) so
  they remain correct under the workgroup-parallel
  dispatcher.
- GLSL.std.450 math listed above; vec4 NEON path for
  FAbs/FSqrt/FMin/FMax/FFloor/FCeil/FTrunc, scalar f32 for
  the rest (the synthesised ones ride through the
  underlying primitive ops' existing vec dispatch).
- Architectural perf wins: unused-prologue-NOP truncation
  (–36 bytes per function header in the common case),
  identity-Phi-move peephole, classifier extensions for
  the unary math ops.

**Cranelift backend (atrium-spv-backend-cranelift):**

- Mirror of the bespoke feature set for the fallback
  path; per-lane vec4 via the existing emit_float_unop /
  emit_float_binop helpers.
- Cross-backend differential test framework
  (atrium-spv-backend-bespoke/tests/differential_compute.rs)
  exercises 41 distinct shader shapes for byte-identical
  output, including a real-world histogram and a
  reflect/normalize lighting kernel.

**Host (aqueduct-gpu-host):**

- Tier2Backend workgroup-parallel dispatcher with per-
  binding descriptor-table assembly, per-binding readback,
  and pre-fill API for SSBO inputs.  Workgroups are
  partitioned across `std::thread::available_parallelism()`
  worker threads via `std::thread::scope`; within each
  workgroup the local-invocation loop stays serial so the
  eventual shared-memory + ControlBarrier semantics can be
  layered in cleanly per workgroup.
- Tier2ComputeStateBlob carries `ssbo_binding_count`
  alongside LocalSize.

**ICD (atrium-vk-icd):**

- vkCreateComputePipelines threads LocalSize + SSBO
  binding count from a SPIR-V scan onto the compute
  state blob.
- `ATRIUM_SPV_FORCE_BACKEND` env var pins a specific
  backend for testing + bisecting cross-backend drift.

**Verified workloads end-to-end:**

- Empty + constant-store compute (the floor case).
- Per-pixel parallel writes via gid_x indexing.
- Histogram (atomicAdd into a dynamically-indexed bin).
- Lighting math (length, normalize, reflect, smoothstep).
- Multi-binding SSBO routing across 1–6 bindings.

**Known gaps:**

- (closed 2026-05-21) V-pool exhaustion on chains of 5+
  vec4 ops that share Load-synth lanes.  Fixed via the
  copy-on-extract approach: OpVectorExtract now emits one
  `mov v.16b` (f32) or `mov w` (i32) to copy into a fresh
  register owned by the extract result, removing the
  V-reg aliasing that previously prevented the source
  vec's lanes from expiring.  The copy uses an ORR-form
  move that target cores rename-eliminate (zero-latency),
  so the runtime cost is approximately zero.  The
  vec-lane synth-liveness expire pass then reclaims lane
  V-regs when their TOP Value's last_use has passed.
- The bespoke bool W-pool is 3 slots (W10..W12) with
  recycle-on-ConvertUToF; arbitrary-hole free-list lands
  if real workloads exceed the eager-free pattern.
- Multi-binding cap is 6 (driven by the spare-X-reg
  count); shaders needing 7+ bindings fall back to
  Cranelift.

Phases 8–9 (peephole + perf polish) are iterative; the
next concrete arcs are listed in the Known gaps + section
9.6 (encoder gaps).
