# GPU buffer export: the owner's CPU mapping and the shared surface

Status: **proposed, in review (2026-12-25).** No code yet. Kernel work waits on
the game engine's 1080p readback number for the current Ludus path (one 8-bit
image a frame, 8.3 MB).

One export mechanism with two uses:

1. **The owner's CPU mapping.** An app's ICD maps its own host-visible memory
   directly, instead of the shadow copy it pulls over the executor socket
   (`pull_mapped_ranges`), which costs about 550 MB/s on gfx1036
   (`docs/igpu-runs/igpu-20261225T191147Z-htile`, pull-prof). On gfx1036 the
   executor's own memcpy out of the BO runs at about 10 GB/s.
2. **The shared surface** (`fresco-surfaces.md` §2.3). frescod imports an app's
   surface image read-only into its own VM and samples it, with no copy.

## 1. What exists

- An rdna2 BO fd mmaps (`rdna2_fe_bo_mmap`): `MAP_SHARED` only, page-aligned
  ranges inside the BO, `cap_maxprot` honoured. The device pager's ctor takes
  a BO reference, and its dtor drops it.
- RDNA4 (`atrium-gpu-amd/rs/bo.rs`) has `BO_EXPORT_SHARE` and
  `BO_IMPORT_SHARE`. The share fd is installed `FREAD` and is immutable.
- rdna2 (`rdna2/fe/ioctl.rs`) returns `EOPNOTSUPP` for both.
- The ICD has no executor-side object for a `VkDeviceMemory`. Each buffer or
  image bound to it is its own executor resource, and buffers come from the
  executor's staging slabs (`choose_buffer_slab_tier`: small, large or
  dedicated).

## 2. Decisions (reviewer, 2026-12-25)

1. **A map-only file object made by the kernel**, not a capability-limited
   BO fd.
   - It allows `mmap` and `fstat` only: no ioctl, no export, no `PROT_EXEC`.
   - Rights the executor would have to set correctly on every path are
     replaced by an object that can't do more.
   - It also closes reopening the BO through fdescfs.
2. **No suballocation for anything exportable.** Every exportable allocation
   is its own BO, page-rounded, with the tail zeroed. It is never a shared
   slab, and never a BO that holds executor data.
3. **Executor-trusted data is never exportable.** That covers IBs, the
   descriptor, slab and push rings, shader code, query memory and scratch.
   - It is a type-level rule: an export flag is set at allocation and can't be
     added later.
   - The executor's slabs and rings are allocated without it, so no path can
     export them.
4. **The audit** (§5) lists every CPU-side read of client memory. Each read is
   copied once, and only the copy is validated and used.
5. **After a crash or reset,** a mapping keeps its pages through the pager
   reference.
   - The pages stay charged to the allocating account, which must outlive
     the executor and the jail.
   - They are freed at the last unmap, after the GL2 flush that precedes
     reuse of freed pages.
6. **Coherence** as in §4, with `FEAT_CACHE_ISOLATED` required. Without it,
   no direct mapping is offered.
7. **The shared surface** uses the timeline syncobj, which frescod only
   queries, never waits on. Syncobjs are capped per window.

## 3. Design

### 3.1 Kernel (rdna2, same ABI as RDNA4)

- `BO_CREATE` gains `ATRIUM_GPU_BO_EXPORTABLE`. It is fixed at creation.
  - Only an exportable BO can be exported or mapped by another process.
  - Exportable BOs are system pages (every rdna2 BO; GTT on RDNA4). They are
    zeroed whole at allocation, so the page-rounded tail is zero too.
- `BO_EXPORT_MAP` on an exportable `bo_fd` gives a **map fd**: a new file type
  whose only operations are `fo_mmap` (`MAP_SHARED`, `PROT_READ|PROT_WRITE`
  at most, never `PROT_EXEC`) and `fo_stat`. ioctl, read, write and kqueue
  are refused.
