# RDNA4 Vulkan 1.3 CTS Conformance (Wave 20A)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 20A implements **12 of the 17** previously missing features in
`dEQP-VK.info.device_mandatory_features` on bare-metal AMD Radeon AI PRO R9700
(`GFX1201`), together with their **8** promoted VK 1.2/1.3 device extensions and
the underlying compiler, ICD, and GPU-host fixes required to pass their CTS
workloads cleanly. Conformance advances across all CTS suites with **`0`
failures** on `wave20a-cts.txt` (**`47 Pass / 0 Fail / 6 NotSupported`**, `100%`
of supported cases), **`+18` new subgroup passes** on `wave18-expanded.txt`
(**`141 Pass / 0 Fail / 18 NotSupported`**, up from `123/0/36`), and
`dEQP-VK.info.device_mandatory_features` reduced from **17** missing features to
only the **5** Wave 20B texel-buffer indexing / update-after-bind features,
with **`0` GPU VM faults**, **`0` regressions**, and **`0` hangs**.

## Implemented mandatory features & promoted device extensions

- **12 mandatory features enabled** (where `caps.full_graphics` is supported):
  1. `privateData` (`VK_EXT_private_data`, VK 1.3)
  2. `pipelineCreationCacheControl` (`VK_EXT_pipeline_creation_cache_control`, VK 1.3)
  3. `imagelessFramebuffer` (`VK_KHR_imageless_framebuffer`, VK 1.2)
  4. `separateDepthStencilLayouts` (`VK_KHR_separate_depth_stencil_layouts`, VK 1.2)
  5. `inlineUniformBlock` (`VK_EXT_inline_uniform_block`, VK 1.3)
  6. `descriptorBindingInlineUniformBlockUpdateAfterBind` (`VK_EXT_inline_uniform_block`, VK 1.3)
  7. `descriptorBindingUpdateUnusedWhilePending` (VK 1.2 descriptor indexing)
  8. `descriptorBindingAccelerationStructureUpdateAfterBind` (`VK_EXT_descriptor_indexing` / `VK_KHR_acceleration_structure`)
  9. `subgroupSizeControl` (`VK_EXT_subgroup_size_control`, VK 1.3)
  10. `computeFullSubgroups` (`VK_EXT_subgroup_size_control`, VK 1.3)
  11. `subgroupBroadcastDynamicId` + `shaderSubgroupExtendedTypes` (`VK_KHR_shader_subgroup_extended_types`, VK 1.2)
  12. `vulkanMemoryModel` + `vulkanMemoryModelDeviceScope` (`VK_KHR_vulkan_memory_model`, VK 1.2)
- **8 promoted device extensions advertised under `caps.full_graphics`**:
  `VK_EXT_private_data`, `VK_EXT_pipeline_creation_cache_control`,
  `VK_KHR_imageless_framebuffer`, `VK_KHR_separate_depth_stencil_layouts`,
  `VK_EXT_inline_uniform_block`, `VK_EXT_subgroup_size_control`,
  `VK_KHR_shader_subgroup_extended_types`, `VK_KHR_vulkan_memory_model`.

## Root causes and fixes

1. **Private data, pipeline creation cache control, imageless framebuffers, immutable samplers, resolve attachments, inline UBOs, and descriptor indexing**
   ([atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs),
   [atrium-vk-icd/src/residency.rs](../../atrium-vk-icd/src/residency.rs)):
   - Implemented `vkCreatePrivateDataSlot` / `vkDestroyPrivateDataSlot` /
     `vkSetPrivateData` / `vkGetPrivateData` bounded by `MAX_PRIVATE_DATA_SLOTS = 512`
     and `MAX_PRIVATE_DATA_ENTRIES = 65_536`.
   - Implemented `pipelineCreationCacheControl` (`EARLY_RETURN` /
     `FAIL_ON_PIPELINE_COMPILE_REQUIRED`, cache hit/miss feedback flags, and
     `CachedPipelineKind::RayTracing = 2` with `rt_pipeline_key_hash`).
   - Added `VK_FRAMEBUFFER_CREATE_IMAGELESS_BIT` + `VkFramebufferAttachmentsCreateInfo`
     + `VkRenderPassAttachmentBeginInfo` image view binding,
     `separateDepthStencilLayouts`, `VK_EXT_inline_uniform_block`
     (`MAX_INLINE_UNIFORM_BLOCK_SIZE = 256`,
     `MAX_INLINE_UNIFORM_BLOCKS_PER_SET = 4`, inline write & template support),
     `descriptorBindingUpdateUnusedWhilePending`, and
     `descriptorBindingAccelerationStructureUpdateAfterBind`.
   - Added `VkDescriptorSetLayoutBinding::pImmutableSamplers` tracking across
     descriptor set layout creation, set allocation, `vkUpdateDescriptorSets`,
     descriptor update templates, and sampler/layout destruction.
   - Wired `pResolveAttachments` into `vkCreateRenderPass`,
     `vkCreateRenderPass2`, and `begin_rp_subpass`, and moved `pending_resolves`
     drain into `end_current_subpass`.

