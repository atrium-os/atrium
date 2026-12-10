# RDNA4 Vulkan 1.3 — Wave 45: 115 Device & 10 Instance Extensions, CTS Remediation (`v1 -> v4`), `15/15` RADV Sweep & `+800` Unseen CTS (`8,629` Cumulative)

**Status:** **COMPLETE** on bare-metal AMD Radeon AI PRO R9700 (`GFX1201`) in FreeBSD `amd64` under Vaahana (`KEEP_VFIO=1`), with full `15/15` RADV sweep (`W1..W15` all `< 1.0x`), `291/800` Pass / `0` Fail / `509` NotSupported across `800` strictly unseen CTS cases (`8,629` cumulative unique CTS cases across Waves 5–45 with `0` failures), `VM_FAULTS=0`, `IDLE_OK=1`, and `FINAL_RC=0`.

## Scope & Implemented Changes

### 1. Vulkan Extensions (`9 -> 10` Instance, `100 -> 115` Device)

- **1 new instance extension (`atrium-vk-icd/src/lib.rs`):**
  - `VK_EXT_debug_report` (v10)
- **15 new device extensions under full RDNA4 caps (`atrium-vk-icd/src/lib.rs`):**
  - `VK_EXT_robustness2` (v1)
  - `VK_KHR_line_rasterization` (v1)
  - `VK_EXT_line_rasterization` (v1)
  - `VK_KHR_shader_clock` (v1)
  - `VK_KHR_pipeline_executable_properties` (v1)
  - `VK_EXT_extended_dynamic_state3` (v2)
  - `VK_EXT_non_seamless_cube_map` (v1)
  - `VK_EXT_depth_clamp_zero_one` (v1)
  - `VK_EXT_shader_subgroup_vote` (v1)
  - `VK_EXT_shader_subgroup_ballot` (v1)
  - `VK_KHR_external_memory` (v1)
  - `VK_KHR_external_semaphore` (v1)
  - `VK_KHR_external_fence` (v1)
  - `VK_EXT_subpass_merge_feedback` (v2)
  - `VK_EXT_buffer_device_address` (v2, gated on `caps.buffer_device_address`)

### 2. Compiler, Cmd, IPC & Host Plumbing Across 8 Crates

- **`atrium-spv-ir/src/lib.rs` & `atrium-spv-frontend/src/{lib.rs,interface.rs,functions.rs}`:**
  - Added `Op::ReadClock { device_scope }` (`ShaderClockKHR` / `SpvOp::ReadClockKHR`) and `BuiltinKind::Subgroup{Eq,Ge,Gt,Le,Lt}Mask` (`SubgroupBallotKHR`).
  - Added `SpvOp::CopyMemory` structured copy lowering between matching pointee types.
- **`atrium-gir/src/{lib.rs,verify.rs,passes/combine.rs,build.rs,interp.rs}`:**
  - Added `Op::ReadClock { device_scope }` across GIR types, verifier, combiner, builder, and interpreter.
  - Added 64-bit integer <-> float conversions (`ConvertSToF`/`ConvertUToF` from `I64`/`U64` and `ConvertFToS`/`ConvertFToU` to `I64`/`U64` via `CmpOp::FOLt` + hi/lo split).
  - Extended `S::StoreIndexed` lowering for `Val::Mat` values.
- **`atrium-rdna4-compiler/src/{lib.rs,mir.rs,emit.rs,isel.rs}`:**
  - Added `MI::SendMsgRtnB64` (`S_SENDMSG_RTN_B64` `0x83` + `S_WAIT_KMCNT 0`) for `Op::ReadClock`.
  - Added `Abi::vertex_buffer_sizes` using 16-byte `{va: u64, size: u32}` vertex buffer table entries (via `vertex_table_sgpr()` even for a single binding) with overflow-checked `S_AND_SAVEEXEC_B32` guarding vertex `GLOBAL_LOAD_*` and pre-zeroing out-of-bounds lanes.
- **`atrium-rdna4-cmd/src/{descriptors.rs,graphics.rs}`:**
  - Added `DISABLE_CUBE_WRAP` (bit 28 of `SQ_IMG_SAMP_WORD0`) for `VK_EXT_non_seamless_cube_map`.
  - Emitted GFX12 `PA_SC_LINE_CNTL` `(1 << 11) | (1 << 12)` (`PERPENDICULAR_ENDCAP_ENA | DX10_DIAMOND_TEST_ENA`) for `line_rasterization_mode == 1` (`Rectangular`).
  - Clamped `PA_SC_VPORT_ZMIN_0`/`ZMAX_0` in `viewport_z_params` to `[0.0, 1.0]` when `last_depth_clamp_zero_one` is active.
  - Added `GraphicsPipelineState::ps_col_export_comps: [u8; MAX_COLOR_ATTACHMENTS]` so `SPI_SHADER_32_R (1)` and `SPI_SHADER_32_GR (2)` only emit when fragment outputs fit (`<= 1` / `<= 2`), falling back to `SPI_SHADER_32_ABGR (9)` otherwise.
  - Fixed `ColorFormat::R5G6B5Unorm` `CB_COLOR_INFO.COMP_SWAP` to `SWAP_STD_REV (2)` for 3-channel `COLOR_5_6_5` (`(16, 0, 2, 1)`).