- `BO_EXPORT_SHARE` on an exportable `bo_fd` gives a **share fd**, ported from
  RDNA4. Its only operations are `BO_IMPORT_SHARE` on another `device_fd`,
  `fo_mmap` with `PROT_READ`, and `fo_stat`.
- An imported BO is read-only in the importer's VM. `VM_BIND` refuses a
  writable binding and clears the PTE's writeable bit. A GPU write by the
  importer faults in the importer's VMID and is charged to it.
- Lifetime and accounting:
  - The BO is charged to the account that created it. It is freed only when
    its last `bo_fd`, map fd, share fd, import and mapping are gone and no
    submitted work can reach it (the existing deferred free).
  - Then comes the GL2 flush on the KIQ before the pages are reused.
  - In the minted profile that account is the app's jail (`FEAT_ACCOUNT_PER_JAIL`),
    so a mapping an app keeps after its executor exits spends its own quota.
- The number of map and share fds per BO is bounded (one each per export
  call, and the object quota counts them).

#### 3.1.1 As built on rdna2 (branch `rdna2-bo-export`, for review)

- ABI: `ATRIUM_GPU_BO_EXPORTABLE` is `0x8`; `BO_EXPORT_MAP` is `_IOWR('A', 96)`
  with `struct atrium_gpu_bo_export_map {struct_size, flags, out_map_fd, _pad}`.
  'A',78 stays reserved for `BO_IMPORT_MEMORY` (gpu_abi_v2.h). Export and
  map are ioctls on the `bo_fd`; `BO_IMPORT_SHARE` is on the device fd.
- `fe/vm.rs`: `Backing.exportable` is set at `BO_ALLOC`. `ShareFile` (installed
  `FREAD`, mmap clamped to read) and `MapFile` (`FREAD|FWRITE`, read and write)
  each hold an `Arc<Backing>` and one object charge on the BO's account.
  Their file ops are the kpi defaults (ioctl, read, write refused; stat
  allowed) plus `fo_mmap`.
- An import is a `BoFile` with `readonly`, installed `FREAD`, charged one
  object on the importer; the pages stay on the allocator's account. It
  refuses a writable bind (`EACCES`, not narrowed), `BO_WRITE` (`EACCES`), a
  writable mmap and every export (`EPERM`). `BO_QUERY` reports
  `BOQ_IMPORTED`.
- Every CPU mapping (of a `bo_fd`, share fd or map fd) has its own pager
  object whose handle holds one `Arc<Backing>`, dropped by the pager's
  destructor at the last unmap (`rdna2_rs_keep_drop`). The pages and their
  charge last until then, and the GL2 flush runs at that last drop. Before
  this a mapping held only the C page refcount, so a closed fd gave the
  charge back while its mapping still lived.
- RDNA4's import (`rs/bo.rs`) is writable unless sealed; this design and the
  rdna2 port make it read-only. RDNA4 keeps its behaviour until it is ported.
- Kernel check: `atrium-gpu-amd/tests/si_export.c` (§6), run on the guest.

### 3.2 Executor and ICD (use 1)

- A new wire op, `AllocateMemory`, for host-visible memory types where the
  BO is system pages and `FEAT_CACHE_ISOLATED` is reported.
  - The executor creates one exportable BO for the allocation, never from a
    slab.
  - The reply carries one map fd by `SCM_RIGHTS` (`atrium-fdpass`), at most
    one per allocation.
- `BindBufferMemory` / `BindImageMemory` (linear images) to such memory make
  the resource a view at an offset in that BO, not a resource of its own.
  - This also gives Vulkan's aliasing between resources bound to one
    allocation, which the executor doesn't have today.
- In the ICD:
  - `vkMapMemory` returns the mmap of the map fd, made on first map and kept
    until `vkFreeMemory`, which munmaps and closes it;
  - `pull_mapped_ranges` and the upload push skip these allocations;
  - the memory types stay `HOST_COHERENT | HOST_CACHED`, so flush and
    invalidate are no-ops.