2. **Vulkan Memory Model (`OpMemoryBarrier`) and SPIR-V 1.6 `OpExecutionModeId` (`LocalSizeId`)**
   ([atrium-spv-ir/src/lib.rs](../../atrium-spv-ir/src/lib.rs),
   [atrium-spv-backend-cranelift/src/lib.rs](../../atrium-spv-backend-cranelift/src/lib.rs),
   [atrium-spv-backend-bespoke/src/lib.rs](../../atrium-spv-backend-bespoke/src/lib.rs),
   [atrium-spv-backend-bespoke-x86/src/vcode.rs](../../atrium-spv-backend-bespoke-x86/src/vcode.rs),
   [atrium-spv-frontend/src/lib.rs](../../atrium-spv-frontend/src/lib.rs),
   [atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/wave20a_vmm.rs](../../atrium-spv-frontend/tests/wave20a_vmm.rs),
   [aqueduct-gpu-host/src/shader_validator.rs](../../aqueduct-gpu-host/src/shader_validator.rs)):
   - Allowed `Capability::VulkanMemoryModel` and
     `Capability::VulkanMemoryModelDeviceScope` in both `atrium-spv-frontend`
     and `aqueduct-gpu-host/src/shader_validator.rs`.
   - Added `Op::MemoryBarrier` through `atrium-spv-ir`, CPU backends, GIR, and
     RDNA4 MIR/ISEL/emit (lowering to GFX12 `GLOBAL_WBINV` on `ENC_VGLOBAL` with
     `SADDR=NULL`, `SCOPE=2` plus waitcnt/LDS drain).
   - Wrapped `rspirv::dr::Loader` in `ExecModeIdLoader` to capture
     `Op::ExecutionModeId` (SPIR-V 1.6 `LocalSizeId`) into
     `module.execution_modes`.

3. **Extended-type subgroups (`I8`/`I16`/`F16`/`I64`), `F16` ALU/cmp widening, dynamic `Broadcast`, and sub-32-bit private VGPR accesses**
   ([atrium-gir/src/lib.rs](../../atrium-gir/src/lib.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-gir/src/verify.rs](../../atrium-gir/src/verify.rs),
   [atrium-gir/src/interp.rs](../../atrium-gir/src/interp.rs),
   [atrium-gir/src/passes/combine.rs](../../atrium-gir/src/passes/combine.rs),
   [atrium-gir/tests/wave20a_subgroups.rs](../../atrium-gir/tests/wave20a_subgroups.rs),
   [atrium-rdna4-compiler/src/mir.rs](../../atrium-rdna4-compiler/src/mir.rs),
   [atrium-rdna4-compiler/src/isel.rs](../../atrium-rdna4-compiler/src/isel.rs),
   [atrium-rdna4-compiler/src/emit.rs](../../atrium-rdna4-compiler/src/emit.rs),
   [atrium-rdna4-compiler/tests/wave20a_subgroups_vmm.rs](../../atrium-rdna4-compiler/tests/wave20a_subgroups_vmm.rs),
   [atrium-rdna4-compiler/tests/security_regressions.rs](../../atrium-rdna4-compiler/tests/security_regressions.rs)):
   - Extended GIR and RDNA4 subgroup lowering for `I8`/`I16`/`F16`/`I64`
     (`wave_scan_i64`) and dynamic subgroup ID `Broadcast` via `DS_BPERMUTE_B32`.
   - Added `F16 -> F32 -> F16` widening/narrowing (`map_float_n`) in GIR for
     binary, unary, `FRem`, `Fma`, and float comparison ops.
   - Added both constant-offset and dynamic-offset OOB-safe `V_CMP_EQ_U32` +
     `V_CNDMASK_B32` muxing for sub-32-bit (`I8`/`I16`/`F16`) `Space::Private`
     VGPR loads and stores (resolving `dEQP-VK.subgroups.ballot_broadcast.compute.subgroupbroadcast_float16_t`).

4. **GFX12 SQC I-cache prefetch trailing guard page**
   ([aqueduct-gpu-host/src/tier3_rdna4/direct.rs](../../aqueduct-gpu-host/src/tier3_rdna4/direct.rs)):
   - `EXEC_SLAB_BYTES` (`256 KiB` at `0x1000_0000`) previously had no trailing
     mapped guard page, causing GFX12 SQC instruction-cache prefetch past the
     last mapped page to trigger GPU VM faults (`8 IVs at 0x10040000`, `36`
     `DeviceLost` failures in `wave18-expanded.txt`).
   - Added `EXEC_PREFETCH_GUARD_BYTES = PAGE_SIZE` (`4096`), raised
     `EXEC_SLAB_BYTES` to `1 MiB`, zero-filled exec slabs and standalone tail
     padding, and rotated full slabs into `retired_exec_slabs: Vec<ExecSlab>`
     (cleared in `DirectState::drop`).

