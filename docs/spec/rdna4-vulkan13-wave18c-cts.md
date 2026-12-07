# RDNA4 Vulkan 1.3 CTS Conformance (Wave 18C)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 18C targets four root-caused Vulkan 1.3 CTS failures from the Wave 18A
`wave18-expanded.txt` (159-case) baseline without regressing Wave 18B
(`W1..W8`, `SOAK`, `W1..W6`, `G1..G6`, `L1..L25`, `api.smoke`,
`info.memory_limits`, isolation, idle, or host PCI state).

## Root causes and fixes

1. **`vkCmdClearColorImage` on 1x `SW_64KB_2D` tiled images and integer clear words**
   ([aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - `compute_image_footprint` sets `mip_pitches: vec![0]` for single-sample
     `SW_64KB_2D` tiled images (such as `128x128` `R8G8B8A8_UNORM`), while
     `FrameOp::ClearColorImage` previously only checked `if samples == 4` when
     computing subresource byte spans. That left `sub_bytes == 0` and turned
     clears on single-sample tiled images into no-ops in both the DMA-fill and
     CPU-fill branches.
   - `ClearColorImage` also decoded integer formats via `clear_words.map(f32::from_bits)`,
     corrupting raw `u32`/`i32` clear payloads.
   - Fix: include `tiled_64kb` alongside `samples == 4` when deriving
     `sub_bytes`, acquire `comp_blob` via `acquire_all()` before DMA fills, and
     add `encode_clear_color_pixel` so integer `ColorFormat`s and `R32Uint`
     encode raw bit patterns while float/UNORM/sRGB formats use float encoding.

2. **`VK_FORMAT_FEATURE_ACCELERATION_STRUCTURE_VERTEX_BUFFER_BIT_KHR` and `VkFormatProperties3`**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - `vkGetPhysicalDeviceFormatProperties` omitted
     `ACCELERATION_STRUCTURE_VERTEX_BUFFER_KHR` on `R32G32B32_SFLOAT` and
     `R32G32B32A32_SFLOAT`, causing all 25 `ray_query.acceleration_structures` CTS
     cases to fail early in `vkRayTracingUtil.cpp:109`.
   - `vkGetPhysicalDeviceFormatProperties2` did not populate chained
     `VkFormatProperties3` structures when requested.
   - Fix: expose `ACCELERATION_STRUCTURE_VERTEX_BUFFER_KHR` on `R32G32B32_SFLOAT`
     and `R32G32B32A32_SFLOAT` whenever `ray_query || ray_tracing_pipeline` is
     advertised, and populate `VkFormatProperties3` in `vkGetPhysicalDeviceFormatProperties2`
     via `populate_properties2_pnext`.

3. **`OpSpecConstantOp CompositeExtract`**
   ([atrium-spv-frontend/src/constants.rs](../../atrium-spv-frontend/src/constants.rs)):
   - Subgroup CTS compute shaders extract lanes from `WorkgroupSize` via
     `OpSpecConstantOp` opcode `81` (`CompositeExtract`).
   - Fix: decode opcode `81` as `SpvOp::CompositeExtract`, validate operand
     structure (`IdRef` + 1..=8 `LiteralBit32` indices) and vector/composite
     bounds, and resolve component constants (including `Constant::Null` to
     typed zero scalar). Out-of-bounds indices return an explicit error.

4. **`bvec2`/`bvec3`/`bvec4` `Bool <-> I32` element widening in GIR**
   ([atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-rdna4-compiler/tests/graphics_ext.rs](../../atrium-rdna4-compiler/tests/graphics_ext.rs)):
   - The SPIR-V frontend models `bvecN` as `VecN(I32)` (`V(I32, N)`) while scalar
     booleans use `Ty::BOOL`, triggering `VerifyError("type error in Construct(...) -> Some(V(I32, N))")`.
   - Fix: add `coerce_vec_elem` to widen `Bool -> I32` via `Select(b, 1, 0)` on
     `ConstVec`, `Select`, `VectorInsert`, and `VectorShuffle`, and accept `I32`
     / `bvec` selector conditions in `S::Select` via `Op::Cmp(CmpOp::INe, cond, 0)`.

## Verification

### Host unit tests & licence audit

- `aqueduct-gpu-host` (`cargo test --lib tier3_rdna4`): `43 passed; 0 failed; 2 ignored` (including `clear_color_image_handles_integer_words_and_128x128_tiled_footprint`)
- `atrium-vk-icd` (`cargo test --lib`): `73 passed; 0 failed` (including `format_and_image_format_properties_reconcile_with_negotiated_backend`)
- `atrium-spv-frontend` (`cargo test`): `54 passed; 0 failed` (including `spec_constant_op_composite_extract_workgroup_size`)
- `atrium-gir` (`cargo test`): all test binaries passed (`0` failed)
- `atrium-rdna4-compiler` (`cargo test`): all 14 test binaries passed (`6/6 graphics_ext`, including `bvec2_bvec3_bvec4_construct_select_and_store_compile`)
- `python3 scripts/licence-audit.py atrium-spv-frontend atrium-gir atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`: `5 lockfiles, 219 crate versions, 0 failing, 0 not checked`

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`: `/root/evidence/wave18c-cts-20261207`
(FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Group | Wave 18A (`Pass/Fail/NS`) | Wave 18C (`Pass/Fail/NS`) | Delta & notes |
|---|---|---|---|
| `synchronization2.op` | `14 / 5 / 6` | **`19 / 0 / 6`** | `+5 Pass`; all `write_clear_color_image_read_*` pass |
| `dEQP-VK.ubo.2_level_array` | `6 / 6 / 0` | **`12 / 0 / 0`** | `+6 Pass`; 100% pass |
| `dEQP-VK.ssbo.layout` | `7 / 6 / 0` | **`10 / 3 / 0`** | `+3 Pass`; remaining 3 are `std430.f16vec{2,3,4}` |
| `subgroups.*` (`basic`, `vote`, `arithmetic`, `shuffle`) | `2 / 16 / 18` | **`9 / 9 / 18`** | `+7 Pass` (`subgroups.vote` `5/0/5`, `subgroups.basic` `4/2/6`) |
| `ray_query.acceleration_structures` | `0 / 25 / 0` | `0 / 25 / 0` | Cleared `vkRayTracingUtil.cpp:109` format check; now reaches RT pipeline creation (`VkPipeline = 0` at `vkRef.hpp:56`) |
| `dEQP-VK.compute.pipeline` | `18 / 2 / 0` | `18 / 2 / 0` | Unchanged (`ssbo_unsized_arr_*`) |
| `dEQP-VK.spirv_assembly.instruction` | `7 / 9 / 0` | `7 / 9 / 0` | Unchanged (`loop_control`, `modfstruct`, `frexpstruct`) |
| `dEQP-VK.dynamic_state.fast_linked_library` | `0 / 0 / 12` | `0 / 0 / 12` | Unchanged (12 NotSupported) |
| **Total (`wave18-expanded.txt`, 159 cases)** | **`54 / 69 / 36` (`43.9%` supported)** | **`75 / 48 / 36` (`61.0%` supported)** | **`+21 Pass`, `0 regressions`** |

All baseline suites and safety checks passed alongside the CTS run:

- `--broaden` (`W1..W8`): Cold Run 0 + Warm Runs 1–3 all `ALL_PASS`:
  - `W2_COMPUTE`: `4.76–4.80 us` GPU (`6990.51–7049.25 GFLOPS`)
  - `W3_GRAPHICS`: `164.96–165.82 us` GPU
  - `W4_RT_RAY_QUERY`: `1.96–2.00 us` GPU (`8192.00–8359.18 Mrays/s`, `12544/12544` hits)
  - `W5_SUSTAINED_COMPUTE`: `52.24–52.36 us` GPU (`10253.46–10277.01 GFLOPS`)
  - `W6_VRAM_BW`: `344.06–344.74 us` GPU (`584.00–585.15 GB/s`)
  - `W7_MULTI_DRAW_1080P`: `64.52–64.66 us` GPU (`15465.5–15499.1 FPS`)
  - `W8_RT_HEAVY`: `25.80–25.84 us` GPU (`10144.89–10160.62 Mrays/s`, `200192/200192` hits)
- 4-client multi-VMID soak (`x20` rounds): `4/4` (`SOAK_PASS client=0..3 rounds=20 completed=100%`)
- `rdna4-direct-gate` (`W1..W6`): `6/6 ALL PASS`
- `rdna4-vulkan-rt-gate` (`G1..G6`): `6/6 ALL PASS`
- `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): `25/25` (`ALL 25 WORKLOADS PASSED`)
- `dEQP-VK.api.smoke.*`: `6/6 (100.0%)`
- `dEQP-VK.info.memory_limits`: `1/1 (100.0%)`
- Isolation / idle / PCI restore: `gpu_wx=1`, `gfx_queues=1`, `vm_faults=0`,
  `hangs=0`, `cp_errors=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`),
  `0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`.