- A switch, `ATRIUM_VK_DIRECT_MAP=0`, keeps the socket path for comparison.
  Device-local VRAM on RDNA4 keeps the socket path in any case.

- Exportable memory holds only buffers and linear images without metadata.
  Binding a tiled, DCC, HTILE or MSAA image into it is refused.
  `BindImageMemory` checks this, and the image create path never adds
  metadata to an image bound there. A tiled image's swizzle, or HTILE and DCC
  state, the executor must trust, is never in memory the app can write.

#### 3.2.1 As built, step 1 (main): the memory object

- With `ATRIUM_VK_DIRECT_MAP=1` in the executor's environment (off by
  default), `OP_GPU_MEMORY_CREATE` of `MemoryUsage::Staging` memory (the
  host-visible type) gives the region one exportable BO of its own
  (`memory_region_created`): never a slab tier, so no query pool, ring or
  descriptor ever shares a page with it.
- The BO is a shared backing that the region holds one reference on. Every
  buffer bound to the region aliases it at its offset (`BufferBacking::Shared`)
  and adds one; `memory_region_destroyed` and each buffer's destroy drop one,
  and the BO goes with the last.
- These buffers start GPU-touched, so they never get a shadow, and
  `CopyBuffer`'s and the fast AS build's shadow reads skip them.
- No exportable BO without `FEAT_CACHE_ISOLATED`, and none when the module
  refuses the flag: the memory then works as before, and the executor says so
  once on stderr.
- Images never share a region with buffers (the session refuses it), so the
  region's BO holds buffers only.

#### 3.2.2 As built, step 2 (branch `rdna2-direct-map`, for review): the map fd

- `OP_GPU_MEMORY_MAP_FD` (0x0102) asks for a region's map fd. The session
  answers `Result<MemoryMapFdResponse, String>`, an `Ok` carrying exactly one
  fd (`send_message_with_fds`), and refuses:
  - memory not in the session;
  - a second request for one region (one fd per region per session);
  - memory that holds an image;
  - a backend with no BO of its own for the region (`Ok(None)` from
    `memory_region_map_fd`), or a map smaller than the memory.
- Once the fd is out, an image create on that memory is refused, so the
  client's mapping always shows the buffers' own bytes.
- The client (`GpuClient::memory_map_fd`) drops fds that came with earlier
  messages, takes exactly one with an `Ok` for the region it asked about, and
  otherwise reports "no direct mapping".
- The ICD, with `ATRIUM_VK_DIRECT_MAP=1` too, asks on the first
  `vkMapMemory` of a host-visible allocation (mapping state `Fresh` only: an
  allocation already on the copy path stays there), mmaps the fd read and
  write, and returns pointers into it from then on. Unmap only changes state;
  free munmaps. The push on unmap and submit, the pull on map and invalidate,
  and the seed of a late-bound buffer all skip such memory. Any refusal or
  failure leaves the copy path, logged once per process.
- `HOST_COHERENT` stays: `si_map_speed` found both directions clean with no
  flush (run 2026-12-26 04:29Z).
- A jailed process gets no environment, so its bundle switches the direct
  map on by holding the file `direct-map` at its root (beside `bin/`): the
  app's bundle for the driver, `org.atrium.aqueduct.gpu-direct` for the
  executor. Both must; either alone keeps the copy path.
  `ATRIUM_VK_DIRECT_MAP=0` turns it off even where the file is. The ludus
  gate puts the file in both with `LUDUS_GATE_DIRECT_MAP=1`
  (`LUDUS_DIRECT_MAP=1` from `cloud-vm.sh test ludus-igpu`). The
  `gpu-client` system call class allows `BO_EXPORT_MAP` (0xc0104160), an
  ioctl on the client's own buffer that hands a map fd of that buffer and
  nothing else.