## Verification

### Host unit tests & licence audit

- `atrium-spv-frontend`: **62 passed, 0 failed**
- `atrium-gir`: **46 passed, 0 failed**
- `atrium-rdna4-compiler`: **93 passed, 0 failed** (`security_regressions` `18/18`,
  `wave20a_subgroups_vmm` `4/4`)
- `atrium-vk-icd`: **168 passed, 0 failed** (incl. `wave20a_mandatory_features_e2e_unit`)
- `aqueduct-gpu-host --lib -- shader_validator`: **50 passed, 0 failed**
- `aqueduct-gpu-host --lib -- tier3_rdna4::`: **46 passed, 0 failed, 2 ignored**
- `python3 scripts/licence-audit.py atrium-spv-ir atrium-spv-backend-cranelift atrium-spv-backend-bespoke atrium-spv-backend-bespoke-x86 atrium-spv-frontend atrium-gir atrium-rdna4-compiler atrium-vk-icd aqueduct-gpu-host`:
  `9 lockfiles, 249 crate versions, 0 failing, 0 not checked`.

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`:
- Final Wave 20A verification: `/root/evidence/wave20a-final`
  (FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`).

| Suite | Result (`Pass / Fail / NotSupported`) | Notes |
|---|---|---|
| `wave20a-cts.txt` (53 cases) | **`47 / 0 / 6`** (`88.7%` total, `100.0%` supported) | `0` warnings, `0` waived; `private_data.buffer_*`, `creation_cache_control.*`, `imageless_framebuffer.color{_resolve,}`, `subgroup*_{int8_t,int16_t,float16_t,int64_t}`, `allow_varying_subgroup_size*_spirv16`, `memory_model.message_passing.ext.*`, `inline_uniform_block_*`, `{sampled_image,storage_buffer}_after_bind*` PASS |
| `wave18-expanded.txt` (159 cases) | **`141 / 0 / 18`** (`88.7%` total, `100.0%` supported) | `+18 Pass`, `-18 NotSupported` over Wave 19B (`123/0/36`), `0` regressions |
| `wave10-subset.txt` (261 cases) | **`194 / 1 / 66`** (`74.3%` total, `99.5%` supported) | Only `dEQP-VK.info.device_mandatory_features` fails |
| `dEQP-VK.api.smoke.*` | **`6 / 6` (`100.0%`)** | `0` failed |
| `dEQP-VK.info.memory_limits` | **`1 / 1` (`100.0%`)** | `0` failed |
| `rdna4-direct-gate` (`W1..W6`) | **`6 / 6 ALL PASS`** | |
| `rdna4-vulkan-rt-gate` (`G1..G6`) | **`6 / 6 ALL PASS`** | |
| `loader_rdna4_vulkan13_rt_gate` (`L1..L25`) | **`25 / 25` (`ALL 25 WORKLOADS PASSED`)** | |
| `--broaden` (`W1..W8`, Cold Run 0 + Warm Runs 1–3) | **`4 / 4 ALL_PASS`** | `W2` `6990.51–7049.25 GFLOPS`, `W4` `8359.18 Mrays/s`, `W5` `10332.39–10885.46 GFLOPS`, `W6` `583.25–586.72 GB/s`, `W7` `15561.8–15610.4 FPS`, `W8` `10192.22–10240.00 Mrays/s` |
| 4-client multi-VMID soak (`x20` rounds) | **`4 / 4 SOAK_PASS`** | `client=0..3 rounds=20 completed=100%` |
| Isolation / idle / PCI restore | **Clean** | `ih_overflows=0`, `vm_faults=0`, `hangs=0`, `cp_errors=0`, `lockout_refused=0`, `resets_blamed=0`, `quota_refused=0`, `fences_failed=0`, `dummy_dirty=0`, `IDLE_CHECK PASS` (`bos=0 vms=0 gfx=0 mem=365 pwr=14 busy=0`), PCI restored (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`) |

Remaining `dEQP-VK.info.device_mandatory_features` items (**5**, deferred to Wave 20B):
- `shaderUniformTexelBufferArrayDynamicIndexing`
- `shaderStorageTexelBufferArrayDynamicIndexing`
- `shaderUniformTexelBufferArrayNonUniformIndexing`
- `descriptorBindingUniformTexelBufferUpdateAfterBind`
- `descriptorBindingStorageTexelBufferUpdateAfterBind`
