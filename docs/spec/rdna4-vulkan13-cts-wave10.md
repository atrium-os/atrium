# RDNA4 Vulkan 1.3 Conformance Baseline — Wave 10 (Khronos VK-GL-CTS on FreeBSD 16 amd64)

Status: As-built record of Wave 10 (Khronos Vulkan Loader + VK-GL-CTS cross-build and bare-metal Radeon AI PRO R9700 / GFX12 verification).

## 1. Build & Test Configuration

- **Khronos Vulkan-Loader**: `v1.3.296` (with matching `Vulkan-Headers`), cross-compiled on Hostkey Ubuntu for FreeBSD 16.0-CURRENT `amd64` (`clang`/`lld` 19.1.1 against `/root/guest/sysroot`), producing `/root/vk-cts/out/libvulkan.so.1` linked solely against FreeBSD base libraries (`libc.so.7`, `libthr.so.3`, `libm.so.5`).
- **Khronos VK-GL-CTS**: `vulkan-cts-1.3.9.2` (`-DDEQP_TARGET=nullws`, 1-line FreeBSD `<malloc_np.h>` patch in `framework/delibs/debase/deMemory.c`), producing `/root/vk-cts/out/deqp-vk` (`/libexec/ld-elf.so.1`), `/root/vk-cts/out/vulkan-data.tar`, and ICD manifest `/root/vk-cts/out/atrium_icd.json` pointing at `libatrium_vk_icd.so`.
- **Pinned CTS Subset (261 cases)**: [rdna4-vulkan13-cts-wave10-cases.txt](rdna4-vulkan13-cts-wave10-cases.txt) covering `api.smoke`, `api.copy_and_blit`, `api.fill_and_update_buffer`, `info.*`, `compute.pipeline`, `draw.renderpass`, `draw.dynamic_rendering`, `dynamic_rendering.primary_cmd_buff`, `renderpass2.suballocation`, `renderpass.dedicated_allocation`, `multiview`, `query_pool`, `synchronization.basic/smoke`, `synchronization2.basic/smoke`, `pipeline.monolithic`, `texture.filtering`, `texture.compressed`, `image.load_store`, and `ray_query`.
- **Target Hardware**: AMD Radeon AI PRO R9700 (`1002:7551`, Navi 48 / `GFX12`, 32 GiB VRAM) under Vaahana KVM (`--vfio 0000:03:00.0`) inside FreeBSD 16.0-CURRENT `amd64` (`ATRIUM-NODEBUG`), driving `aqueduct-gpu-host --transport broker --backend rdna4-direct` (`caps=0x3fff0ee`) and `libatrium_vk_icd.so` via `libvulkan.so.1`.

## 2. Conformance Fixes Landed in Wave 10

1. **Persistent `HOST_COHERENT` mapped buffer readback** (`atrium-vk-icd`): Track `has_device_write_work` on `AtriumCommandBuffer` and pull dirty mapped ranges inside `sync_device_queue`, `vkGetFenceStatus`, and `vkWaitSemaphores` so clients like `deqp-vk` that keep staging buffers persistently mapped without calling `vkInvalidateMappedMemoryRanges` observe device writes immediately after sync.
2. **Vulkan 1.3 mandatory features & extension dependencies** (`atrium-vk-icd`): Advertise & validate `robust_buffer_access`, `robust_image_access` (`PhysicalDeviceImageRobustnessFeatures`), `shader_*_array_dynamic_indexing`, `descriptor_binding_*_update_after_bind` (`Vulkan12Features` & `DescriptorIndexingFeatures`), and `VK_KHR_pipeline_library` (spec dependency of `VK_KHR_ray_tracing_pipeline`).
3. **UNORM8 clear-color rounding** (`atrium-vk-icd`): Round float clear channels `(v * 255.0 + 0.5) as u8` in `encode_clear_rgba8` instead of truncating, fixing `dEQP-VK.api.smoke.*` 1-LSB background mismatches (`0.125 -> 32`, `0.25 -> 64`).
4. **Instance-scoped monotonic submit timeline** (`atrium-vk-icd`): Moved `timeline: AtomicU64` from `AtriumDevice` to `AtriumInstance` so creating multiple `VkDevice`s under a single `VkInstance` (as `deqp-vk` does) preserves strict monotonicity across `Session::last_timeline`.
5. **Fence timeout & wakeup semantics** (`atrium-vk-icd`): Added `Condvar` (`fence_notify`) and deadline loop in `vkWaitForFences` so unsubmitted unsignaled fences return `VK_TIMEOUT` without falsely marking them signaled (`dEQP-VK.synchronization.smoke.fences` now passes).
6. **Compute specialization constants & `BuiltIn WorkgroupSize`** (`aqueduct-gpu-host`, `atrium-spv-frontend`): Passed `state.spec_overrides` into `register_compute_pipeline` and resolved `BuiltIn WorkgroupSize` `OpSpecConstantComposite` in `atrium_spv_frontend::interface` (`dEQP-VK.compute.pipeline.basic.max_local_size_{x,y,z}` now pass).
7. **32-bit integer vertex formats, integer VS inputs & Vulkan-legal attribute offsets** (`aqueduct-gpu`, `atrium-rdna4-compiler`, `aqueduct-gpu-host`, `atrium-vk-icd`): Added `R32{,G32,G32B32,G32B32A32}_{SINT,UINT}` vertex formats, enabled `Scalar::I32` vertex input loading (`vertex_fetch.rs` & `isel.rs` with integer `.w = 1` default), and added `VertexInputState::validate_vulkan()` permitting `attr.offset + size > binding.stride` when backed by a larger buffer binding offset (`vktTextureTestUtil.cpp` layout).
8. **`VK_RENDERING_RESUMING_BIT` & `SUSPENDING_BIT`** (`atrium-vk-icd`): Honored dynamic rendering suspend/resume flags in `vkCmdBeginRendering` so resuming passes preserve contents even when `loadOp == CLEAR` and suspending passes defer resolves (cleared all 10 `dynamic_rendering` color comparison failures).
9. **Stencil-aspect buffer/image transfers** (`aqueduct-gpu-host`): Decoded `aspect_mask` in `BufferImageCopyRegion` (`direct_wave_a.rs`) and added 1 bpp `read_stencil_layer_rect` / `write_stencil_layer_rect` paths in `CopyImgToBuf` / `CopyBufToImg` (`direct.rs`), eliminating all remaining `native buffer write out of range` (`DeviceLost`) failures.

