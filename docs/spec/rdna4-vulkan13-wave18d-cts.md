# RDNA4 Vulkan 1.3 CTS Conformance (Wave 18D)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 18D advances bare-metal `wave18-expanded.txt` CTS conformance from
Wave 18C (`75 Pass / 48 Fail / 36 NotSupported`) to **`87 Pass / 36 Fail / 36 NotSupported`**
(**`70.7%` of supported cases**, `+12 Pass` over Wave 18C and `+33 Pass` over
Wave 18A, with zero regressions), and pinpoints the exact GIR verification
error behind the remaining 25 `ray_query.acceleration_structures` cases via new
broker failure logging.

## Root causes and fixes

1. **`OpGroupNonUniformBallotBitExtract` and `OpGroupNonUniformInverseBallot`**
   ([atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/i8_i16_dot.rs](../../atrium-spv-frontend/tests/i8_i16_dot.rs)):
   - Both `subgroups.arithmetic` (6 cases) and `subgroups.shuffle` (1 case) failed
     compute pipeline creation because `OpGroupNonUniformBallotBitExtract`
     (used for `subgroupBallotBitExtract(mask, id)`) was unsupported.
   - Fix: add `emit_ballot_bit_extract` lowering `uvec4`/`ivec4` ballot word
     selection (`idx >> 5`) and bit extraction (`(word >> (idx & 31)) & 1 != 0`)
     in both native subgroup mode (`translate_native_subgroup`) and
     `subgroupSize=1` mode, and implement `OpGroupNonUniformInverseBallot` via
     `SubgroupLocalInvocationId` (or bit `0` in size-1 mode).

2. **Vector `OpBitCount`**
   ([atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs)):
   - `OpBitCount` previously handled only scalar 32-bit integers, rejecting
     `bitCount(uvec4)` in `subgroups.basic`.
   - Fix: factor scalar SWAR popcount and expand `Vec2`/`Vec3`/`Vec4` (`I32`/`U32`)
     element-wise via `VectorExtract` + `ConstVec`.

3. **Specialization-constant `Workgroup` array sizing**
   ([atrium-spv-frontend/src/interface.rs](../../atrium-spv-frontend/src/interface.rs)):
   - `aggregate_type_size_checked` resolved `TypeArray` counts using only static
     `OpConstant` lookup (`constant_u32_value`), yielding `0` bytes for `shared`
     arrays sized by `gl_WorkGroupSize` (`OpSpecConstantOp`), which caused
     `subgroupmemorybarriershared` to mis-size workgroup LDS (`0 / 7 values passed`).
   - Fix: thread `Option<&ConstantContext>` through `aggregate_type_size_checked`
     and `aggregate_type_size_inner`, resolving array lengths via
     `ConstantContext` before falling back to `constant_u32_value`.

4. **End-to-end `f16vec2` / `f16vec3` / `f16vec4` support**
   ([atrium-spv-ir/src/lib.rs](../../atrium-spv-ir/src/lib.rs),
   [atrium-spv-frontend/src/types.rs](../../atrium-spv-frontend/src/types.rs),
   [atrium-spv-frontend/src/interface.rs](../../atrium-spv-frontend/src/interface.rs),
   [atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-rdna4-compiler/src/isel.rs](../../atrium-rdna4-compiler/src/isel.rs),
   [atrium-rdna4-compiler/tests/graphics_ext.rs](../../atrium-rdna4-compiler/tests/graphics_ext.rs)):
   - `ssbo.layout.2_level_array.std430.f16vec{2,3,4}` failed because
     `VecElement` lacked `F16`, `OpTypeVector` rejected `Type::F16`, `FConvert`
     and `atrium-gir` `S::FConvert` handled only scalar `f16 <-> f32`, and RDNA4
     `isel` only split multi-component sub-32-bit loads/stores for `I8 | I16`.
   - Fix: add `VecElement::F16`, wire `Type::F16` vectors and `elem_byte_size`,
     support vector `FConvert` across frontend and GIR builder, update all 6
     multi-component sub-32-bit Load/Store paths in RDNA4 `isel` (`Workgroup`,
     `Global`, and `Indexed`) to emit `DS_LOAD_U16`/`DS_STORE_B16` and
     `GLOBAL_LOAD_U16`/`GLOBAL_STORE_B16`, and update CPU backend `VecElement`
     matches ([vcode.rs](../../atrium-spv-backend-bespoke-x86/src/vcode.rs),
     [bespoke lib.rs](../../atrium-spv-backend-bespoke/src/lib.rs)).

