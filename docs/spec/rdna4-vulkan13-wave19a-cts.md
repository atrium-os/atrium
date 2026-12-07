# RDNA4 Vulkan 1.3 CTS Conformance (Wave 19A)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 19A clears 61 failures in the Wave 10 graphics/depth/texture/draw CTS
subset (`wave10-subset.txt`, 261 cases) on bare-metal AMD Radeon AI PRO R9700
(`GFX1201`), advancing conformance from the Wave 18E baseline (`132 Pass /
65 Fail / 64 NotSupported`, `67.0%` supported) to **`191 Pass / 4 Fail /
66 NotSupported`** (**`97.9%` of supported cases**, `+59 Pass`, `-61 Fail`,
`2 Fail -> NotSupported` for unadvertised `D24_UNORM_S8_UINT`, zero
regressions across all baseline-passing CTS cases, `wave18-expanded.txt`,
gates, `--broaden`, and multi-VMID soak).

## Root causes and fixes

1. **Cluster 1 — Unadvertise unsupported `VK_FORMAT_D24_UNORM_S8_UINT` on RDNA4 (`15` `dynamic_rendering.primary_cmd_buff.basic.*`, `+2` `renderpass.dedicated_allocation.attachment.1.{10,19}` -> `NotSupported`)**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - GFX12 `DB_Z_INFO` only supports `Z_16` (`D16_UNORM`) and `Z_32_FLOAT`
     (`D32_SFLOAT` / `D32_SFLOAT_S8_UINT`), not `Z_24` (`D24_UNORM_S8_UINT`),
     matching Mesa RADV (`GFX12`). Previously advertising `D24_UNORM_S8_UINT`
     caused CTS depth/stencil tests to select it and fail depth readback.
   - Fix: stop advertising `VK_FORMAT_D24_UNORM_S8_UINT` features in
     `vkGetPhysicalDeviceFormatProperties` and return
     `VK_ERROR_FORMAT_NOT_SUPPORTED` from
     `vkGetPhysicalDeviceImageFormatProperties` on `full_graphics` (`rdna4-direct`)
     while keeping `D32_SFLOAT_S8_UINT` advertised and keeping `vkCreateImage`
     backward-compatible for existing internal tests. Also routed tiled 1/2/4 bpp
     `SW_64KB_2D` depth/stencil host reads/writes/clears through
     `tiled_plane_desc_format`, `gpu_detile_read_tiled`, and
     `gpu_retile_write_tiled`.

2. **Cluster 2A — Instanced draw SPIR-V aggregate constant scalarization (`8` instanced `dEQP-VK.draw.*`)**
   ([atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/dynamic_access_chain.rs](../../atrium-spv-frontend/tests/dynamic_access_chain.rs)):
   - `dEQP-VK.draw.*.simple_draw_instanced_*` shaders store an `OpConstantComposite`
     or `OpConstantNull` array into a `Function`-scope `Variable` and index it
     by `InstanceIndex`, which previously failed GIR lowering with
     `type id not found` / aggregate store errors.
   - Fix: add bounded recursive `store_aggregate_constant` to scalarize constant
     composites/nulls for `Function`-scope `Variable` initializers and `Store`.

3. **Cluster 2B — Linear `HOST_VISIBLE` image readback (`8` non-instanced `dEQP-VK.draw.*`)**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - Draw tests render directly into a `VK_IMAGE_TILING_LINEAR`, `HOST_VISIBLE`
     attachment and read the mapped memory on the host after fence sync, which
     previously read zeroes because device-side VRAM shadow writes were never
     pulled back for linear images.
   - Fix: track `AtriumImage::{tiling, device_dirty}` and
     `AtriumCommandBuffer::written_image_ids`, and in `pull_mapped_ranges`
     copy dirty linear `HOST_VISIBLE` images through a transient staging
     `CopyImgToBuf` transfer into mapped host memory before cleanup.

4. **Cluster 3 — Exact GFX12 `ADDR3_LINEAR` 128B row / 256B slice / `ShiftCeil` mip layout & `WORD4` (`8` `texture.filtering.*mipmap*` + `6` `texture.compressed.bc1_*_npot*`)**
   ([atrium-rdna4-cmd/src/descriptors.rs](../../atrium-rdna4-cmd/src/descriptors.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs),
   [atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - GFX1201 `ADDR3_LINEAR` aligns mip/3D/BCn row pitch (`mip_pitches[l]`) to
     `128` bytes (`GFX12_LINEAR_ROW_ALIGN_BYTES`), aligns slice pitch to `256`
     bytes (`level_bytes = align_up(row_pitch, 256) * lh_blocks` in reverse mip
     order), computes mip-level dimensions using `ShiftCeil(dim, level) = ((dim - 1) >> level) + 1`
     (which differs from `(dim >> level)` on NPOT pyramids such as `51x65` BC1),
     and requires `SQ_IMG_RSRC_WORD4 = (pitch_elems - 1) & 0xffff` for all
     `Tex2D` `SW_MODE_LINEAR` descriptors.
   - Fix: align linear BCn, 3D, and non-color-attachment multi-mip row pitches
     to 128B while keeping 256B slice footprints and logical `mip_extents` for
     `CopyBufToImg` bounds checks, apply `ShiftCeil` in `descriptors.rs`,
     `direct_wave_a.rs`, and `vkGetImageMemoryRequirements`, and keep
     `SQ_IMG_RSRC_WORD4 = (pitch_elems - 1) & 0xffff`.

5. **Cluster 4 — Static pipeline viewport/scissor, per-aspect `loadOp`, `renderArea`, and raw clear words (`12` `renderpass.dedicated_allocation.attachment.1.*`)**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
   [atrium-vk-icd/tests/end_to_end.rs](../../atrium-vk-icd/tests/end_to_end.rs),
   [atrium-vk-icd/tests/rdna4_loader_wire.rs](../../atrium-vk-icd/tests/rdna4_loader_wire.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - Emit static viewport/scissor state from `StaticPipelineViewport` during
     `vkCmdBindPipeline` (and preserve across `BeginRenderPass` when not
     overridden by dynamic state), expand `BeginRenderPass` to 44 bytes carrying
     raw `clear_words` (`[u32; 4]`), `renderArea`, separate `depth_load_op` /
     `stencil_load_op` (`0x0100`/`0x0200`/`0x0400` flags, stencil clear in bits
     `16..24`), and implement `encode_clear_color_pixel` for exact integer /
     normalized clear-pixel fills.

6. **Cluster 5A — Depth-only graphics pipelines & per-view multiview `LOAD_OP_CLEAR` bitmasks (`2` `multiview.depth*`)**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - Lazily inject a minimal empty fragment shader (`DUMMY_FS_SPV_WORDS`, 32
     words) when creating depth-only graphics pipelines without a fragment stage.
   - Replace per-attachment `Vec<bool>` clear tracking with per-view `Vec<u32>`
     bitmasks in `ActiveRenderPassState` and `ActiveMultiviewCapture` /
     `replay_multiview_capture`, clearing each view `v` on the first subpass
     whose `viewMask` includes bit `v` per Vulkan §8.2.

7. **Cluster 5B — Vulkan 1.3 `maintenance4`**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - Advertise and validate `maintenance4` (`PhysicalDeviceMaintenance4Features`,
     `PhysicalDeviceVulkan13Features`, `PhysicalDeviceMaintenance4Properties`)
     and export `vkGetDeviceImageSparseMemoryRequirements{,KHR}`.

## Verification

### Host unit tests & licence audit

- `atrium-spv-frontend`: **59 passed, 0 failed** across 12 test binaries
  (`16` lib, `2` `atomic_iadd`, `5` `bindless`, `2` `constant_color`, `2`
  `dynamic_access_chain`, `5` `i64_f16_msaa`, `6` `i8_i16_dot`, `3`
  `image_sample`, `4` `multiview_subpass`, `1` `passthrough_vertex`, `12`
  `security_regressions`, `1` `ssbo_bindings`).
- `atrium-rdna4-cmd`: **48 passed, 0 failed** (`40` lib + `8` `dispatch`, incl.
  `bc1_npot_2`, `bc1_npot_7`, `mip_64`, `arr_16`).
- `atrium-rdna4-compiler`: **86 passed, 0 failed** across 14 test binaries.
- `aqueduct-gpu-host --lib -- tier3_rdna4::`: **46 passed, 0 failed, 2 ignored**
  (incl. `wave19a_dummy_fs_per_aspect_rp_raw_clears_and_d24_encode` and 7-mip
  `51x65` BC1 `ShiftCeil` layout assertions).
- `atrium-vk-icd`: **167 passed, 0 failed** across 12 binaries (`79` lib +
  `11` integration suites, incl.
  `linear_host_visible_image_pull_reads_back_device_writes`,
  `static_viewport_scissor_per_aspect_loadop_renderarea_and_clear_words`,
  `wave19a_d24s8_unadvertised_on_rdna4_and_multiview_per_view_clear_masks`, and
  `depth_only_pipeline_and_maintenance4_supported`).
- `python3 scripts/licence-audit.py atrium-spv-frontend atrium-rdna4-cmd atrium-vk-icd aqueduct-gpu-host`:
  `4 lockfiles, 164 crate versions, 0 failing, 0 not checked`.

### Bare-metal R9700 CTS & regression results

Evidence directories on `hostkey-r9700`:
- Baseline (Wave 18E `HEAD` `1e7fb097d4154458af1cf770c833ac100e2092fc`): `/root/evidence/wave19a-baseline`
- Final Wave 19A verification: `/root/evidence/wave19a-final2`
  (FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Group (`wave10-subset.txt`, 261 cases) | Wave 18E baseline | Wave 19A (`Pass/Fail/NS`) | Delta (18E -> 19A) |
|---|---|---|---|
| `dEQP-VK.draw.*` | `0 / 16 / 0` | **`16 / 0 / 0`** | `+16 Pass` (`100%` pass) |
| `dEQP-VK.dynamic_rendering.primary_cmd_buff.basic.*` | `0 / 15 / 0` | **`15 / 0 / 0`** | `+15 Pass` (`100%` pass) |
| `dEQP-VK.renderpass.dedicated_allocation.attachment.1.*` | `2 / 14 / 4` | **`14 / 0 / 6`** | `+12 Pass`, `2 -> NS` (`D24`) |
| `dEQP-VK.texture.filtering.*` | `4 / 8 / 3` | **`12 / 0 / 3`** | `+8 Pass` (`100%` supported) |
| `dEQP-VK.texture.compressed.*` | `2 / 6 / 7` | **`8 / 0 / 7`** | `+6 Pass` (`100%` supported) |
| `dEQP-VK.multiview.depth*` | `0 / 2 / 1` | **`2 / 0 / 1`** | `+2 Pass` (`100%` supported) |
| Remaining deferred groups (`compute`, `ray_query`, `info`, `sync`, `renderpass2`, `query_pool`, `pipeline.monolithic`, `image`, `api`) | `124 / 4 / 49` | `124 / 4 / 49` | `0` regressions |
| **Total (`wave10-subset.txt`, 261 cases)** | **`132 / 65 / 64` (`67.0%` sup.)** | **`191 / 4 / 66` (`97.9%` sup., `73.2%` total)** | **`+59 Pass`, `-61 Fail`, `0` regressions** |

Remaining `4` failures in `wave10-subset.txt` (deferred out of Wave 19A):
- Wave 19B (`3` cases):
  `dEQP-VK.compute.pipeline.basic.image_atomic_op_local_size_1`,
  `dEQP-VK.compute.pipeline.basic.image_atomic_op_local_size_8`,
  `dEQP-VK.ray_query.misc.dynamic_indexing`.
- Deferred feature checklist (`1` case):
  `dEQP-VK.info.device_mandatory_features` (~18 remaining unimplemented VK 1.2/1.3 features; `maintenance4` genuinely implemented).

All baseline regression suites and hardware safety checks passed alongside `wave10-subset.txt`:

- `wave18-expanded.txt` (159 cases): **`123 Pass / 0 Fail / 36 NotSupported`** (`100.0%` supported, `0` warnings, `0` waived)
- `dEQP-VK.api.smoke.*`: **`6/6 (100.0%)` PASS**
- `dEQP-VK.info.memory_limits`: **`1/1 (100.0%)` PASS**
- `rdna4-direct-gate` (`W1..W6`): **`6/6 ALL PASS`**
- `rdna4-vulkan-rt-gate` (`G1..G6`): **`6/6 ALL PASS`**
- `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`25/25` (`ALL 25 WORKLOADS PASSED`)**
- `--broaden` (`W1..W8`) Cold Run 0 + Warm Runs 1–3: **`ALL_PASS` (`4/4`)**:
  - `W1_CALIBRATION`: `16.60–16.82 us` (`256`), `46.58–65.04 us` (`1024`)
  - `W2_COMPUTE`: `4.76–4.80 us` GPU (`6990.51–7049.25 GFLOPS`)
  - `W3_GRAPHICS`: `164.00–166.94 us` GPU
  - `W4_RT_RAY_QUERY`: `1.96–2.00 us` GPU (`8192.00–8359.18 Mrays/s`, `12544/12544` hits)
  - `W5_SUSTAINED_COMPUTE`: `49.36–52.04 us` GPU (`10316.50–10876.64 GFLOPS`)
  - `W6_VRAM_BW`: `343.58–345.48 us` GPU (`582.74–585.97 GB/s`)
  - `W7_MULTI_DRAW_1080P`: `63.96–64.16 us` GPU (`15586.0–15634.8 FPS`)
  - `W8_RT_HEAVY`: `25.58–25.70 us` GPU (`10200.16–10248.01 Mrays/s`, `200192/200192` hits)
- 4-client multi-VMID soak (`x20` rounds): **`4/4`** (`SOAK_PASS client=0..3 rounds=20 completed=100%`)
- Isolation / idle / PCI restore: `gpu_wx=1`, `gfx_queues=1`, `ih_overflows=0`,
  `vm_faults=0`, `hangs=0`, `cp_errors=0`, `lockout_refused=0`, `resets_blamed=0`,
  `quota_refused=0`, `fences_failed=0`, `uq0` `1294 submits` (`queues lost to faults 0, hangs 0`),
  `uq1` `778 submits` (`queues lost to faults 0, hangs 0`), `IDLE_CHECK PASS`
  (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), clean host PCI restore
  (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
