# RDNA4 Vulkan 1.3 CTS Conformance (Wave 18E)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 18E fixes all 36 remaining failures in `wave18-expanded.txt`, advancing
bare-metal conformance from Wave 18D (`87 Pass / 36 Fail / 36 NotSupported`) to
**`123 Pass / 0 Fail / 36 NotSupported`** (**`100.0%` of supported cases**,
`+36 Pass` vs Wave 18D, `+48` vs 18C, `+69` vs 18A, with zero regressions).

## Root causes and fixes

1. **`OpAccessChain` dynamic + trailing constant indices (`subgroups.basic.compute.subgroupelect`)**
   ([atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/i8_i16_dot.rs](../../atrium-spv-frontend/tests/i8_i16_dot.rs)):
   - `subgroupelect` indexed an SSBO array of structs dynamically and then via a
     trailing constant field index, which previously failed dynamic
     `OpAccessChain` lowering.
   - Fix: support dynamic element indices combined with trailing constant struct
     field offsets in `OpAccessChain`.

2. **`GLSL.std.450` `Modf` / `ModfStruct` and `Frexp` / `FrexpStruct` (`spirv_assembly.instruction`, 8 cases)**
   ([atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/i8_i16_dot.rs](../../atrium-spv-frontend/tests/i8_i16_dot.rs),
   [atrium-rdna4-compiler/tests/graphics_ext.rs](../../atrium-rdna4-compiler/tests/graphics_ext.rs)):
   - `comparison_{1,2,3,4}.{modfstruct,frexpstruct}` required `GLSL.std.450`
     ext-insts `Modf` (#35 pointer store), `ModfStruct` (#36), `Frexp` (#51
     pointer store), and `FrexpStruct` (#52) returning SSA struct tuples (`{res, iptr}`).
   - Fix: implement `Modf`/`ModfStruct`/`Frexp`/`FrexpStruct` lowering and SSA
     struct tuple tracking in `atrium-spv-frontend`.

3. **End-to-end `OpArrayLength` (`dEQP-VK.compute.pipeline.ssbo_unsized_arr_*`, 2 cases)**
   ([atrium-spv-ir/src/lib.rs](../../atrium-spv-ir/src/lib.rs),
   [atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-gir/src/lib.rs](../../atrium-gir/src/lib.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-gir/src/verify.rs](../../atrium-gir/src/verify.rs),
   [atrium-gir/src/interp.rs](../../atrium-gir/src/interp.rs),
   [atrium-gir/tests/interp.rs](../../atrium-gir/tests/interp.rs),
   [atrium-rdna4-compiler/src/lib.rs](../../atrium-rdna4-compiler/src/lib.rs),
   [atrium-rdna4-compiler/src/isel.rs](../../atrium-rdna4-compiler/src/isel.rs),
   [atrium-rdna4-compiler/tests/graphics_ext.rs](../../atrium-rdna4-compiler/tests/graphics_ext.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs](../../aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - Thread SSBO buffer byte sizes into the RDNA4 descriptor-table ABI and lower
     `OpArrayLength` via `(buffer_size - struct_tail_offset) / element_stride`.

4. **`ray_query.acceleration_structures.*` (25 cases)**
   - **Integer `committed` flag on `RayQueryGet`**
     ([atrium-gir/src/build.rs](../../atrium-gir/src/build.rs)): coerce integer
     `committed` operand (`S(I32)`) to boolean without triggering GIR
     verification errors.
   - **Procedural AABB BLAS construction & hardware traversal**
     ([atrium-rdna4-rt/src/lib.rs](../../atrium-rdna4-rt/src/lib.rs),
     [atrium-rdna4-rt/src/builder.rs](../../atrium-rdna4-rt/src/builder.rs),
     [atrium-rdna4-rt/tests/bvh8_oracle.rs](../../atrium-rdna4-rt/tests/bvh8_oracle.rs),
     [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
     [atrium-rdna4-compiler/src/rt.rs](../../atrium-rdna4-compiler/src/rt.rs),
     [atrium-rdna4-compiler/tests/images_and_rt.rs](../../atrium-rdna4-compiler/tests/images_and_rt.rs)):
     add `AabbInput` / `build_blas_aabbs` (`NodeType::Procedural = 7`), extract
     active `geometry_type == 1` AABBs (skipping inactive `!min[0].is_finite()`
     entries), add waterfall `GLOBAL_LOAD_B32` `[prim_id, geom_id, opaque]` on
     `node_type == 7` during BVH traversal, and encode candidate
     `RayQueryField::IntersectionType` (`cand_type == 2 -> 1`, else `0`) and
     triangle candidate checks (`0`) to match SPIR-V/GLSL expectations.
   - **Deferred `OP_GPU_AS_CREATE` across `vkBindBufferMemory` & Generic BLAS lookup**
     ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
     [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
     defer host AS creation until `vkBindBufferMemory` when the storage buffer is
     not yet bound (`daemon_created`), and include `AccelerationStructureKind::Generic`
     non-TLAS builds in `blas_lookup_by_va` via `last_built_is_tlas`.
   - **Multi-BO SBT coalescing**
     ([aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
     pack `miss`/`hit`/`callable` SBT regions into a coalesced scratch BO
     (`sbt_coalesce_bo` / `write_coalesced_sbt`) in `FrameOp::TraceRays` when
     separate SBT buffers are bound.
   - **Linear 3D images (`VK_IMAGE_TYPE_3D`, `R32Uint` clear, subresource slice indexing, and GFX12 128B row pitch)**
     ([aqueduct-gpu/src/payloads.rs](../../aqueduct-gpu/src/payloads.rs),
     [aqueduct-gpu/tests/payloads_wire.rs](../../aqueduct-gpu/tests/payloads_wire.rs),
     [atrium-rdna4-cmd/src/descriptors.rs](../../atrium-rdna4-cmd/src/descriptors.rs),
     [aqueduct-gpu-host/src/session.rs](../../aqueduct-gpu-host/src/session.rs),
     [atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
     [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
     [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
     add `WireImageViewType::Tex3D = 3` and `SQ_RSRC_IMG_TYPE_3D = 10`, enable
     `VK_IMAGE_TYPE_3D` creation/views/memory requirements and `ClearColorImage`
     for 3D `R32Uint` storage images across `0..depth`, pass `t.depth.max(t.array_layers)`
     to `image_subresource_offset` in subresource read/write/clear/fill helpers,
     and align linear 3D rendering row pitch to 128B (`GFX12_LINEAR_ROW_ALIGN_BYTES`)
     while keeping slice pitch 256B-aligned per GFX12 `addrlib` rules.

## Verification

### Host unit tests & licence audit

- `aqueduct-gpu-host --lib -- tier3_rdna4::direct`: `28 passed; 0 failed`
  (including `wave18e_3d_linear_image_uses_gfx12_128b_row_pitch_and_256b_slice_pitch`
  and `wave18e_aabb_blas_and_tlas_build_from_entry`)
- `cargo check --manifest-path aqueduct-gpu-host/Cargo.toml --target x86_64-unknown-freebsd --bins`: passed
- `atrium-vk-icd`: `75/75` lib tests + integration tests passed
- `atrium-rdna4-rt`: `19/19` passed (`procedural_aabb_blas_builds_valid_bvh8_tree`)
- `atrium-rdna4-compiler`: all test binaries passed (`images_and_rt` `10/10`)
- `python3 scripts/licence-audit.py atrium-rdna4-rt aqueduct-gpu atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-cmd atrium-rdna4-compiler atrium-vk-icd aqueduct-gpu-host`:
  `9 lockfiles, 219 crate versions, 0 failing, 0 not checked`

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`: `/root/evidence/wave18e-cts-20261207`
(FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Group | Wave 18A | Wave 18D | Wave 18E (`Pass/Fail/NS`) | Delta (18D -> 18E) |
|---|---|---|---|---|
| `subgroups.arithmetic` | `0 / 6 / 0` | `6 / 0 / 0` | **`6 / 0 / 0`** | Maintained (100% pass) |
| `subgroups.shuffle` | `0 / 1 / 7` | `1 / 0 / 7` | **`1 / 0 / 7`** | Maintained (100% supported) |
| `subgroups.basic` | `2 / 4 / 6` | `5 / 1 / 6` | **`6 / 0 / 6`** | `+1 Pass` (`subgroupelect`; 100% supported) |
| `subgroups.vote` | `0 / 5 / 5` | `5 / 0 / 5` | **`5 / 0 / 5`** | Maintained (100% supported) |
| `dEQP-VK.ssbo.layout` | `7 / 6 / 0` | `13 / 0 / 0` | **`13 / 0 / 0`** | Maintained (100% pass) |
| `dEQP-VK.spirv_assembly.instruction` | `7 / 9 / 0` | `8 / 8 / 0` | **`16 / 0 / 0`** | `+8 Pass` (`modfstruct`/`frexpstruct`; 100% pass) |
| `synchronization2.op` | `14 / 5 / 6` | `19 / 0 / 6` | **`19 / 0 / 6`** | Maintained (100% supported) |
| `dEQP-VK.ubo.2_level_array` | `6 / 6 / 0` | `12 / 0 / 0` | **`12 / 0 / 0`** | Maintained (100% pass) |
| `dEQP-VK.compute.pipeline` | `18 / 2 / 0` | `18 / 2 / 0` | **`20 / 0 / 0`** | `+2 Pass` (`ssbo_unsized_arr_*`; 100% pass) |
| `ray_query.acceleration_structures` | `0 / 25 / 0` | `0 / 25 / 0` | **`25 / 0 / 0`** | `+25 Pass` (100% pass) |
| `dEQP-VK.dynamic_state.fast_linked_library` | `0 / 0 / 12` | `0 / 0 / 12` | `0 / 0 / 12` | 12 NotSupported |
| **Total (`wave18-expanded.txt`, 159 cases)** | **`54 / 69 / 36` (`43.9%`)** | **`87 / 36 / 36` (`70.7%`)** | **`123 / 0 / 36` (`100.0%` supported, `77.4%` total)** | **`+36 Pass` vs 18D (`+69` vs 18A), `0` fails** |

All baseline suites and safety checks passed alongside the CTS sweep:

- `--broaden` (`W1..W8`) Cold Run 0 + Warm Runs 1–3: `ALL_PASS` (`4/4`):
  - `W1_CALIBRATION`: `16.56–21.84 us` (`256`), `46.72–65.28 us` (`1024`)
  - `W2_COMPUTE`: `4.72–4.80 us` GPU (`6990.51–7108.99 GFLOPS`)
  - `W3_GRAPHICS`: `164.30–165.24 us` GPU
  - `W4_RT_RAY_QUERY`: `1.96–2.00 us` GPU (`8192.00–8359.18 Mrays/s`, `12544/12544` hits)
  - `W5_SUSTAINED_COMPUTE`: `49.52–52.12 us` GPU (`10300.67–10841.50 GFLOPS`)
  - `W6_VRAM_BW`: `343.72–345.74 us` GPU (`582.31–585.73 GB/s`)
  - `W7_MULTI_DRAW_1080P`: `64.06–64.36 us` GPU (`15537.6–15610.4 FPS`)
  - `W8_RT_HEAVY`: `25.60–25.68 us` GPU (`10208.10–10240.00 Mrays/s`, `200192/200192` hits)
- 4-client multi-VMID soak (`x20` rounds): `4/4` (`SOAK_PASS client=0..3 rounds=20 completed=100%`)
- `rdna4-direct-gate` (`W1..W6`): `6/6 ALL PASS`
- `rdna4-vulkan-rt-gate` (`G1..G6`): `6/6 ALL PASS`
- `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): `25/25` (`ALL 25 WORKLOADS PASSED`)
- `dEQP-VK.api.smoke.*`: `6/6 (100.0%)`
- `dEQP-VK.info.memory_limits`: `1/1 (100.0%)`
- Isolation / idle / PCI restore: `gpu_wx=1`, `gfx_queues=1`, `vm_faults=0`,
  `hangs=0`, `cp_errors=0`, `uq0` `305 submits` (`queues lost to faults 0, hangs 0`),
  `uq1` `23 submits` (`queues lost to faults 0, hangs 0`), `IDLE_CHECK PASS`
  (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), `0000:03:00.0=amdgpu`,
  `0000:03:00.1=snd_hda_intel`.