- **`aqueduct-gpu/src/{pipeline.rs,payloads.rs,opcodes.rs}`:**
  - Extended `Tier2RasterState` (`line_rasterization_mode`, `depth_clamp_zero_one`), `SamplerCreatePayload` (`non_seamless_cube_map`), `RtPipelineCreatePayload` (`robust_buffer_access`), and `ImageViewCreatePayload` (`aspect_mask`).
  - Added `FrameOp::SetExtDynState3 = 0x004A` and `ext_dyn3::{1..=13}`.
- **`aqueduct-gpu-host/src/{resources.rs,session.rs,shader_validator.rs,software/renderer.rs}`, `src/tier3_rdna4/{direct_wave_a.rs,direct.rs,isa_cache.rs}`, `src/bin/rdna4_vulkan_rt_gate.rs` & `atrium-vk-icd/src/lib.rs`:**
  - Wired `VB_TABLE_SLOT_BYTES = 256`, `SerAbi::vertex_buffer_sizes`, `CachedDrawPipeline::vertex_buffer_sizes`, and `graphics-vs-v10` ISA cache salt.
  - Propagated `ImageViewRecord.aspect_mask` through `resolve_view_desc_format` (`D32SfloatS8Uint` depth -> `D32Sfloat`, stencil -> `R8Uint` on `t.stencil_gpu_va()`).
  - Derived `DirectGraphicsPipeline::fs_output_comps` from `fs_bin.exports` into `ps_col_export_comps`.
  - Added Wave 45 extension advertisement, `Features2`/`Properties2` structs, entrypoints (`vkCreateDebugReportCallbackEXT` / `vkDestroyDebugReportCallbackEXT` / `vkDebugReportMessageEXT`, `vkGetShaderModuleCreateInfoIdentifierEXT`, `vkGetPipelineExecutable*KHR`, `vkCmdSet*EXT` EDS3 & `vkCmdSetDepthClampRangeEXT`, external handle stubs), `StaticPipelineDynState` EDS3 + `VERTEX_BINDING_STRIDE` restore, `MAX_RP_ATTACHMENTS = 64` / `MAX_RP_SUBPASSES = 64` + `VK_SUBPASS_MERGE_STATUS_NOT_MERGED_DISALLOWED_EXT`, and RT `robust_buffer_access` (`rt-uber-v8`).

### 3. CTS Remediation Clusters (`wave45-final-v1 -> v2 -> v3 -> v4`)

- **`v1 -> v2` (`125 -> 9` failures):**
  - Plumbed `robust_buffer_access` into RT pipelines (`rt-uber-v8`), fixing TCP VM fault on `robustness2` RT tests.
  - Set `SQ_IMG_SAMP_WORD0.DISABLE_CUBE_WRAP` bit 28 for `non_seamless_cube_map`.
  - Raised `MAX_RP_ATTACHMENTS` and `MAX_RP_SUBPASSES` to `64` and handled `RENDER_PASS_CREATION_CONTROL_EXT` (`DISALLOWED`) for `subpass_merge_feedback`.
  - Fixed `VK_EXT_depth_range_unrestricted` trailing NUL and `[0.0, 1.0]` `viewport_z_params` clamp under `depth_clamp_zero_one`.
  - Set `PA_SC_LINE_CNTL` `(1 << 11) | (1 << 12)` for `Rectangular` line rasterization and added `StaticPipelineDynState` EDS3 + `VERTEX_BINDING_STRIDE`.
  - Lowered `i64/u64 -> f32/f16` via abs + hi/lo split and added `SpvOp::CopyMemory`.
