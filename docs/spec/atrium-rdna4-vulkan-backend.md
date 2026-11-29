# Atrium RDNA4 Vulkan backend (native Tier-3, no Mesa)

**Status:** design, 2026-11-03. Decision recorded in `atrium-gpu-abi-v2.md` §13p.
**Scope:** the first real-GPU Vulkan path for Atrium. It targets RDNA4 (GFX12,
the same family as `atrium-gpu-amd`, gpusim and the project's R9700 cloud GPU)
through GPU ABI v2.1, with no Mesa, libdrm or radv code.

## 0. Decision in one paragraph

Atrium already has most of a Vulkan driver: `atrium-vk-icd` turns Vulkan calls
into aqueduct-gpu `FrameOp`s, `aqueduct-gpu-host` runs them on a `Backend`
(Tier-1 tiny-skia, Tier-2 the atrium-spv CPU compiler, Tier-3 MoltenVK on the
Mac), and `RoutingBackend` already moves frames between Tier-2 and Tier-3 and can
certify them by rendering on both and comparing. The native backend is one more
`Backend`, a Tier-3 that drives an RDNA4 GPU through `atrium-gpu-rs` and the
v2.1 ABI, with a shader compiler that reuses the atrium-spv front end and IR.
That keeps one SPIR-V front end for CPU and GPU, makes Tier-2 the semantic
oracle for every GPU result, and keeps the hardware backend native to Atrium. Section 9 covers compiler alternatives.

## Product direction (2026-11-28)

The [delivery plan](atrium-vulkan-delivery-plan.md) sets the implementation order and completion gates for the native graphics and compute stack.

The long-term graphics target is AAA games. The desktop feature inventory
sets the first delivery milestone. As the driver matures, select real game
workloads, record the Vulkan versions, extensions and limits each requires,
and add reproducible cases to the hardware gate. Broaden core and extension
conformance testing alongside that work. Presentation, frame pacing under
load, memory residency and pipeline compilation latency need measurements
from actual games. A successful compute dispatch or an offscreen draw verifies
an earlier step.

Compute is a parallel product goal. General compute uses the same SPIR-V
front end, GIR, native compiler, GPU memory, queues and fences. Start with
storage-buffer dispatch and synchronized readback through the Vulkan loader.
Follow it with vector operations, a reduction and matrix multiplication;
check numerical accuracy and measure transfers separately from execution.
Use those workloads to decide where a small public C runtime with Rust
bindings and tuned numerical libraries earns its place. CUDA or HIP source
and binary compatibility require separate decisions.

For the first RDNA4 integration the jailed Aqueduct executor compiles the
app's compute pipeline and uses the [F6 GPU channel](gpu-app-path-f6.md).
Fresco owns the native device and builds PM4 through the checked command
builder, with a private GPU VM for each connection. The signed executor
requests `gpu.access` for the F6 socket. An ordinary Vulkan app only
needs `graphics = "vulkan"` to send Vulkan work to Aqueduct.

The first worker accepts one 1×1×1 workgroup, one storage buffer at set 0
binding 0 and straight-line 32-bit constant stores. It checks the shader's
write footprint against the bound range. A checked submit acknowledges
completion after F6 returns the matching device fence. The Hostkey gate
seeds the buffer with `0xdeadbeef`, dispatches through the Khronos loader,
invalidates mapped memory and expects 42. The reference and native runs
use identical copies of the client, loader and ICD. Until memory coherence
across submissions is implemented, this gate covers a single dispatch.

The native executor also admits the pinned integrator, exposure and two final colour shaders of the public and redistributable signed-title fixtures, with bounded multi-workgroup dispatches. The validated command stream has two inter-pass compute dependencies and a final host publication. The loader, Aqueduct session, F6 records and simulator image results are covered in the [retained worker acceptance record](fresco-rendering-stack.md#native-executor-admission-for-the-public-two-pass-fixture). The physical R9700 evidence below covers the earlier scalar and graphics profiles.

The Hostkey software control passed all seven guest checks on 2026-11-28.
The Khronos loader used the Atrium ICD from the signed application bundle.
Broker UID 65014 launched a dedicated Tier-2 executor for app UID 50009.
The buffer changed from the specified seed to 42 and the worker exited
cleanly. On the Mac, the CPU backend passed both this compute
workload and the offscreen graphics comparison through the Khronos loader.

The paired Hostkey run used the same installed Vulkan archive (SHA-256
`61479eeb7baaae74b13655284894cf3552770b6f1ed13dc0701fcc3412d613f1`)
for both backends. After the F6 installation the retained guest passed
17/17 desktop checks. The final Tier-2 control passed 9/9. The first R9700
run passed 5/9. Device and pipeline creation and the buffer upload succeeded.
The first submit returned `ERROR_DEVICE_LOST` after the five-second watchdog
expired, with the queue read pointer and fence both at zero. A GPU memory
fault was logged during subsequent recovery. The guest shut down and the
operator verified restoration of both host PCI functions and all bridges.
Inspection found that the F6 path used the simulator form of the completion
command on silicon.

The corrected Fresco service from `f3d6db17bc` ran in JID 1 after reboot.
The desktop passed 17/17, the CPU control passed 9/9 and the physical R9700
passed 9/9 on its first rerun. The app seeded the buffer with `0xdeadbeef`,
submitted one workgroup through the Khronos loader, waited for completion
and read back 42. The native worker recorded F6 fence 1 for one dispatch.
The kernel retired one submission by interrupt and recorded zero queue
hangs. The installed Vulkan artifact hashes matched the failed run, as
did both kernel modules. The operator restored the original host GPU,
audio and bridge drivers and released the shared lock at 20:40:38 IST.
This run verifies the single-dispatch storage-buffer path.

The first application graphics comparison uses `loader_graphics_clear` with
a single-sample offscreen 8×8 RGBA8 attachment. The app binds packed XYZ
vertices, clears blue, calls `vkCmdDraw`, copies to a buffer seeded with
`0xcd`, waits, and reads back through the loader. The Mac Tier-2 reference
contains eight red pixels and 56 blue pixels. The SHA-256 of the 256 tightly
packed bytes is `22ec51fda9d1fbea7289eaa612e9c3b7bdd0bc477cdeab016940c73a99e8df8e`.
The guest software control and R9700 gate compare every byte to this reference.

The RDNA4 worker checks that the vertex shader writes its location-zero XYZ
input and W=1 to Position and that the fragment shader writes a constant RGBA
value to location zero. The F6 service compiles the corresponding GIR stages
and uses a graphics-family queue in the app's GPU VM for rasterization. Once
the hardware fence completes, the service packs logical rows from the physical
attachment into the app's readback buffer. See [the F6 graphics protocol](gpu-app-path-f6.md#offscreen-rgba8-graphics).

The first guest package (`697ffff5`, built from `d5337e697`) installed
successfully and passed all 17 desktop checks after reboot. The guest Tier-2
triangle passed 3/9 checks. FreeBSD's Vulkan loader found the manifest and
rejected the ICD at `vkCreateInstance` with `Undefined symbol "main"`.
The packaged shared library contained the PIE executable startup object
`Scrt1.o`. Its two additional dynamic imports relative to the working compute
ICD were `main` and `__libc_start1`. The client produced no pixels and the
operator released Hostkey with its original GPU and audio drivers bound.
The Mac-built repair archive `3c316336` replaces the ICD with
`9098381916cf7ef8590ed7d6b0ed4dc63f29fdce3e9c4816c4c090b93c57f3fe`.
The shared-library link uses the FreeBSD clang driver and requires symbol
resolution with `-z defs`. The packaging check rejects the first ICD and a PIE
executable, and accepts the repaired ICD and the known working compute ICD.
After the repair, the guest Tier-2 triangle passed 9/9 and the physical
R9700 triangle passed 12/12 on 2026-11-28. All three RGBA8 readbacks
matched byte for byte. The signed app cleared blue and drew eight red pixels
with one non-indexed draw. The isolated RDNA4 worker acknowledged F6 graphics
fence 1. The guest kernel created graphics queue `uq0`, retired its one
submission by end-of-pipe interrupt at sequence 1 / fence 1, and reported
zero faults and hangs. The operator restored the graphics-queue sysctl to 0,
unloaded both modules, and restored the host GPU and audio drivers, empty
overrides and four bridge bindings. Group 1 was released at 21:55:54 IST.

The retained clone has the original logs and full frames in
`/root/atrium-vulkan-control.UTkoCwBg` and `/root/atrium-vulkan-native.fJDgN9Lm`.
On the Mac their captures are `triangle-resume-control-4n7ev725` and
`triangle-repaired-r9700-reul7ub4` under `~/src/vaahana/target/atrium-hostkey-amd64`.
The outer repair staging directory was private. Running the signed-app
installer with umask 022 gave the unprivileged client access to its manifest.

### Building the ICD on Hostkey

Hostkey's Ubuntu host fetches Atrium directly and cross-compiles the FreeBSD
amd64 ICD with the pinned Rust toolchain and Clang/LLD 19. Its private
workspace is `/home/vaahana/atrium-host-build.caNVzjuI`. The sysroot
`guest-sysroot.q8a9YL6J` there contains headers, libraries, CRT objects and
rtld extracted from the immutable guest image through a read-only mount.
FreeBSD reports both the guest kernel and userland as 16.0-CURRENT, ABI
1600031. The kernel is the Atrium build at `456c30b0356c`; the saved base
distribution checksum file identifies an earlier snapshot at `611046b15dbb`.
The sysroot matches the installed world. A preliminary 14.3 SDK compile
served only to check the host toolchain.

The first ICD built on Hostkey with the guest's 16.0 SDK, from Atrium
`0b3a7c8cb`, had SHA-256
`e6dfc6792583d5ed45d17cd2b125d51744ca49d9506352ebf9e91727de160c6b`.
It passed the ELF packaging check. In a paired run on the same disposable
guest disk, both the Tier-2 and physical R9700 runs verified the installed
ICD against that digest. Tier-2 passed 9/9 and the R9700 passed 12/12.
All 256 hardware readback bytes matched both the fresh guest CPU frame and
the Mac reference above. The kernel retired one graphics submission by
interrupt on queue `uq0` at sequence 1, fence 1, with zero faults or hangs.
The host restored `amdgpu` and `snd_hda_intel`, cleared both overrides, and
released group 1 and the host lock at 22:12:02 IST on 2026-11-28.
The Mac captures are `hostbuilt-paired-cpu-i068vjo3` and
`hostbuilt-paired-r9700-os0nbqu7` under `~/src/vaahana/target/atrium-hostkey-amd64`.

On the Ubuntu host, run
`/home/vaahana/atrium-host-build.caNVzjuI/build-icd-fbsd16.sh` to reproduce
the local build. The helper takes the common Hostkey lock, uses the shared
Cargo build cache, and checks the resulting ELF. Its shared-cache output
matched the guest-tested ICD byte for byte.

### Interpolated vertex colour

The smooth-colour profile uses a 28-byte vertex at binding 0. It contains
XYZ float32 at location 0 followed by RGBA float32 at location 1. The vertex shader writes
XYZ with W=1 to Position and passes RGBA through location 0. The fragment
shader reads that smooth input and writes all four channels to the RGBA8
attachment. The native vertex program writes one vec4 per vertex into the
attribute ring. The pixel shader reads parameter zero at the pixel center.

The 8×8 fixture uses screen-space vertices (2,2), (6,2) and (4,6) with
respective vertex colours (224,32,64,48), (32,208,96,176) and (96,64,224,240)
in RGBA8 units. The eight covered pixel centers have barycentric weights in
sixteenths; their expected channels are integers, so the comparison can
require exact bytes. The remaining 56 pixels keep the blue clear colour.
Pixel (3,3) is RGBA (140,77,130,144). The independently calculated full
frame has SHA-256 `00a88b021dae21bcd332499ba66de8cd01df1ec48f8925d01fb700fc5fa2df3d`.
The acceptance gate also compares the guest software and physical readbacks
directly and requires a completed native GFX fence.

At `f07d05293`, the guest CPU passed 9/9. The physical queue retired its
draw and matched the 56 background pixels, but all 32 covered channel bytes
differed. The native fragment compiler's copy coalescer removed four moves
from the interpolated vec4 to the exported vec4 without renaming the
interpolation destinations. The export consequently read unrelated registers.
The coalescer now renames every machine instruction through its shared
operand visitor. A regression verifies that the four exported components
refer to the four interpolation results after the moves are removed.

Hostkey rebuilt commit `eea6f2532` against the guest-derived FreeBSD 16.0
SDK. After reboot the desktop passed 17/17, then the guest CPU passed 9/9
and the physical R9700 passed 13/13 on the same disposable disk. Both
exported 256-byte images match the analytic SHA-256 above. Each of the eight
covered pixels has a distinct RGBA value. The native worker selected the
vertex-colour pipeline, and the kernel retired one draw at fence 1 by
interrupt with zero faults or hangs. The guest released the GPU and powered
off. Hostkey restored `amdgpu` and `snd_hda_intel`, verified the overrides
and bridges, removed the disposable disk and released the shared flock at
22:43:10 IST. The CPU and native raw frames, installed hashes and logs are
in `~/src/vaahana/target/atrium-hostkey-amd64/vertex-eea6-pair-mhvpzrbn`.

## 1. Goals and non-goals

**Goals**

- Run the Vulkan subset Atrium itself uses on RDNA4: fresco-vulkan's
  `HeadlessRenderer` and its SPIR-V bundles, Navigator's rendering, and the
  `atrium-vk-icd` example corpus (`loader_graphics_*` and the compute examples).
- Correctness first, proven three ways (§6): against Tier-2, against the R9700,
  and against gpusim.
- Fit GPU ABI v2.1 natively: fd objects, `VM_BIND`, per-queue fences, sealed
  shared buffers for content-addressed assets, user-mode queues where granted.
- Run inside the GPU broker. In production apps never hold a GPU fd (ABI §4.1),
  so the backend lives in the broker's `aqueduct-gpu-host`, one GPU VM per app.

**Non-goals (V1)**

- Passing the full Vulkan CTS. The bar is the subset's own tests plus Tier-2
  cross-checks; CTS groups are adopted as the subset grows.
- Any GPU family other than RDNA4. Other generations are separate backends.
- OpenGL, OpenCL, video decode, ray tracing, mesh shaders, sparse resources.
- Render-target compression (off in ABI 2.1 §5.3).

## 2. Where it sits

```
app ──Vulkan──▶ atrium-vk-icd ──FrameOps (aqueduct-gpu)──▶ broker: aqueduct-gpu-host
                                                             RoutingBackend
                                                  ┌──────────────┴──────────────┐
                                             Tier-2 (CPU)                 Tier-3 native (this doc)
                                        atrium-spv → aarch64              atrium-spv → RDNA4 ISA
                                                                          + PM4 command blobs
                                                                                 │
                                                                    atrium-gpu-rs (ABI v2.1)
                                                                                 │
                                                          /dev/atrium/gpu  (atrium-gpu-amd | gpusim)
```

New crates:

| Crate | Job |
|---|---|
| `atrium-rdna4-isa` | Instruction encodings and operand classes for GFX12, **generated** from AMD's machine-readable RDNA4 ISA (XML) at build time. Assembler and disassembler. No hand-written encoding tables |
| `atrium-rdna4-compiler` | atrium-spv IR → RDNA4 machine code (§3) |
| `atrium-rdna4-cmd` | Command-blob builder: PM4 packets, register state, resource descriptors, barriers (§4) |
| `aqueduct-gpu-host::tier3_rdna4` | The `Backend` impl: resources to BOs, `FrameOp`s to blobs, submit, fences, present (§5) |
| `atrium-rdna4-oracle` | Test harness that runs the same compiled shaders and blobs on the R9700, on gpusim and on Tier-2, and compares (§6) |

`atrium-spv-frontend` and `atrium-spv-ir` are shared with Tier-2 unchanged,
except for additions both backends need (for example subgroup ops).

## 3. Shader compiler

> **2026-11-04:** the compiler core is now layered: frontend IR → a shared,
> target-independent GPU IR (GIR) → one machine layer per GPU architecture.
> See [`atrium-gpu-ir.md`](atrium-gpu-ir.md). Steps 2–4 below move into GIR;
> steps 5–9 are the RDNA4 machine layer. GIR milestones G1–G3 replace M1.

The compiler is about 70% of the work. The plan is to own it, built on the
atrium-spv IR (structured CFG, SSA, per-invocation semantics), and to write the
parts that are easy to get subtly wrong against the generated ISA tables from
day one.

Pipeline:

1. **Front end (shared).** SPIR-V → atrium-spv IR via `atrium-spv-frontend`.
2. **GPU lowering.** Resource access becomes descriptor loads plus buffer and
   image instructions; builtins (invocation ids, frag coord) become their RDNA4
   input registers; push constants become user SGPRs.
3. **Uniformity analysis.** Decide which values are the same across the wave.
   Uniform values live in scalar registers (SGPRs) and use the scalar unit;
   the rest live in vector registers (VGPRs). Wrong answers here are silent
   corruption, so the analysis is conservative and checked by the oracle.
4. **Control flow.** The IR's structured CFG maps onto the execution mask:
   divergent `if`/loops save, narrow and restore `EXEC`; uniform branches use
   scalar branches. Wave32 is the default (GFX12's native width for graphics).
5. **Instruction selection** into a machine IR typed by register class.
6. **Register allocation.** Linear scan on SSA, separate SGPR and VGPR classes,
   spilling to scratch. Occupancy (waves per SIMD) is reported to the command
   builder.
7. **Wait insertion.** Memory and scalar-load results arrive asynchronously and
   need explicit waits before use. GFX12 splits these into separate counters
   (loads, stores, samples, BVH, scalar/constant loads, LDS). AMD's XML gives
   every instruction's functional group (`VMEM`/`BUFFER`/`SAMPLE`/`SMEM`/
   `DATA_SHARE`/...) but **not** its counter effects, so the counter model is a
   small, reviewed table keyed by functional group and memory direction, written
   from the RDNA4 ISA guide and checked instruction class by instruction class
   with R9700 microtests (§6). The pass computes minimal waits from that table,
   never from rules scattered through the compiler.
8. **Hazard pass.** Required NOPs and ordering from the ISA guide's hazard
   section, kept as one table next to the counter model (the XML does not carry
   hazards either).
9. **Encode** with `atrium-rdna4-isa`, emitting a shader binary plus metadata
   (register counts, scratch, LDS, user-SGPR layout).

**Host architecture.** The compiler and command builder are pure Rust and run on any host, so the oracle harness runs on the x86_64 box. Tier-2 runs there too: on x86_64 hosts it compiles through the Cranelift backend (`Target::X86_64Linux` / `X86_64FreeBSD`, x86-64-v3 baseline), while the bespoke backend stays aarch64-only. On x86_64 the Tier-2 differential suites compare the SPIR-V interpreter against Cranelift and keep their pinned values; the bespoke-vs-Cranelift comparison runs on arm64 hosts (the Mac).

**Graphics stages.** RDNA4 has no legacy vertex-shader hardware path: all
geometry runs as NGG primitive shaders, which export positions and primitives
themselves. The compiler therefore emits the vertex stage as an NGG shader
(vertex-only, no geometry amplification in V1). This is the largest graphics
item after the compiler core and is scheduled after compute (§7).

**Fallback for the core.** If register allocation or scheduling quality blocks
progress, LLVM's AMDGPU backend can be fed from the same IR (license:
Apache-2.0 with LLVM exception, accepted by `LANGUAGE-POLICY.md` for Slang). It
is a C++ dependency we prefer to avoid, not a forbidden one.

## 4. Command generation

`atrium-rdna4-cmd` builds the opaque blob that ABI §5.7 executes by reference:

- **PM4 packets** for state, dispatch (`DISPATCH_DIRECT`/`INDIRECT`), draw,
  cache flushes and releases, and timestamp writes.
- **Register state** from AMD's MIT-licensed GFX12 register headers, wrapped in
  typed setters. Context state is built per pipeline once and re-emitted only
  when it changes.
- **Resource descriptors** (buffer, image, sampler) built in a descriptor BO
  bound into the app's GPU VM; shaders load them with scalar loads.
- **Images** use GFX12 swizzle modes chosen per usage; no compression metadata
  (ABI §5.3).
- **Barriers** map Vulkan pipeline barriers to the minimal cache flush and
  invalidate set. Unknown or unhandled barrier kinds are errors, not no-ops
  (the Tier-2 review found silent `_ => {}` arms; this backend must not repeat
  that).

The blob never contains a CPU pointer or a kernel-owned address; everything is a
GPU VA in the app's VM, which the kernel validates (ABI §5.12).

## 5. The Backend impl

`tier3_rdna4` implements `aqueduct-gpu-host::Backend`:

- One GPU VM and queue set per aqueduct session (app), created on the broker's
  client context; quotas come from the app's jail (ABI §4.2).
- Buffers and images are BOs; uploads go through a staging BO and a copy, or a
  CPU mapping where the heap allows.
- Shader bundles that are public content (Fresco's, engine shaders) are compiled
  once, stored in sealed BOs keyed by content hash and shared read-only across
  VMs (ABI §5.13), subject to the proven-possession rule.
- `submit_frame` builds one blob per frame and submits it; completion is a
  syncobj point folded into the broker's kqueue loop.
- `present` hands the target BO to the display by fd (ABI §7).
- `measured_gpu_time_s` comes from blob timestamps calibrated with
  `CLOCK_CALIBRATE` (ABI §5.15), feeding the router's cost model.
- On device lost (ABI §10) the backend reports it; `RoutingBackend` falls back
  to Tier-2 for the affected sessions and rebuilds GPU state when the device
  returns.

## 6. Testing: three oracles

Every GPU test is a **case**: SPIR-V (or a frame of `FrameOp`s), input data, and
expected output. Each case runs on up to three targets:

| Oracle | Proves | When |
|---|---|---|
| **Tier-2** (CPU) | The GPU result is *semantically* right. Same front end, independent backend | Every run |
| **R9700** (silicon) | Our ISA and command blobs do what we think on real hardware | Whenever the shared card is free |
| **gpusim** | Regression, fast and deterministic, available all the time | Every run |

The loop:

1. **Golden capture on the R9700.** When the card is free, the harness runs the
   whole case corpus on it and records, per case: the compiled binary hash, the
   blob hash, output bytes, and timestamps. These goldens are committed to the
   repo (`tests/rdna4/golden/`).
2. **gpusim must match the goldens.** The same binaries and blobs run on gpusim.
   Any mismatch is filed as a gpusim bug (or a capture bug) and fixed in gpusim,
   so the model converges on the silicon.
3. **When the card is busy,** CI runs everything on gpusim and Tier-2 against the
   committed goldens. A compiler change that alters a binary hash re-runs the
   case on gpusim; it is re-captured on the R9700 at the next free slot.
4. **ISA microtests.** Generated from the ISA tables: each instruction class is
   exercised with edge inputs on the R9700, and the recorded results become
   gpusim's instruction-semantics tests. This is the main mechanism for making
   gpusim execute RDNA4 encodings faithfully rather than approximately.

**Transport to the R9700.** The box runs Ubuntu on x86_64, and the provider offers IPMI, so Atrium can later be booted on it natively. Two phases:

- **Now — Ubuntu with the stock amdgpu driver:** the harness uses the amdgpu kernel
  interface only as a way to run our blobs and read back results. It tests the
  compiler and command generation, not our kernel driver. This is test
  tooling and never ships.
- **Later — Atrium booted natively over IPMI, with `atrium-gpu-amd`:** once Atrium runs on x86_64 (it has only been tested on arm64 so far), the same harness runs through ABI v2.1 and
  also tests the kernel driver on silicon (firmware loaded locally; ABI §13m
  only blocks *redistribution*).

## 7. Milestones

| # | Milestone | Exit criterion |
|---|---|---|
| M0 | **Ground work.** Inventory the Vulkan subset ([done: `rdna4-vulkan-subset.md`](rdna4-vulkan-subset.md)); ISA tables generated from AMD's XML ([done: `atrium-rdna4-isa`](../../atrium-rdna4-isa), encoder/decoder round-trip over 6,128 base forms) from fresco-vulkan, Navigator and the ICD examples; generate `atrium-rdna4-isa` from the ISA XML with an assembler/disassembler round-trip test; oracle harness skeleton on gpusim and Tier-2; R9700 transport working | Subset list committed; a hand-assembled shader runs on gpusim and the R9700 with matching output. **R9700 half met 2026-11-04:** `write_42` (hand-assembled, our own PM4) ran on the R9700 and matched; GC base 0x1260 confirmed (`atrium-rdna4-oracle/golden/`). gpusim half waits on its RDNA4 shader core |
| M1 | **First compute.** Storage-buffer compute shaders (fill, saxpy, reductions) compiled from SPIR-V and dispatched through `tier3_rdna4` | Matches Tier-2 and R9700 goldens |
| M2 | **Compiler breadth.** Divergent control flow, loops, LDS, atomics, subgroup ops, spilling; the `atrium-spv-tests` corpus as cases | Corpus green on all three oracles |
| M3 | **Images and samplers** in compute | Texture fetch and sample cases green |
| M4 | **Graphics.** NGG vertex stage, fragment shaders, rasteriser state, blending, depth | fresco-vulkan `HeadlessRenderer` renders a frame matching Tier-2 |
| M5 | **In the broker.** (Native runs on the R9700 need Atrium's x86_64 port.) `RoutingBackend` uses `tier3_rdna4` as Tier-3 on Atrium; present by fd; device-lost fallback to Tier-2 | frescod composites a desktop on gpusim and (with FreeBSD on the box) on the R9700 |
| M6 | **Performance.** Scheduling, occupancy tuning, pipeline caching in sealed BOs | Measured against the router's cost model |

Dependencies: M0–M3 need only `atrium-gpu-rs` on the v2.1 header and gpusim.
M5 needs the `atrium-gpu-amd` isolation fixes (ABI §17 steps 2–3).

## 8. Risks

1. **Compiler correctness.** Uniformity, `EXEC` handling and wait insertion fail
   silently. Mitigated by the three oracles and by deriving waits and hazards
   from the generated ISA tables.
2. **gpusim fidelity.** If gpusim interprets RDNA4 loosely, compiler bugs and
   model bugs look alike. Mitigated by the ISA microtests and golden capture
   (§6); until gpusim is calibrated, R9700 results win every disagreement.
3. **R9700 availability.** It is shared. Goldens make the card a periodic
   calibrator rather than a CI dependency.
4. **NGG complexity.** Mitigated by doing compute first and limiting V1
   geometry to vertex-only NGG.
5. **Breadth before usable workloads.** Use the delivery plan to expand the native implementation against measured desktop, game and compute requirements.

## 9. Fallback

If instruction selection, register allocation or encoding stalls, evaluate
LLVM AMDGPU behind the same compiler front end (§3). The Atrium ICD,
Aqueduct protocol, Fresco GPU service and FreeBSD device ABI remain the
interfaces for both games and compute applications.

## 10. Open questions

1. *Resolved:* the R9700 box runs Ubuntu x86_64 with IPMI. Linux transport now;
   native Atrium boot once the x86_64 port is mature (§6, §7 M5).
2. **gpusim's current ISA coverage.** gpusim lives in a separate repo; its
   shader-execution fidelity needs an audit before M1 relies on it.
3. **Pipeline cache format.** Compiled binaries keyed by (SPIR-V hash, pipeline
   state, compiler version) in Tessera; same key on both tiers?
4. **Wave32 vs wave64** per stage, if a workload benefits from wave64.