5. **Ordered `MaxIterations` annotation on `DependencyLength` loops**
   ([aqueduct-gpu-host/src/shader_annotate.rs](../../aqueduct-gpu-host/src/shader_annotate.rs)):
   - `spirv_assembly.instruction.compute.loop_control.dependency_length`
     declares `LoopControl = DependencyLength (0x008)` without `MaxIterations`.
     `annotate_loop_merges` skipped any loop with a literal bit set, leaving it
     to fail `shader_validator`'s strict `MaxIterations` requirement.
   - Fix: patch any `OpLoopMerge` missing `MaxIterations (0x020)` and insert
     the `MaxIterations` literal at the exact SPIR-V §3.23 slot (after
     `DependencyLength` / `MinIterations`, before higher literal bits).

6. **RT 32-byte `hitAttributeEXT`, triangle-only barycentrics store, optional `closest_hit_shader`, and failure logging**
   ([atrium-rdna4-compiler/src/rt.rs](../../atrium-rdna4-compiler/src/rt.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
   [aqueduct-gpu-host/src/session.rs](../../aqueduct-gpu-host/src/session.rs),
   [atrium-rdna4-compiler/tests/images_and_rt.rs](../../atrium-rdna4-compiler/tests/images_and_rt.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - Raise `hit_attr_priv` from `8` to `32` bytes (`maxRayHitAttributeSize`),
     guard the post-traversal `Barycentrics` write to `hit_attr_priv` behind
     `comm_type == 1` (`CommittedIntersectionTriangleKHR`) so procedural AABB
     hits preserve `Intersection`-written `hitAttributeEXT`, make
     `RtHitGroup::closest_hit` optional (`VK_SHADER_UNUSED_KHR`), and log
     `rt_pipeline_create` and `send_validation_err` failures in `session.rs`.

## Verification

### Host unit tests & licence audit

- `atrium-spv-ir`: `0` failed
- `atrium-spv-frontend`: all test binaries passed (`0` failed, incl. `frontend_subgroup_ballot_extract_vector_bitcount_and_spec_workgroup_array`)
- `atrium-gir`: all test binaries passed (`0` failed)
- `atrium-rdna4-compiler`: all 14 test binaries passed (`0` failed, incl. `8/8` `graphics_ext`, `9/9` `images_and_rt`)
- `aqueduct-gpu-host --lib` targeted modules: `shader_annotate` `7/7`, `shader_validator` `50/50`, `session` `6/6`, `tier3_rdna4` `43 passed; 0 failed; 2 ignored` (full `--lib` `215 passed; 10 failed` with all 10 fails pre-existing headless Mac `moltenvk::tests::*` `ERROR_INCOMPATIBLE_DRIVER`)
- `cargo check`: `rdna4-vulkan-rt-gate`, `atrium-spv-backend-bespoke-x86`, `atrium-spv-backend-bespoke`, `atrium-spv-backend-cranelift` all passed
- `python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-compiler aqueduct-gpu-host`: `5 lockfiles, 218 crate versions, 0 failing, 0 not checked`

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`: `/root/evidence/wave18d-cts-20261207`
(FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Group | Wave 18A | Wave 18C | Wave 18D (`Pass/Fail/NS`) | Delta (18C -> 18D) & notes |
|---|---|---|---|---|
| `subgroups.arithmetic` | `0 / 6 / 0` | `0 / 6 / 0` | **`6 / 0 / 0`** | `+6 Pass`; 100% pass |
| `subgroups.shuffle` | `0 / 1 / 7` | `0 / 1 / 7` | **`1 / 0 / 7`** | `+1 Pass`; 100% supported pass |
| `subgroups.basic` | `2 / 4 / 6` | `4 / 2 / 6` | **`5 / 1 / 6`** | `+1 Pass` (`subgroupmemorybarriershared`); `subgroupelect` remains |
| `subgroups.vote` | `0 / 5 / 5` | `5 / 0 / 5` | **`5 / 0 / 5`** | 100% supported pass |
| `dEQP-VK.ssbo.layout` | `7 / 6 / 0` | `10 / 3 / 0` | **`13 / 0 / 0`** | `+3 Pass` (`f16vec{2,3,4}`); 100% pass |
| `dEQP-VK.spirv_assembly.instruction` | `7 / 9 / 0` | `7 / 9 / 0` | **`8 / 8 / 0`** | `+1 Pass` (`loop_control.dependency_length`); `modfstruct`/`frexpstruct` remain |
| `synchronization2.op` | `14 / 5 / 6` | `19 / 0 / 6` | **`19 / 0 / 6`** | 100% supported pass |
| `dEQP-VK.ubo.2_level_array` | `6 / 6 / 0` | `12 / 0 / 0` | **`12 / 0 / 0`** | 100% pass |
| `dEQP-VK.compute.pipeline` | `18 / 2 / 0` | `18 / 2 / 0` | **`18 / 2 / 0`** | `ssbo_unsized_arr_*` remain |
| `ray_query.acceleration_structures` | `0 / 25 / 0` | `0 / 25 / 0` | `0 / 25 / 0` | Broker log pinpoints `VerifyError("type error in RayQueryGet { rq: 1, field: IntersectionType, committed: Some(ValueId(0)) } -> Some(S(I32))")` |
| `dEQP-VK.dynamic_state.fast_linked_library` | `0 / 0 / 12` | `0 / 0 / 12` | `0 / 0 / 12` | 12 NotSupported |
| **Total (`wave18-expanded.txt`, 159 cases)** | **`54 / 69 / 36` (`43.9%`)** | **`75 / 48 / 36` (`61.0%`)** | **`87 / 36 / 36` (`70.7%` supported)** | **`+12 Pass` vs 18C (`+33` vs 18A), `0 regressions`** |

All baseline suites and safety checks passed alongside the CTS sweep:

- `--broaden` (`W1..W8`) Cold Run 0 + Warm Runs 1–3: `ALL_PASS` (`4/4`):
  - `W2_COMPUTE`: `4.76–4.78 us` GPU (`7019.76–7049.25 GFLOPS`)
  - `W3_GRAPHICS`: `163.84–165.32 us` GPU
  - `W4_RT_RAY_QUERY`: `1.96–2.00 us` GPU (`8192.00–8359.18 Mrays/s`, `12544/12544` hits)
  - `W5_SUSTAINED_COMPUTE`: `52.00–52.04 us` GPU (`10316.50–10324.44 GFLOPS`)
  - `W6_VRAM_BW`: `343.62–345.58 us` GPU (`582.58–585.90 GB/s`)
  - `W7_MULTI_DRAW_1080P`: `64.00–64.24 us` GPU (`15566.6–15625.0 FPS`)
  - `W8_RT_HEAVY`: `25.60–25.64 us` GPU (`10224.02–10240.00 Mrays/s`, `200192/200192` hits)
- 4-client multi-VMID soak (`x20` rounds): `4/4` (`SOAK_PASS client=0..3 rounds=20 completed=100%`)
- `rdna4-direct-gate` (`W1..W6`): `6/6 ALL PASS`
- `rdna4-vulkan-rt-gate` (`G1..G6`): `6/6 ALL PASS`
- `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): `25/25` (`ALL 25 WORKLOADS PASSED`)
- `dEQP-VK.api.smoke.*`: `6/6 (100.0%)`
- `dEQP-VK.info.memory_limits`: `1/1 (100.0%)`
- Isolation / idle / PCI restore: `gpu_wx=1`, `gfx_queues=1`, `vm_faults=0`,
  `hangs=0`, `cp_errors=0`, `queues lost to faults 0, hangs 0`, `IDLE_CHECK PASS`
  (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), `0000:03:00.0=amdgpu`,
  `0000:03:00.1=snd_hda_intel`.