- **`v2 -> v3` (`9 -> 1` failure):**
  - Bounds-checked and pre-zeroed vertex buffer fetches (`Abi::vertex_buffer_sizes`, `VB_TABLE_SLOT_BYTES = 256`, `graphics-vs-v10`), fixing both `robustness2...vertex_attribute_fetch` failures (`rg32ui`, `rgba32f`).
  - Added `ConvertFToS`/`ConvertFToU` `i64`/`u64` lowering (`CmpOp::FOLt` + hi/lo split), fixing `subgroups.vote.*int64*`.
  - Added `S::StoreIndexed` for `Val::Mat`, fixing both `ssbo.layout.random` failures (`16bit.scalar.88`, `8bit.nested_structs_arrays_instance_arrays.24`).
  - Preserved `ImageViewCreatePayload.aspect_mask` into `resolve_view_desc_format`, fixing `d32_sfloat_s8_uint` stencil read-only attachment tests.
  - Added `ps_col_export_comps` so `r32_uint` targets receiving 4-component PS exports emit `SPI_SHADER_32_ABGR (9)`.
- **`v3 -> v4` (`1 -> 0` failures):**
  - Changed `ColorFormat::R5G6B5Unorm` `CB_COLOR_INFO.COMP_SWAP` from `SWAP_ALT (1)` to `SWAP_STD_REV (2)` for 3-channel `COLOR_5_6_5`, fixing the final failure `dEQP-VK.renderpass2.suballocation.attachment.4.479`.

## Host Verification & License Audit

- `atrium-spv-ir`: `cargo test` (`0 passed; 0 failed`)
- `atrium-spv-frontend`: `cargo test` (`20` lib + `58` across 15 integration suites = `78 passed; 0 failed`)
- `atrium-gir`: `cargo test` (`0` lib + `55` across 13 integration suites = `55 passed; 0 failed`, incl. `interp` `18 passed`)
- `atrium-rdna4-cmd`: `cargo test` (`69` lib + `8` dispatch = `77 passed; 0 failed`)
- `atrium-rdna4-compiler`: `cargo test` (`14` lib + `127` across 15 integration suites = `141 passed; 0 failed`)
- `aqueduct-gpu`: `cargo test --lib` (`45 passed; 0 failed`) + `cargo test --test payloads_wire` (`28 passed; 0 failed`) = `73 passed; 0 failed`
- `aqueduct-gpu-host`: `cargo test --lib -- --skip moltenvk::tests` (`245 passed; 0 failed; 2 ignored; 10 filtered`)
- `atrium-vk-icd`: `cargo test --lib` (`100 passed; 0 failed`)
- `python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-frontend atrium-gir atrium-rdna4-cmd atrium-rdna4-compiler aqueduct-gpu aqueduct-gpu-host atrium-vk-icd`:
  - `8` lockfiles, `219` crate versions, `0` failing, `0` not checked.

## Bare-Metal R9700 Verification (`hostkey-r9700:/root/evidence/wave45-final-v4/`)

### Guest Binaries & Kernel Modules (`SHA-256`)

- `atrium_gpu_amd_pci.ko`: `dec830dd0c74dd17eaa666aef7ccd91f0999a0f8a0d1cd8abeb2382ffc999b3f`
- `atrium_gpu_amd.ko`: `6600524c411f06502d65e6369b9c1b71e3f3ae181b5a75e7dc6508596c882bc6`
- `aqueduct-gpu-host`: `2b5e5ccfc4d88dfc1a293f527dd5fbb9825c833934aba34b97ac7fc46033810e`
- `libatrium_vk_icd.so`: `e462c1c3b55b44a5dcb55dc7021e3bf12b09ea97f880b0dd5688a26ec4da653b` (`scripts/vaahana-amd64-dev/vulkan/check-icd-elf.sh` exit `0`)
- `rdna4_perf_parity_bench`: `fef72466befd42c14f178a95f8d5b781da6b156f7bd8583548de74035eda3ea9`
- `deqp-vk`: `d8886cf8dc9d48cff73203a1390a0cd4aaee7d358c8504b90c0cf9b62fe76453`

### Performance Parity vs RADV (`15/15` Wins)

Medians across `r=1..3` (`/root/evidence/wave45-final-v4/bench-wave45-final-r{1,2,3}.log`, with `r=0` cold pass also `ALL_PASS`) compared to paired Linux RADV (`hostkey-r9700:/root/evidence/wave36-final/radv-run{1,2,3}.log`):