- A map fd keeps no pages of its own, so passing one elsewhere pins nothing
  past its owner (rdna2 module c14c7738):
  - it reaches the pages through the BO fd's lease, which that fd empties when
    it closes; a map fd mmapped after that gets `ENXIO`;
  - only a process in the jail the BO is accounted to may mmap it (`EPERM`
    elsewhere; a jail-less mint's map fd maps only outside every jail);
  - a mapping keeps the pages and their charge until munmap, and dies with
    its process, which dies before its jail.
  - a BO fd maps only in the jail of the process that made it (`EPERM`
    elsewhere), so a passed BO fd can't bring the pinning back either;
  - no lock is held in the VM code or while the last reference to the pages
    goes (that may wait on a GL2 flush).
  `tests/si_export.c` checks the three refusals (the BO fd one from a child in a jail of its own). The app's root is its bundle under
  a writable overlay, so an app can plant `direct-map` for itself; the
  executor's one-shot jail has a fresh tmpfs upper that only the executor
  writes, so its switch is its bundle's.
- Both sides say once on stderr when the direct path is taken (the ICD:
  "direct map on"; the executor: "a map fd went to a client"), and once when
  they fall back, so a run with the switch on can prove it did not test the
  copy path.
- One map attempt at a time in a process: two threads racing to map one
  memory end with one mapping and one map fd, and the loser is refused
  (`tests/direct_map.rs`, which fails 7 runs in 10 without the lock).
- **Gaps.**
  - Mapping memory and then binding an image to it is refused
    (`VK_ERROR_OUT_OF_DEVICE_MEMORY`, logged by name), though Vulkan allows
    linear images in host-visible memory. Binding first and mapping after
    falls back to the copy path cleanly.
  - A BVH whose storage is in directly mapped memory can be changed by the app
    after it is built. That is no worse than what buffer device address already
    allows inside the client's own VM. The refit copies the BVH once and parses
    the copy with every offset and range checked against the header's size,
    and the header's size against the copy (`atrium-rdna4-rt`
    `validate_header_for_refit`, `walk_and_refit_boxes`).

### 3.3 Shared surface (use 2)

- The app's surface image is an exportable BO, and the surface message carries
  its share fd.
- The metadata travels beside it:
  - format, extent, swizzle mode, pitch and layers;
  - no DCC and no HTILE on a shared image.
- frescod validates the metadata against the share's size before it builds a
  descriptor, refusing rather than clamping. Then it imports read-only.
- Completion uses the timeline syncobj of §2.3. frescod queries it at
  composite time, never waits, and shows the previous frame if the new one is
  not signalled. Syncobjs are capped per window.
- The app writing during a composite can only tear its own surface.

## 4. Coherence on gfx1036

