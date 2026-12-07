# RDNA4 Vulkan 1.3 CTS Conformance (Wave 19B)

Status: **Implemented and verified on bare-metal R9700 (`GFX1201`)**.

Wave 19B clears the remaining **3** non-feature-checklist failures in the
Wave 10 CTS subset (`wave10-subset.txt`, 261 cases) on bare-metal AMD Radeon
AI PRO R9700 (`GFX1201`), advancing conformance from the Wave 19A baseline
(`191 Pass / 4 Fail / 66 NotSupported`, `97.9%` of supported cases) to
**`194 Pass / 1 Fail / 66 NotSupported`** (**`99.5%` of supported cases**,
`+3 Pass`, `-3 Fail`, leaving only `dEQP-VK.info.device_mandatory_features`,
with `0` regressions across all baseline CTS cases, `wave18-expanded.txt`,
gates, `--broaden`, and multi-VMID soak).

## Root causes and fixes

1. **Cluster 1 — Storage image atomics (`2` cases: `dEQP-VK.compute.pipeline.basic.image_atomic_op_local_size_{1,8}`)**
   ([atrium-gir/src/lib.rs](../../atrium-gir/src/lib.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-gir/src/verify.rs](../../atrium-gir/src/verify.rs),
   [atrium-gir/src/interp.rs](../../atrium-gir/src/interp.rs),
   [atrium-gir/src/passes/combine.rs](../../atrium-gir/src/passes/combine.rs),
   [atrium-rdna4-compiler/src/mir.rs](../../atrium-rdna4-compiler/src/mir.rs),
   [atrium-rdna4-compiler/src/emit.rs](../../atrium-rdna4-compiler/src/emit.rs),
   [atrium-rdna4-compiler/src/isel.rs](../../atrium-rdna4-compiler/src/isel.rs),
   [atrium-vk-icd/src/lib.rs](../../atrium-vk-icd/src/lib.rs)):
   - `atrium-vk-icd` did not advertise `VK_FORMAT_FEATURE_STORAGE_IMAGE_ATOMIC_BIT`
     on `R32_UINT` / `R32_SINT`, and GIR/RDNA4 lowering lacked native
     `IMAGE_ATOMIC_*` emission and GL2 device-scope coherence between
     `IMAGE_STORE` / `IMAGE_ATOMIC_*` and memory barriers.
   - Fix:
     - Advertise `STORAGE_IMAGE_ATOMIC` on `Fmt::R32_UINT` and `Fmt::R32_SINT`
       when `full_graphics` is enabled.
     - Add `Op::ImageAtomic` and `Op::ImageAtomicCompareExchange` in GIR (with
       `Val::ImageTexelPtr` lowering, verifier rules, interpreter support, and
       load-combine barrier handling).
     - Add `th` and `scope` fields to `MI::Image`, emit GFX12 `IMAGE_ATOMIC_*`
       (`TH = used`, `SCOPE = 2`, in-place `VDATA` with `DMASK = 0x3` for
       `IMAGE_ATOMIC_CMPSWAP`), set `SCOPE = 2` on `IMAGE_STORE`, and drain
       `S_WAIT_LOADCNT(0)` on `MI::Barrier`.