## 3. Bare-Metal R9700 Verification Results

Progression across the pinned 261-case `wave10-subset.txt` (66 `NotSupported`, 195 supported):

| Metric | Wave 10B baseline (`/root/evidence/20261206T102036Z`) | Wave 10C (`/root/evidence/20261206T105933Z`) | Wave 10D (`/root/evidence/20261206T111002Z`) |
|---|---:|---:|---:|
| Supported Pass | **102 / 195** (52.3%) | **129 / 195** (66.2%) | **129 / 195** (66.2%) |
| `Fail` | 73 | 60 | 66 |
| `DeviceLost` | **20** | 6 | **0** |
| `NotSupported` | 66 | 66 | 66 |

### Individual Group Summary (Wave 10D `/root/evidence/20261206T111002Z`)

- **`dEQP-VK.info.*` (`cts-info.qpa`)**: **16 / 17** supported PASS (19 total, 2 `NotSupported` (`device_memory_budget`, `device_group_peer_memory_features`), 1 Fail: `device_mandatory_features` — lists missing VK 1.2/1.3 optional-for-bringup bits such as texel-buffer dynamic indexing, subgroup broadcast/extended types, `imagelessFramebuffer`, `separateDepthStencilLayouts`, `inlineUniformBlock`, `pipelineCreationCacheControl`, `privateData`, `maintenance4`).
- **`dEQP-VK.api.smoke.*` (`cts-smoke.qpa`)**: **6 / 6 (100%) PASS**.
- **`dEQP-VK.api.copy_and_blit`**: **4 / 4 PASS**.
- **`dEQP-VK.api.fill_and_update_buffer`**: **15 / 15 PASS**.
- **`dEQP-VK.renderpass2.suballocation`**: **20 / 20 PASS**.
- **`dEQP-VK.synchronization.basic` & `synchronization2.basic`**: **13 / 13 PASS**.
- **`dEQP-VK.synchronization.smoke`**: **1 / 1** supported PASS (`fences` PASS, 2 NS).
- **`dEQP-VK.query_pool.occlusion_query`**: **13 / 13** supported PASS (1 NS).
- **`dEQP-VK.compute.pipeline`**: **19 / 22** supported PASS (3 NS; remaining 3 Fail: `ImageTexelPointer` `image_atomic_op` x2, `pkadd_immediate`).
- **`dEQP-VK.multiview`**: **13 / 15** supported PASS (`clear_attachments` 6/6, `draw_indexed` 6/6, `draw_indirect` 1/1; 2 depth comparison failures).
- **`dEQP-VK.texture.filtering` & `texture.compressed`**: 0 pipeline creation failures; **6 PASS**, 14 image comparison failures (mipmap / linear filtering cases), 10 NS.
- **`dEQP-VK.draw.renderpass` & `draw.dynamic_rendering`**: 0 `DeviceLost`; non-instanced `VertexFetch.vert` pipelines compile & draw (8 image diffs), 9 instanced/indirect pipelines fail `createGraphicsPipelines` (`type id 23 not found`).
- **`dEQP-VK.dynamic_rendering.primary_cmd_buff`**: 0 `DeviceLost`, **0 color image failures**, 15 depth image readback diffs (`vktDynamicRenderingTests.cpp:1229`).

### Wave 9 Silicon Regression Gates (Same `/root/evidence/20261206T111002Z` Run)

- `rdna4-direct-gate` (`W1`–`W6`): **6 / 6 ALL PASS**
- `rdna4-vulkan-rt-gate` (`G1`–`G6`): **6 / 6 ALL PASS**
- `loader_rdna4_vulkan13_rt_gate` (`L1`–`L25`): **25 / 25 ALL PASS**
- `sysctl dev.atrium_gpu_amd.0.isolation`: `ih_overflows=0`, `resets_blamed=0`, `cp_errors=0`, `fences_failed=0`, `vm_faults=0`, `hangs=0`, `grants_live=0` (`bos=18`, `vms=1` belong to the still-running broker idle session prior to teardown).
- Clean PCI host restoration verified: `0000:03:00.0=amdgpu 0000:03:00.1=snd_hda_intel`.