- CPU side: write-back (the pager uses the pages' own memory attribute).
- GPU side: the PTE is `SYSTEM | SNOOPED`, MTYPE NC.
- Host writes reach the GPU: the CPU caches are snooped, and the kernel puts
  an `ACQUIRE_MEM` before every client IB.
- GPU writes reach the host: GL2 is written back at each fence (the NC cache
  upkeep).
- So `HOST_COHERENT` is honest only with that upkeep, which is why
  `FEAT_CACHE_ISOLATED` is required.

## 5. Audit: CPU reads of client memory in the executor

Scope: `aqueduct-gpu-host/src/tier3_rdna4/direct.rs` and `direct_wave_a.rs`
(both chips), main at 9c7db2802.

- **What changes.** Today, client memory changes only through the executor's
  own writes (`write_buffer_range`) and through GPU work. With a direct
  mapping, the app's CPU can change it at any moment, including during an
  executor read.
- **What doesn't.** For data the GPU reads, this adds nothing: a client shader
  could already write the same memory. The new risks are only:
  - (a) an executor CPU read that is checked and then read again;
  - (b) an executor cache of client memory that the app's writes now bypass.

| # | Where (direct.rs unless noted) | What the CPU reads | Read pattern | Under direct mapping |
|---|---|---|---|---|
| 1 | `read_buffer_range` (2956) and `read_va_range` (2776) | any client buffer range | copies into a fresh `Vec` (memcpy from the mapping, or `bo.read`) | Safe: one copy. All callers below use only the copy. |
| 2 | `CopyBufToImg` CPU path (9569) | source texels | one copy per slice, then written to the image | Safe: data only. |
| 3 | `read_target_subresource_rect` (3293), used by the CPU copy, resolve and blit paths (9715, 9851, 9976, 10012, 10032, 10168) and the CPU blit in `direct_wave_a.rs` | image texels | one copy per rect | Safe: data only. Linear images in exportable memory reach it. Tiled ones are device-private. |
| 4 | `TraceRaysIndirect` (10893) and `TraceRaysIndirect2` (10924) | 12 or 104 bytes of indirect arguments | one copy, then `decode_trace_rays_indirect*` validates the copy | Safe. |
| 5 | Ray tracing: raygen record (10960) and SBT regions (`append_region`, 11155) | `raygen_idx` from the raygen record's first 4 bytes; the miss, hit and callable regions are packed for the GPU | each read once. `raygen_idx` selects the variant compiled by `compile_variant_with_local_size` and is client-controlled already. | Safe, if `compile_variant_with_local_size` bounds `raygen_idx` (check in step 3). |
| 6 | AS builds (10567, 10627, 10671) | geometry, index and instance data through `read_va_range` | one copy each, validated by the CPU builder (`security_regression_as_build_validates_max_vertex_mode_kind_index_type_and_sparse`) | Safe, as long as the builder reads only the copy. |
| 7 | AS refit, copy and compaction (10616, 10749, 10793) | a previous BVH, length from executor state (`last_size_bytes`) | one copy, header parsed from the copy (`retarget_bvh_header_va`) | Safe: one copy, length not client-controlled. |
| 8 | Buffer shadows (`BufferShadow`, `update_buffer_shadow_range` 2374, `try_read_shadow_copy_source` 2419, used by `CopyBuffer` 9341 and the fast AS build) | none: the executor keeps its own copy of what it last wrote through `write_buffer_range` | a cache, cleared on GPU work (`mark_gpu_shader_ran`), fills and copies | **Stale under direct mapping:** app CPU writes bypass it, so a copy or AS build could use old bytes. Exportable allocations must never get a shadow, so `update_buffer_shadow_range` refuses them. |
| 9 | Query pools (13232) | query BOs the executor owns | one copy | Never exportable: executor-trusted (decision 3). `CopyQueryPoolResults` writes into client memory and reads none of it back. |
| 10 | Indirect draws and dispatches, index buffers | none on the CPU: the range checks (8112, 8371, 8488) compare wire offsets with buffer sizes, and the GPU reads the arguments and indices | — | No change: the GPU already reads memory a client shader could write. |
| 11 | `buffer_read_bytes` (12124) | client buffer, for the ICD's socket pull | one copy, sent as is | Not used for exportable memory. |
| 13 | `tier3_rdna4/device.rs`, the native F6 path: `retained::decode`, then `d.read` of the 96-byte header into the executor's shm, then `Frame::records` (`retained.rs` 82) | the retained scene header (size, triangles, samples, bounces) | the CPU reads it once: `words(header)` copies it into `fields`, and only `fields` is validated and used. **But the three reviewed kernels read the same header again from the buffer on the GPU**, and `records` assumes it "remains valid through the fence". | **Never exportable.** A buffer bound to this backend (`Access::Retained`) is refused export, and an exportable buffer is refused as a retained window. If this path ever needs export, the validated counts must go to the kernels as user data, not be read again from client memory. |
| 12 | Tile scratch (4572), staging and exec slabs, rings | executor BOs | — | Never exportable (decisions 2 and 3). |

Findings to fix as part of step 3 of §7, before any direct mapping is offered:

- **Row 5:** confirm `compile_variant_with_local_size` refuses a `raygen_idx` past the pipeline's groups.
- **Row 8:** no shadow for exportable memory.
- **Row 13:** export never covers the native F6 retained backend.
- **Row 8, today:** on main every GPU writer of a buffer drops its shadow
  before the shadow could be read. Shaders drop every shadow and mark every
  buffer GPU-touched (`mark_gpu_shader_ran`, called from every draw, dispatch
  and trace-rays op), and a GPU-touched buffer never gets a shadow again.
  `CopyBuffer`, `FillBuffer`, `UpdateBuffer`, `CopyQueryPoolResults` and an AS
  build drop the destination's. The CPU writers (`write_buffer_range`, also
  under `CopyImgToBuf`, `CopyAccelerationStructure` and its `ToMemory` form)
  update it. So the shadow can't be stale on main. Its readers are
  `CopyBuffer`'s source (data only) and `read_buffer_range`, which serves
  every CPU read in rows 1 to 7, including trace-rays indirect arguments and
  AS build inputs, which are decisions. Under direct mapping that is why
  exportable memory gets no shadow at all.