2. **Cluster 2 — Dynamic indexing into `rayQueryEXT[]` arrays, `OpCopyLogical`, and module-scope `Private` `OpVariable` (`1` case: `dEQP-VK.ray_query.misc.dynamic_indexing`)**
   ([atrium-spv-frontend/src/interface.rs](../../atrium-spv-frontend/src/interface.rs),
   [atrium-spv-frontend/src/functions.rs](../../atrium-spv-frontend/src/functions.rs),
   [atrium-spv-frontend/tests/dynamic_access_chain.rs](../../atrium-spv-frontend/tests/dynamic_access_chain.rs),
   [atrium-gir/src/lib.rs](../../atrium-gir/src/lib.rs),
   [atrium-gir/src/build.rs](../../atrium-gir/src/build.rs),
   [atrium-gir/src/interp.rs](../../atrium-gir/src/interp.rs),
   [atrium-rdna4-compiler/src/mir.rs](../../atrium-rdna4-compiler/src/mir.rs),
   [atrium-rdna4-compiler/src/emit.rs](../../atrium-rdna4-compiler/src/emit.rs),
   [atrium-rdna4-compiler/src/spill.rs](../../atrium-rdna4-compiler/src/spill.rs),
   [atrium-rdna4-compiler/src/lib.rs](../../atrium-rdna4-compiler/src/lib.rs),
   [atrium-rdna4-compiler/src/isel.rs](../../atrium-rdna4-compiler/src/isel.rs),
   [atrium-rdna4-compiler/src/rt.rs](../../atrium-rdna4-compiler/src/rt.rs)):
   - `dEQP-VK.ray_query.misc.dynamic_indexing` (SPIR-V 1.4) combines three
     unsupported patterns: (a) whole-struct `OpLoad` from an SSBO followed by
     `OpCopyLogical` into a `Function` struct `OpVariable`, (b) a module-scope
     `StorageClass::Private` `OpVariable` holding `rayQueryEXT[48]` (`OpTypeArray`
     of `OpTypeRayQueryKHR`), and (c) dynamic `OpAccessChain` indexing into that
     `rayQueryEXT[48]` array across `RayQueryInitializeKHR` and
     `RayQueryProceedKHR`.
   - Fix:
     - Frontend: support whole-struct `SpvOp::Load`, `SpvOp::CopyLogical`
       struct/pointer propagation alongside `SpvOp::CopyObject`, `Type::RayQuery`
       local sizing (`16` B so `rayQueryEXT[48]` = `768 <= 4096` B), and
       module-scope referenced `StorageClass::Private` `Op::LocalAlloc` emission
       via shared `alloc_local_variable` in `entry_prelude` (skipping scalar
       `Type::RayQuery` so non-arrayed queries stay register-only).
     - GIR: add `Function::ray_query_arrays: Vec<(u32, u32)>` (`1..=256`) and
       `rq_index: Option<ValueId>` on all six `Op::RayQuery*` variants, routing
       indexed `Private` `Type::RayQuery` pointers into `(rq, Some(idx))` and
       zeroing the placeholder `privates` slot.
     - RDNA4 compiler: reserve `count * 80` scratch dwords (`48` state dwords +
       `32` LDS traversal stack dwords per element) above register spills via
       `base_scratch_dwords`, disable `rt_fast_traversal` when
       `!f.ray_query_arrays.is_empty()`, add indexed `vaddr: Option<O>` (`SVE=1`)
       and `S_WAIT_STORECNT(0)` RAW hazard guards to `MI::Scratch`, clamp
       indices with `V_MIN_U32(idx, count - 1)`, and reload/save `RayQueryRegs` +
       active LDS stack around each indexed `Op::RayQuery*`.

## Verification

### Host unit tests & licence audit

- `atrium-spv-frontend`: **60 passed, 0 failed** across 12 test binaries
  (`16` lib, `2` `atomic_iadd`, `5` `bindless`, `2` `constant_color`, `3`
  `dynamic_access_chain`, `5` `i64_f16_msaa`, `6` `i8_i16_dot`, `3`
  `image_sample`, `4` `multiview_subpass`, `1` `passthrough_vertex`, `12`
  `security_regressions`, `1` `ssbo_bindings`).
- `atrium-gir`: **44 passed, 0 failed** across 12 test targets (`3` `bindless`,
  `1` `desktop`, `4` `graphics`, `4` `i64_f16_msaa`, `3` `i8_i16_dot`, `12`
  `interp`, `3` `multiview_subpass`, `4` `passes`, `7` `security_regressions`,
  `2` `tier2`, `1` `tierb`, incl. `storage_image_atomic_and_cmpxchg_interp` and
  `ray_query_array_dynamic_indexing_interp`).
- `atrium-rdna4-compiler`: **89 passed, 0 failed** across 14 test binaries (`9`
  lib + `13` integration suites, incl.
  `rdna4_compiles_storage_image_atomics_and_store_scope`,
  `rdna4_compiles_dynamically_indexed_ray_query_array_with_scratch`, and
  `spv_dynamic_indexing_private_ray_query_array_and_copy_logical_e2e`).
- `aqueduct-gpu-host --lib -- tier3_rdna4::`: **46 passed, 0 failed, 2 ignored**.
- `atrium-vk-icd`: **167 passed, 0 failed** across 12 test targets (`79` lib +
  `11` integration suites).
- `python3 scripts/licence-audit.py atrium-spv-frontend atrium-gir atrium-rdna4-compiler aqueduct-gpu-host atrium-vk-icd`:
  `5 lockfiles, 219 crate versions, 0 failing, 0 not checked`.