| Workload | Atrium r=0 | Atrium r=1..3 (us) | Atrium med (us) | RADV med (us) | Ratio (Atrium/RADV) |
| --- | ---: | --- | ---: | ---: | ---: |
| `W1_CALIBRATION` | 48.80 | 55.54, 55.58, 57.84 | 55.58 | 96.56 | **0.576x** |
| `W2_COMPUTE` | 4.64 | 4.68, 4.68, 4.72 | 4.68 | 9.04 | **0.518x** |
| `W3_GRAPHICS` | 163.98 | 164.26, 164.20, 164.32 | 164.26 | 182.96 | **0.898x** |
| `W4_RT_RAY_QUERY` | 1.74 | 1.76, 1.74, 1.76 | 1.76 | 4.20 | **0.419x** |
| `W5_SUSTAINED_COMPUTE` | 52.02 | 66.12, 52.16, 65.50 | 65.50 | 82.92 | **0.790x** |
| `W6_VRAM_BW` | 327.28 | 328.12, 328.56, 328.64 | 328.56 | 335.02 | **0.981x** |
| `W7_MULTI_DRAW_1080P` | 62.04 | 62.08, 62.04, 62.04 | 62.04 | 85.94 | **0.722x** |
| `W8_RT_HEAVY` | 13.52 | 13.40, 13.44, 13.40 | 13.40 | 21.60 | **0.620x** |
| `W9_RT_PIPELINE` | 13.10 | 13.16, 13.12, 13.10 | 13.12 | 24.00 | **0.547x** |
| `W10_RT_MULTIBOUNCE` | 16.12 | 16.24, 16.12, 16.14 | 16.14 | 38.52 | **0.419x** |
| `W11_RT_MULTI_HITGROUP` | 16.38 | 16.36, 16.36, 16.32 | 16.36 | 35.98 | **0.455x** |
| `W12_INDIRECT_DRAW_1080P` | 61.90 | 61.92, 61.88, 61.80 | 61.88 | 62.84 | **0.985x** |
| `W13_RT_INSTANCED_TRANSFORMS` | 16.08 | 16.14, 16.12, 16.06 | 16.12 | 33.56 | **0.480x** |
| `W14_DYNAMIC_RENDERING_MRT` | 67.72 | 67.72, 67.72, 67.80 | 67.72 | 76.96 | **0.880x** |
| `W15_COMPUTE_TO_GFX_SYNC2` | 12.80 | 12.70, 12.76, 12.80 | 12.76 | 14.16 | **0.901x** |

### CTS Unseen Sweep (`/root/vk-cts/out/wave45-cts.txt`)

- **Run totals (`cts-wave45-final.log`):** `291/800` Pass (`36.4%`), `0/800` Fail (`0.0%`), `509/800` NotSupported (`63.6%`), `0` Warnings, `0` Waived.
- **Overlap vs prior 28 wave lists (`7,829` unique cases, Waves 5–44):** `0` -> **`8,629` cumulative unique CTS cases (`3,691` cumulative Pass, `0` Fail, `4,964` NotSupported across `8,655` case-runs)**.
- **Per-suite breakdown (`800` total):**
  - `dEQP-VK.api`: `20` Pass, `0` Fail, `32` NotSupported (`52` cases)
  - `dEQP-VK.binding_model`: `22` Pass, `0` Fail, `42` NotSupported (`64` cases)
  - `dEQP-VK.draw`: `16` Pass, `0` Fail, `25` NotSupported (`41` cases)
  - `dEQP-VK.dynamic_rendering`: `3` Pass, `0` Fail, `32` NotSupported (`35` cases)
  - `dEQP-VK.glsl`: `12` Pass, `0` Fail, `2` NotSupported (`14` cases)
  - `dEQP-VK.memory`: `28` Pass, `0` Fail, `2` NotSupported (`30` cases)
  - `dEQP-VK.pipeline`: `18` Pass, `0` Fail, `152` NotSupported (`170` cases)
  - `dEQP-VK.rasterization`: `9` Pass, `0` Fail, `21` NotSupported (`30` cases)
  - `dEQP-VK.ray_query`: `14` Pass, `0` Fail, `16` NotSupported (`30` cases)
  - `dEQP-VK.ray_tracing_pipeline`: `11` Pass, `0` Fail, `14` NotSupported (`25` cases)
  - `dEQP-VK.renderpass2`: `13` Pass, `0` Fail, `28` NotSupported (`41` cases)
  - `dEQP-VK.robustness`: `44` Pass, `0` Fail, `15` NotSupported (`59` cases)
  - `dEQP-VK.spirv_assembly`: `13` Pass, `0` Fail, `24` NotSupported (`37` cases)
  - `dEQP-VK.ssbo`: `25` Pass, `0` Fail, `5` NotSupported (`30` cases)
  - `dEQP-VK.subgroups`: `37` Pass, `0` Fail, `76` NotSupported (`113` cases)
  - `dEQP-VK.texture`: `6` Pass, `0` Fail, `23` NotSupported (`29` cases)
- **Hardware health:** `VM_FAULTS=0`, `IDLE_OK=1` (`IDLE_SAMPLE #3`: `holds=0`, `cgcg_disabled=0`, `wmask=1`, `gfx=0`, `pwr=12`, `busy=0`, `bos=0`, `vms=0`), `FINAL_RC=0`, `KEEP_VFIO=1`.