- **Row 12 and decision 2:** the executor's slab tiers must not hold
  exportable allocations. This needs the executor-side memory object of §3.2,
  because today every client buffer is placed in a slab tier by its own size.
  Exportable memory bypasses every slab tier, small and large, VRAM and
  staging: query pools are carved out of the same staging slab
  (`should_use_query_pool_staging_slab`), so a client mapping of a slab page
  could change query results the executor reports.
- **Copy once, never a reference (reviewer, 2026-12-25).** No `&[u8]` may
  point into memory a client can write: in Rust that is undefined behaviour
  when the bytes change under it. Reads out of a mapping go through
  `MappedBo::copy_out` (`ptr::copy_nonoverlapping` into a private buffer),
  never `as_slice()`; `read_buffer_range` and `try_read_shadow_copy_source`
  use it on main. Every check and use is on the copy.
- **No raw descriptors in client memory.** `VK_EXT_descriptor_buffer`, and
  anything else that puts hardware descriptors in memory the app writes, is
  not exposed: the executor would have to trust bytes it cannot keep still.
- **Coherence decides the memory type.** `HOST_COHERENT` is reported only
  when `tests/si_map_speed.c` comes back clean in both directions with no
  flush or invalidate of the client's own. Otherwise the memory is offered
  non-coherent, and `vkFlushMappedMemoryRanges` and
  `vkInvalidateMappedMemoryRanges` do real cache maintenance.

## 6. Checks

- **Kernel** (`tests/`):
  - a read-only import faults on a GPU write, in the importer's VMID;
  - a share fd refuses `PROT_WRITE` and every ioctl;
  - a map fd refuses every ioctl and `PROT_EXEC`;
  - a non-exportable BO refuses both exports;
  - a mapping outlives the executor's close and the BO's last fd, and is
    freed at unmap with the GL2 flush;
  - quota stays on the allocating account.
- **ICD example:** a host write, then a dispatch that reads and writes, then a
  host read, with no flush or invalidate.
  - The negative control switches off the per-IB `ACQUIRE_MEM` with the
    inject knob, and the example must fail it.
- **Ludus at 1080p:** the socket path against the direct mapping, alternating,
  3 runs each, with medians and spreads.

## 7. Order

Each step goes to review first.

1. This audit (done, §5).
2. The rdna2 port of share/import, the exportable flag and the map fd, with
   the kernel tests.
3. In the executor:
   - the memory object and `AllocateMemory`;
   - the row 5 and row 8 fixes;
   - the owner mapping behind `ATRIUM_VK_DIRECT_MAP`, then the measurement.
4. The frescod import for the shared surface.