### Bare-metal R9700 CTS & regression results

Evidence directory on `hostkey-r9700`:
- Final Wave 19B verification: `/root/evidence/wave19b-final3`
  (FreeBSD `16.0-CURRENT` `ATRIUM-NODEBUG`, `gpu_wx=1`, `gfx_queues=1`,
  `FINAL_RC=0`).

| Group (`wave10-subset.txt`, 261 cases) | Wave 19A | Wave 19B (`Pass/Fail/NS`) | Delta (19A -> 19B) |
|---|---|---|---|
| `dEQP-VK.compute.pipeline.basic.image_atomic_op_local_size_{1,8}` | `0 / 2 / 0` | **`2 / 0 / 0`** | `+2 Pass` |
| `dEQP-VK.ray_query.misc.dynamic_indexing` | `0 / 1 / 0` | **`1 / 0 / 0`** | `+1 Pass` |
| `dEQP-VK.info.device_mandatory_features` | `0 / 1 / 0` | `0 / 1 / 0` | Deferred checklist |
| Remaining 257 cases in `wave10-subset.txt` | `191 / 0 / 66` | `191 / 0 / 66` | `0` regressions |
| **Total (`wave10-subset.txt`, 261 cases)** | **`191 / 4 / 66` (`97.9%` sup.)** | **`194 / 1 / 66` (`99.5%` sup., `74.3%` total)** | **`+3 Pass`, `-3 Fail`, `0` regressions** |

Only remaining failure in `wave10-subset.txt`:
- `dEQP-VK.info.device_mandatory_features` (missing unimplemented optional/mandatory feature checklist bits, tracked after Wave 19B).

All baseline regression suites and hardware safety checks passed alongside `wave10-subset.txt`:

- `wave18-expanded.txt` (159 cases): **`123 Pass / 0 Fail / 36 NotSupported`** (`77.4%` total, `100.0%` supported, `0` warnings, `0` waived)
- `dEQP-VK.api.smoke.*`: **`6/6 (100.0%)` PASS**
- `dEQP-VK.info.memory_limits`: **`1/1 (100.0%)` PASS**
- `rdna4-direct-gate` (`W1..W6`): **`6/6 ALL PASS`**
- `rdna4-vulkan-rt-gate` (`G1..G6`): **`6/6 ALL PASS`**
- `loader_rdna4_vulkan13_rt_gate` (`L1..L25`): **`25/25` (`ALL 25 WORKLOADS PASSED`)**
- `--broaden` (`W1..W8`) Cold Run 0 + Warm Runs 1–3: **`ALL_PASS` (`4/4`)**:
  - `W1_CALIBRATION`: `16.56–16.82 us` (`256`), `46.78–65.12 us` (`1024`)
  - `W2_COMPUTE`: `4.76–4.80 us` GPU (`6990.51–7049.25 GFLOPS`)
  - `W3_GRAPHICS`: `164.20–165.88 us` GPU
  - `W4_RT_RAY_QUERY`: `2.00 us` GPU (`8192.00 Mrays/s`, `12544/12544` hits)
  - `W5_SUSTAINED_COMPUTE`: `49.32–52.12 us` GPU (`10300.67–10885.46 GFLOPS`)
  - `W6_VRAM_BW`: `343.66–345.22 us` GPU (`583.18–585.83 GB/s`)
  - `W7_MULTI_DRAW_1080P`: `64.10–64.36 us` GPU (`15537.6–15600.6 FPS`)
  - `W8_RT_HEAVY`: `25.60–25.72 us` GPU (`10192.22–10240.00 Mrays/s`, `200192/200192` hits)
- 4-client multi-VMID soak (`x20` rounds): **`4/4`** (`SOAK_PASS client=0..3 rounds=20 completed=100%`)
- Isolation / idle / PCI restore: `gpu_wx=1`, `gfx_queues=1`, `ih_overflows=0`,
  `vm_faults=0`, `hangs=0`, `cp_errors=0`, `lockout_refused=0`, `resets_blamed=0`,
  `quota_refused=0`, `fences_failed=0`, `dummy_dirty=0`, `IDLE_CHECK PASS`
  (`bos=0 vms=0 gfx=0 mem=193 pwr=12 busy=0`), clean host PCI restore
  (`0000:03:00.0=amdgpu`, `0000:03:00.1=snd_hda_intel`).
