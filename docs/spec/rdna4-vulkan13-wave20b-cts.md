# RDNA4 Vulkan 1.3 CTS Conformance (Wave 20B)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 20B implements the final **5** previously missing mandatory Vulkan 1.2/1.3
texel-buffer indexing and update-after-bind features (plus
`shaderStorageTexelBufferArrayNonUniformIndexing`), making
`dEQP-VK.info.device_mandatory_features` **PASS** on bare-metal AMD Radeon AI
PRO R9700 (`GFX1201`), and brings `wave10-subset.txt` to
**`195 Pass / 0 Fail / 66 NotSupported` (`100.0%` of supported cases)** and
`wave20b-cts.txt` to **`28 Pass / 0 Fail / 1 NotSupported` (`100.0%` of
supported cases)** with **`0` GPU VM faults**, **`0` regressions**, and **`0`
hangs**.

## Implemented mandatory & descriptor-indexing features

1. `shaderUniformTexelBufferArrayDynamicIndexing` (`VK_TRUE`)
2. `shaderStorageTexelBufferArrayDynamicIndexing` (`VK_TRUE`)
3. `shaderUniformTexelBufferArrayNonUniformIndexing` (`VK_TRUE`)
4. `descriptorBindingUniformTexelBufferUpdateAfterBind` (`VK_TRUE`)
5. `descriptorBindingStorageTexelBufferUpdateAfterBind` (`VK_TRUE`)
6. `shaderStorageTexelBufferArrayNonUniformIndexing` (`VK_TRUE`)

## Architecture and fixes

1. **Aqueduct wire protocol (`DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER = 4`, `DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER = 5`)**
   ([aqueduct-gpu/src/frame.rs](../../aqueduct-gpu/src/frame.rs),
   [aqueduct-gpu/src/lib.rs](../../aqueduct-gpu/src/lib.rs)):
   - Reuses the 36-byte `DescriptorWrite` layout for both `BindDescriptors`
     and `BindDescriptorArray`, carrying `buffer_id`, `image_id = VkFormat (u32)`,
     `offset`, and `range`.
   - Added `DescriptorWrite::uniform_texel_buffer` and
     `DescriptorWrite::storage_texel_buffer` constructors.

2. **GFX12 `SQ_RSRC_IMG_1D` texel-buffer descriptors & `R32Uint`/`R32Sfloat` color promotion**
   ([atrium-rdna4-cmd/src/descriptors.rs](../../atrium-rdna4-cmd/src/descriptors.rs),
   [atrium-rdna4-cmd/src/graphics.rs](../../atrium-rdna4-cmd/src/graphics.rs)):
   - Added `SQ_RSRC_IMG_TYPE_1D = 8`, `MAX_TEXEL_BUFFER_ELEMENTS = 65_536`, and
     `ImageViewType::Tex1D`, building 8-dword `SQ_IMG_RSRC` headers pointing at
     `buffer_va + offset` (`width in 1..=65536`, `height = 1`, `SW_MODE_LINEAR`,
     `WORD4 = 0`).
   - Added `ColorFormat::{R32Uint, R32Sfloat}` so single-channel `R32_UINT` and
     `R32_SFLOAT` targets can serve both as storage images and color
     attachments (required by `dEQP-VK.api.buffer_view.access.suballocation.*`).

3. **SPIR-V frontend, GIR, and GFX12 shader validator/ISEL**
   ([atrium-spv-frontend/src/lib.rs](../../atrium-spv-frontend/src/lib.rs),
   [atrium-spv-frontend/src/interface.rs](../../atrium-spv-frontend/src/interface.rs),
   [atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [aqueduct-gpu-host/src/shader_validator.rs](../../aqueduct-gpu-host/src/shader_validator.rs)):
   - Allowed `SampledBuffer`, `ImageBuffer`, and the four
     `*TexelBufferArray{Dynamic,NonUniform}Indexing` capabilities.
   - Classified `TypeSampledImage(ImageDimensionality::Buffer)` arrays as
     `DescriptorArrayKind::SampledImage` (32-byte `SQ_IMG_RSRC` stride, zero
     sampler slots) and mapped `ImageDimensionality::Buffer` to `ImageDim::Dim1D`
     in GIR.
   - Propagated `OpDecorate NonUniform` on `OpImage` in `SpvOp::Image`, re-emitting
     `Op::ImageHandleIndexed` for `dEQP-VK.descriptor_indexing.uniform_texel_buffer_minNonUniform`.
   - Added end-to-end tests in
     [atrium-spv-frontend/tests/wave20b_texel_buffers.rs](../../atrium-spv-frontend/tests/wave20b_texel_buffers.rs),
     [atrium-gir/tests/wave20b_texel_buffers.rs](../../atrium-gir/tests/wave20b_texel_buffers.rs),
     and
     [atrium-rdna4-compiler/tests/wave20b_texel_buffers.rs](../../atrium-rdna4-compiler/tests/wave20b_texel_buffers.rs).

4. **Host daemon descriptor binding & Vulkan ICD `VkBufferView` + `UPDATE_AFTER_BIND`**
   ([aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct_wave_a.rs),
   [aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs),
   [atrium-vk-icd/src/residency.rs](../../atrium-vk-icd/src/residency.rs),
   [atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - Added `BoundDescEntry::TexelBuffer`, `BoundDescriptors::texel_buffers`,
     texel-buffer scalar/array resolution (`VK_WHOLE_SIZE` clamped to
     `65536 * blk_bytes`), and `Tex1D` descriptor packing in
     `pack_full_descriptor_table_with_arrays`.
   - Promoted `VK_FORMAT_R32_UINT` (98) and `VK_FORMAT_R32_SFLOAT` (100) to
     `DirectImageKind::Color` in `vk_format_to_image_kind`, and synced
     `is_color_4bpp`, `vkGetPhysicalDeviceFormatProperties`, and
     `vkGetPhysicalDeviceImageFormatProperties` in `atrium-vk-icd` so 4-bpp
     alignment/size requirements match between client and daemon.
   - Implemented real `vkCreateBufferView` / `vkDestroyBufferView` (bounded by
     `MAX_BUFFER_VIEWS = 65_536`, checked against texel alignment/bounds and
     cleared on `vkDestroyDevice`), texel-buffer feature/format properties,
     explicit `UPDATE_AFTER_BIND` descriptor-type allowlist validation,
     descriptor write/template wiring (`ty = 4 | 5`), and dirty-range flush tracking.

## Verification

### Host unit tests & licence audit

- `aqueduct-gpu`: **67 passed, 0 failed** (`39` lib + `28` integration)
- `atrium-rdna4-cmd`: **49 passed, 0 failed** (`41` lib + `8` integration, incl. `tex1d_texel_buffer_descriptor_boundaries`)
- `atrium-spv-frontend`: **63 passed, 0 failed** (`16` lib + `47` integration, incl. `wave20b_texel_buffers`)
- `atrium-gir`: **47 passed, 0 failed** (`0` lib + `47` integration, incl. `wave20b_texel_buffers`)
- `atrium-rdna4-compiler`: **90 passed, 0 failed** (`9` lib + `81` integration, incl. `wave20b_texel_buffers`)
- `atrium-vk-icd`: **169 passed, 0 failed** (`81` lib + `88` integration, incl. `wave20b_texel_buffer_views_and_uab_unit`)
- `aqueduct-gpu-host --lib -- shader_validator tier3_rdna4::`: **97 passed, 0 failed, 2 ignored** (incl. `texel_buffer_scalar_and_array_pack_tex1d_rsrc`)
- `python3 scripts/licence-audit.py aqueduct-gpu atrium-rdna4-cmd atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-vk-icd aqueduct-gpu-host`:
  `7 lockfiles, 219 crate versions, 0 failing, 0 not checked`.

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`:
- Final Wave 20B verification: `/root/evidence/wave20b-final`
  (FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| `wave10-subset.txt` (261 cases) | **`195 / 0 / 66`** (`74.7%` total, `100.0%` supported) | `dEQP-VK.info.device_mandatory_features` **PASS** (`0` failed, `0` warnings, `0` waived) |
| `wave20b-cts.txt` (29 cases) | **`28 / 0 / 1`** (`96.6%` total, `100.0%` supported) | All 18 `descriptor_indexing.*texel_buffer*` + `storage_buffer_after_bind_in_loop{,_lifetime}` + `buffer_view.access.{suballocation,uniform_texel_buffer,storage_texel_buffer}.*` PASS; `uniform_storage_texel_buffer.bind_as_storage.r8g8b8a8_unorm` `NotSupported` (`VK_KHR_maintenance5`) |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`88.7%` total, `100.0%` supported) | `0` regressions |
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`88.7%` total, `100.0%` supported) | `0` regressions |
| `dEQP-VK.api.smoke.*` | **`6 / 6` (`100.0%`)** | `0` failed |
| `dEQP-VK.info.memory_limits` | **`1 / 1` (`100.0%`)** | `0` failed |
| `rdna4-direct-gate` (`W1..W6`) | **`6 / 6 ALL PASS`** | |
| `rdna4-vulkan-rt-gate` (`G1..G6`) | **`6 / 6 ALL PASS`** | |
| `loader_rdna4_vulkan13_rt_gate` (`L1..L25`) | **`25 / 25` (`ALL 25 WORKLOADS PASSED`)** | |
| `--broaden` (`W1..W8`, Cold Run 0 + Warm Runs 1–3) | **`4 / 4 ALL_PASS`** | `W2` `6990.51–7049.25 GFLOPS`, `W4` `8192.00–8359.18 Mrays/s`, `W5` `10316.50–10850.26 GFLOPS`, `W6` `582.88–586.96 GB/s`, `W7` `15518.3–15605.5 FPS`, `W8` `10192.22–10240.00 Mrays/s` |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `ih_overflows=0`, `vm_faults=0`, `hangs=0`, `cp_errors=0`, `lockout_refused=0`, `resets_blamed=0`, `quota_refused=0`, `fences_failed=0`, `dummy_dirty=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |
