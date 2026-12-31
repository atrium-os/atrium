# atrium-gpu-amd-rdna2: the Ryzen 7000/9000 iGPU (gfx1036)

Status: plan, 2026-12-20. Owner: GPU thread on girivs-ubuntu.

The second generation module that
[atrium-gpu-amd-design.md §2](atrium-gpu-amd-design.md) anticipates. It drives
the RDNA2 integrated GPU of AM5 Ryzen parts ("Raphael"/"Granite Ridge",
PCI `1002:13c0`). It is a separate kmod, `atrium-gpu-amd-rdna2.ko`, with its own
`rdna2_*` family tier; it shares no control flow with the RDNA4 module
(design §3.3, §5.4).

## 1. The device

Measured on girivs-ubuntu (Ryzen 9 9900X, Ubuntu `7.3.0-15-generic` amdgpu
log, 2026-12-20):

| IP block | Version | Notes |
|---|---|---|
| GC | 10.3.6 (gfx1036) | 1 WGP / 2 CUs, wave32+wave64. **No MES**: queues are MEC HQDs programmed by the kernel (via KIQ). |
| GMC / MMHUB | v10 | GPUVM like gfx10 dGPUs; VRAM is a 2 GiB carve-out of system RAM (`0xF400000000`). |
| IH | 5.0 (navi10_ih) | |
| PSP | 13.0.5 | APU PSP: the platform PSP already runs SOS; the driver loads TA and IP microcode through the ring. Firmware `psp_13_0_5_{toc,ta}.bin`. |
| SMU | 13.0.5 | APU SMU message set (differs from the dGPU SMU 14 in the RDNA4 module). |
| SDMA | 5.2.6 | |
| DCN | 3.1.5 | DMCUB firmware `dcn_3_1_5_dmcub.bin`. |
| VCN / JPEG | 3.1.2 / 3.0 | Out of scope for now. |

PCI: `0000:7c:00.0` behind internal bridge `00:08.1`, alone in IOMMU group 32.
The HDMI audio function `7c:00.1` is in its own group and stays with the host.
The VBIOS is not in a ROM BAR: it comes from the ACPI `VFCT` table.

## 2. Development loop

The R9700 stays the host's display GPU. The iGPU is bound to `vfio-pci` at
boot (`vfio-pci.ids=1002:13c0`, `softdep amdgpu pre: vfio-pci`) so the host
never initialises it and host apps never hold it open. Each run passes it to
a disposable Vaahana amd64 guest (`scripts/r9700/vfio-run.sh` with
`GPU_BDF=0000:7c:00.0`), as in
[r9700-bare-metal.md §4.8](r9700-bare-metal.md#48-native-gpu-development-in-a-vaahana-guest-on-hostkey).
A wedged iGPU costs a host reboot at worst, never the host display.

gpusim models RDNA4 only, so this module is hardware-first. Every stage
lands with a guest log under `docs/igpu-runs/`.

Repeatability between guest runs needs a reset the driver owns: APUs have no
FLR and no BACO, so stage 2 brings up the SMU **mode-2 reset** early.

## 3. Stages

| Stage | What | Done when |
|---|---|---|
| 0 | **Identify.** Guest sees `1002:13c0`; read IP discovery table (GC/PSP/SMU/DCN versions) from the top of VRAM; VBIOS from `VFCT` passed to the guest (file or ACPI table). | Versions printed match §1; register BAR reads sane. |
| 1 | **PSP.** Detect running SOS, create the KM ring, TMR, load TA + GC/SDMA/RLC/MEC microcode via `LOAD_IP_FW`. | All firmware ACKed, RLC autoload complete. |
| 2 | **SMU + reset.** SMU 13.0.5 mailbox, version handshake, power up GFX, mode-2 reset. | Two guest runs back to back without a host reboot. |
| 3 | **GMC + IH.** GPUVM page tables (gfx10 PTE format), VMID 0 + per-process VMIDs, IH ring, fault interrupts. | A deliberate fault is reported with the right VA and VMID. |
| 4 | **MEC compute.** KIQ, HQD/MQD for gfx10.3, RELEASE_MEM fences, first dispatch of a hand-assembled gfx1036 shader. | WRITE_DATA + dispatch result match, interrupt-driven fence. |
| 5 | **Driver ABI.** The existing client ABI (`atrium_gpu_amd_abi.h`) over the new module: BOs, VMs, queue fds; `si-client-test` compute cases. | Same client tests as RDNA4 stage 5 pass. |
| 6 | **Compiler target.** gfx1036 in the GIR backend (encodings and waitcnt rules of gfx10.3); frescod compute path on the iGPU. | frescod's eight scenes match the compute reference. |
| 7 | **SDMA.** Copy/fill engine for uploads. | Copies verified, fenced. |
| 8 | **Display (DCN 3.1.5).** DMCUB, one pipe, linear scanout of a BO on the motherboard output. | A known pattern on a monitor plugged into the iGPU. |

Graphics and Vulkan were planned for after stage 8; Ludus moved them ahead
of it (Shankar, 2026-12-24): see "Stage 9 plan: 3D graphics for Ludus" in §5.

## 4. Open questions

- Whether the guest's view of the platform PSP needs anything from the host
  beyond the passed-through function (APU PSP is shared with the CPU).
- Which parts of the RDNA4 module's BO/VM layer are generation-neutral enough
  to share as leaf code under design §3.3's rule. For now the RDNA2 front-end
  (`rdna2/fe/`) copies the syncobj and the submit checks (stage 5c); a
  shared crate would mean refactoring RDNA4 while it cannot be tested on
  silicon (the R9700 drives the host's display). Decided (2026-12-20): the
  shared crate is the long-term form. Once RDNA4 runs on silicon again,
  the syncobj, BO/VM fd objects and submit checks move into one crate both
  modules use, and si_client_test on both checks the move.


## 5. As built

### Stage 0 on girivs-ubuntu, 2026-12-20

The iGPU is bound to `vfio-pci` at boot (`vfio-pci.ids=1002:13c0`, vfio
modules in the initramfs, `softdep amdgpu pre: vfio-pci`). The user owns
`/dev/vfio/32` through a udev rule and has an unlimited memlock limit, so
Vaahana runs unprivileged; no sudo per run.

A stock FreeBSD 16.0-CURRENT amd64 guest (snapshot 20261214) under
`vaahana x86-sys --accel kvm --vfio 0000:7c:00.0` saw the function as
`vgapci0@pci0:0:5:0`, `1002:13c0` rev `c2`, subsystem `1462:7e86`. BAR0
(VRAM aperture) is 256 MiB in the guest against 2 GiB on the host (no
resizable BAR through Vaahana), BAR2 doorbells 2 MiB, BAR5 registers
512 KiB. `atrium-gpu-probe pci 0:0:5:0 --vram-top` read
`RCC_CONFIG_MEMSIZE` = 2048 MiB and the IP discovery table (v1.1, ip table
v4, one die). Every version matched §1: GC 10.3.6, PSP/SMU 13.0.5,
SDMA0 5.2.6, DCN 3.1.5, IH (OSSSYS) 5.2.1, MMHUB/ATHUB 2.4.1, HDP 5.2.0,
NBIF 7.3.0, VCN 3.1.2, SMUIO 13.0.10, UMC 9.5.0 ×2, DF 4.0.1.
Logs: [docs/igpu-runs/igpu-20261220T180318Z](../igpu-runs/igpu-20261220T180318Z/).

Read-only status: the platform PSP's SOS is alive before any driver
(`C2PMSG_81` = `0x002ce330`, ring mailbox `C2PMSG_64` = `0x80000000`,
bootloader mailbox `0xffffffff`). The probe's SMU and GC register maps are
RDNA4's, so its MP1 mailbox offsets fall outside BAR5 and GC/MMHUB 10.x are
not read: the APU SMU mailbox (13.0.5) and the gfx10 register maps are
stage 1–2 work.

Firmware headers, parsed on the host by the kmod's own `fw.rs`:
`gc_10_3_6_{me,pfp,mec}`, `sdma_5_2_6` and `psp_13_0_5_toc` use v1.0
headers that the RDNA4 parsers refuse; `gc_10_3_6_rlc` is v2.2;
`psp_13_0_5_ta` is v2.0 with three binaries and no SOS image. Stage 1
starts with v1.0 header support.

### Stage 1, first steps (2026-12-20)

`rs/fw.rs` reads the v1.0 containers: `GfxV1Fw` (CE/PFP/ME/MEC/MEC2,
`gfx_firmware_header_v1_0`, jump table checked to lie inside the array;
`ucode_without_jt` only when the table ends it), `SdmaV1Fw`
(`sdma_firmware_header_v1_0`) and `PspTocV1`. Each is its own type, so
the RDNA4 callers still refuse v1 files (host tests assert both ways). Every
`gc_10_3_6`, `sdma_5_2_6` and `psp_13_0_5` file parses; all jump tables
end their arrays (MEC: `@0x415b0+0x380`).

The APU's SMU mailbox is outside BAR5. SMU 13.0.5 uses `C2PMSG_2` (message),
`C2PMSG_34` (argument) and `C2PMSG_33` (response) at MP1 segment 0 plus
`0xeae142`.. dwords, about 59 MiB in. The driver reaches it through
NBIO 7.2's `PCIE_INDEX2`/`PCIE_DATA2` pair (BAR5 `0x38`/`0x3c` with
NBIF base 0), which the RDNA4 module never needed: an indirect register
path is a stage 2 prerequisite. The probe checks the pair against a
directly readable register (`RCC_CONFIG_MEMSIZE`, `0x800` both ways)
before trusting it.

Pre-driver state read in the guest ([log](../igpu-runs/igpu-20261220T180941Z/status.txt)):
SMU response register `1` (idle, last message OK), PSP SOS alive.
MMHUB 2.4.1 places the carve-out at `FB_LOCATION` `0xf400`..`0xf47f`
(MC `0xF4_0000_0000`..`0xF4_7FFF_FFFF`, the range Linux reports), system
aperture `0x3d0000`..`0x3d1fff`. GC 10.3.6 is powered
(`GB_ADDR_CONFIG` `0x42`) with the ME and MEC halted
(`CP_ME_CNTL` `0x15000000`, `CP_MEC_CNTL` `0x50000000`) and the RLC
stopped (`RLC_CNTL` 0): nothing ran microcode since power-on, which is the
state the driver starts from on every boot.

### The module skeleton (2026-12-20)

`atrium-gpu-amd/rdna2/` builds `atrium_gpu_amd_rdna2.ko`
(`scripts/gpu-kmod-rust.sh build` now builds it beside the RDNA4 modules
and gates on its C and Rust symbols). It is its own PCI driver with its own
softc. It shares only the leaf parsers in `rs/` (discovery, ipinfo) through
its own crate root `rdna2_rs.rs`, which exports
`atrium_rdna2_discovery_parse` so it never collides with the base module's
symbol.

Choosing the driver: probe maps BAR5, reads the discovery table through the
MM_INDEX window and claims the function only for GC 10.3, at
`BUS_PROBE_SPECIFIC`. That outbids the RDNA4 base module's
`BUS_PROBE_DEFAULT` on the iGPU and leaves every other part to it, with no
change to the RDNA4 code. Attach rereads the table into the softc,
self-checks NBIO's indirect pair (`ind_mtx` serialises it), reports the
pre-driver PSP/SMU/MMHUB/GC state and starts nothing.

On the iGPU, in a guest running the box-built `ATRIUM-NODEBUG` kernel
(`atrium-os-n292420-17070648113a`): `kldload`, then
`devctl set driver -f vgapci0 atrium_gpu_amd_rdna2`, attached as
`<Atrium AMD RDNA2 GPU (gfx1036)>` with the same versions and register
values as the probe. Handing it back to `vgapci` and `kldunload` both
succeeded. Log: [kmod-attach.txt](../igpu-runs/igpu-20261220T181316Z/kmod-attach.txt).

Next: the PSP ring on the platform PSP (KM ring create through
`C2PMSG_64`, TMR in the carve-out), then `LOAD_IP_FW` for the TOC, TA and
the CP/SDMA/RLC images `fw.rs` now parses.

### The PSP answers (2026-12-20)

`rdna2/rdna2_psp.c`, behind `kenv hw.atrium_rdna2.psp=1`: map BAR0, take
the carve-out's MC base from MMHUB 2.4 `FB_LOCATION_BASE` (`0xf400` →
MC `0xF4_0000_0000`), destroy any stale ring, create a 4 KiB KM ring at
carve-out +65 MiB through `C2PMSG_69/70/71/64`, and submit `LOAD_TOC`
with the image from `psp_13_0_5_toc.bin` (`PspTocV1`, 1536 bytes). CPU
writes reach the PSP after an HDP flush through NBIF 7.3 segment 2
(`BIF_BX_PF0_HDP_MEM_COHERENCY_FLUSH_CNTL`). Detach destroys the ring.

On the iGPU: ring created (`C2PMSG_64` `0x80020000`), `LOAD_TOC` status 0,
fence returned, **TMR size `0xa00000` (10 MiB)**, the same size Linux
reserves for this part ("reserve 0xa00000 ... for PSP TMR"). Attach,
detach, attach, detach in one guest gave the same result both times, so the
PSP takes a fresh ring after ours is destroyed.
Log: [psp-toc.txt](../igpu-runs/igpu-20261220T181715Z/psp-toc.txt).

### Microcode loaded, RLC running (2026-12-20)

`hw.atrium_rdna2.psp` is now a level: 1 ring + `LOAD_TOC`, 2 adds
`SETUP_TMR`, 3 adds every GFX/SDMA image through `LOAD_IP_FW`, 4 adds
`AUTOLOAD_RLC`. Detach sends `DESTROY_TMR`, then destroys the ring.

- **TMR**: 10 MiB at carve-out +128 MiB (MC `0xF4_0800_0000`), with the
  system PA beside it (`virt_phy_addr`), PA taken from MMHUB
  `FB_OFFSET` (carve-out at PA `0xFE000_0000`). Status 0, and
  `DESTROY_TMR` status 0; level 2 repeats cleanly in one guest.
- **Images**: `fw::gfx10_plan` (Rust, host-tested) turns each file named
  by IP version (`sdma_5_2_6`, `gc_10_3_6_{ce,pfp,me,mec,mec2,rlc}`)
  into `(psp_gfx_fw_type, region)` in amdgpu's order: SDMA0, CE, PFP, ME,
  MEC (jump table cut off, as with autoload), MEC2, then from the RLC file
  SRM_CNTL, GPM_MEM, SRM_MEM, IRAM, DRAM_BOOT and RLC_G last. All 12 got
  status 0.
- **Autoload**: `AUTOLOAD_RLC` status 0. Before: `RLC_CNTL` 0,
  `RLC_RLCS_BOOTLOAD_STATUS` 0. 100 ms after: `RLC_CNTL` 1, bootload
  status `0xc0000001` (bit 31, complete). `CP_ME_CNTL`/`CP_MEC_CNTL` stay
  halted: un-halting them is the driver's job (stage 3).
- **Repeat**: a second level-4 attach in the same guest loads all 12 images
  again, but `AUTOLOAD_RLC` answers `0xffff000d` with RLC already running;
  the failure path destroys TMR and ring cleanly. So a second bring-up
  needs a GFX reset (SMU mode-2) first.

Log: [psp-load-fw.txt](../igpu-runs/igpu-20261220T184015Z/psp-load-fw.txt).

### Mode-2 reset: bring-up repeats (2026-12-20)

`rdna2/rdna2_smu.c` speaks the SMU 13.0.5 mailbox through NBIO's indirect
pair (`C2PMSG_2` message, `_34` argument, `_33` response; wait for the last
answer, clear, argument, message, wait; each wait bounded at 3 s) and sends
`GfxDeviceDriverReset` (10) with `MODE2_RESET` (2). The reset runs on
detach after the TMR and ring are gone, whenever `LOAD_IP_FW` reached GFX,
and on attach at level ≥ 3 if `RLC_CNTL` is already set. It succeeds only
if `RLC_CNTL` reads 0 afterwards.

On the iGPU: the fresh guest found `RLC_CNTL` = 1 left over from the
previous guest (**VFIO's handover between guests does not reset GFX**), so
the attach-time reset fired (positive control: response 1, then
`RLC_CNTL` 0 and bootload status 0). Then three full level-4 cycles in one
guest: each loaded all 12 images, `AUTOLOAD_RLC` status 0, RLC running,
and the detach reset returned it to 0. The PSP takes a fresh ring and TMR
after each reset.
Log: [mode2-reset.txt](../igpu-runs/igpu-20261220T184616Z/mode2-reset.txt).

### Stage 3: GART, IH, and a fault reported with its VA and VMID (2026-12-20)

`kenv hw.atrium_rdna2.gmc=1` (after PSP level 4) runs `rdna2/rdna2_gmc.c`;
`gmc=2` adds the CP check in `rdna2/rdna2_cp.c`.

- **Hubs** (`gfxhub_v2_1.c`, `mmhub_v2_3.c`; MMHUB 2.4 takes the 2.3
  path as in amdgpu): one row per hub with its offsets, segment (GC 0,
  MMHUB 1) and strides (GC contexts 2 apart, engines 1/2; MMHUB contexts
  and engines interleaved, 8 apart). System aperture = the carve-out, AGP
  off, a 512 MiB GART at MC 0 with a depth-0 table at carve-out +80 MiB,
  addressed by PA (`FB_OFFSET`) as `gmc_v10_0_get_vm_pde` does. On the
  iGPU both hubs read back `CONTEXT0_CNTL` `0x7ffe01` and PT base
  `0xfe5000001`, and engine 17 acks the flush on both.
- **IH** (`navi10_ih.c`, `nbio_v7_2_ih_control`): ring 0 in system memory
  by bus address (MC_SPACE 1, snooped), 64 KiB, wptr writeback; bus
  mastering on while it is up. Entries are polled (`rdna2_ih_drain`); no
  interrupt handler yet.
- **The legacy gfx ring does not run**: programmed as
  `gfx_v10_0_cp_gfx_resume` does, the PFP firmware (PSP-loaded) idles at
  its loop and never takes a `CP_RB0_WPTR` write (reads back 0). amdgpu
  runs gfx on 10.3 through KIQ-mapped async rings anyway, so this module
  does not use CP_RB0. Until `GRBM_CNTL.READ_TIMEOUT` was set (as
  `gfx_v10_0_constants_init` does) the PFP also sat on a register read.
- **MEC compute queue** (`gfx_v10_0_kiq_setting`, `_compute_mqd_init`,
  `_kiq_init_register`, `_cp_compute_enable`): MEC1 pipe 3 queue 0 (first run on
  pipe 0, which is the KIQ's since, and the test left it hung), ring,
  EOP and MQD in GART pages, no doorbell, the MEC polling the write
  pointer from memory (`CP_PQ_WPTR_POLL_CNTL.EN`). Control run
  (`cp_fault=0`): three `WRITE_DATA` to a mapped GART page all land, rptr
  report matches, no fault, no IH entry. Fault run: the first write lands;
  the write to the unmapped GART address `0x1000_0040` makes GCVM record a
  **write fault, VMID 0, page `0x1000_0000`** (status `0x40b5c`, client 5),
  and IH ring 0 carries **client `0x1b` (UTCL2), VMID 0, page
  `0x1000_0000`**. With retry off the queue then drops what follows (amdgpu
  resets the queue at that point). Control and fault alternated twice in
  one guest, each followed by a mode-2 reset: all four passed.
  Log: [gmc-ih-fault.txt](../igpu-runs/igpu-20261220T190230Z/gmc-ih-fault.txt).

Stage 3's "done when" holds for VMID 0. Per-process VMIDs (contexts 1-15
with four-level tables) come with stage 5.

### Stage 4, first half: an interrupt-driven fence (2026-12-20)

`gmc=3` adds a fence to the control run. The iGPU has **MSI-X only** (4
vectors, table in BAR 5, no MSI capability). The module takes one vector
(MSI-X, else MSI, else it polls) and sets `IH_RB_CNTL.RPTR_REARM`. Its
handler drains IH ring 0 under `ih_mtx` and wakes the waiter. The fence
is `RELEASE_MEM`, written as `gfx_v10_0_ring_emit_fence` writes it
(`CACHE_FLUSH_AND_INV_TS_EVENT`, GCR GL2/GLM write-back, `DATA_SEL` 32-bit,
`INT_SEL` 2), with `CP_ME1_PIPE0_INT_CNTL.TIME_STAMP_INT_ENABLE` set while
the queue runs. On the iGPU, the fence value lands, and one IH entry
arrives: client `0x14` (GRBM_CP), source `0xb5` (CP_EOP), ring id 4 (ME 1,
pipe 0, queue 0). The MSI-X handler delivers it, and the waiter sleeps on
it rather than polling. Six runs in one guest alternated control and fault,
each followed by a mode-2 reset, and all six passed. In the fault runs the
UTCL2 entry is now taken by the handler.
Log: [fence-msi.txt](../igpu-runs/igpu-20261220T192552Z/fence-msi.txt).

### Stage 4: the first shader dispatch (2026-12-20)

`gmc=4` puts a dispatch ahead of the fence in the control run. The shader
is five instructions, hand-assembled for gfx1036 and checked with
`llvm-mc -mcpu=gfx1036` (`cs_store_ids` in `rdna2_cp.c`). Each thread
stores `0x600d0000 + id` at `out[id]`, with `out` passed in user SGPRs
`s[0:1]` and the thread id in `v0`. The ring sets the program address,
`PGM_RSRC1` (wave32 VGPR granule, `FLOAT_MODE 0xc0`, `MEM_ORDERED`),
`PGM_RSRC2` (two user SGPRs), `PGM_RSRC3`, `RESOURCE_LIMITS`,
`STATIC_THREAD_MGMT_SE0/1` (all CUs), `TMPRING_SIZE`, the start and group
size (64x1x1) and the user data, all by `SET_SH_REG`. Then
`DISPATCH_DIRECT` 1x1x1 runs with `COMPUTE_SHADER_EN`, `FORCE_START_AT_000`,
`ORDER_MODE` and `CS_W32_EN`. The `RELEASE_MEM` fence behind it waits for
the dispatch to finish and writes back GL2. On the iGPU all 64 threads
stored the right value (the CPU had filled `out` with `0xffffffff`), and
the fence arrived by MSI-X. Six runs in one guest alternated control and
fault, each followed by a mode-2 reset, and all six passed.
Log: [dispatch.txt](../igpu-runs/igpu-20261220T192552Z/dispatch.txt).

Stage 4's "done when" holds: WRITE_DATA and the dispatch result match, and
the fence is interrupt-driven. The queue is still set up by registers
rather than through KIQ `MAP_QUEUES`, and it is the only one. Several
queues, KIQ mapping, and per-process VMIDs come with stage 5, the client
ABI.

### Stage 5 plan

The RDNA4 module's client front-end (`rs/`, about 7,000 lines) is tied to
the RDNA4 backend: MES user queues, its doorbells, and about 150 glue
calls. This iGPU has no MES. Per design §3.3 and §5.4, the RDNA2 module
gets its own front-end on the same ABI header, so the same client tests
can run against it. Steps:

- **5a, address spaces** (done, below).
- **5b, queues** (done, below): one MEC HQD per client queue (the MEC1 pipes have 8
  queues each), and a per-queue reset for a queue whose wave faulted or
  hung, so a fault no longer needs the whole-GPU mode-2 reset.
- **5c, the client node** (done, below): `/dev/atrium-gpu*`, BOs in system memory,
  VM_CREATE/VM_BIND, QUEUE_CREATE/QUEUE_SUBMIT, and timeline syncobjs. The
  target is `si_client_test`'s compute cases (1-8).

### Stage 5a: per-process address spaces (2026-12-20)

`rdna2/rdna2_vm.c`. A VM is a VMID from 1 to 15 and a 48-bit VA space
with four table levels, as amdgpu lays it out with block size 9: PDB2
covers bits 47:39, PDB1 38:30, PDB0 29:21 and the PTB 20:12. The tables
are 4 KiB pages from a 32 MiB pool in the carve-out (+160 MiB), as amdgpu
keeps them in VRAM. A PDE is the table's physical address with VALID; a
leaf PTE maps a system page as valid, system, snooped and NC (UC until
2026-12-25: see "Pages are mapped NC"), plus the
R/W/X the caller asks for. The VMID's context on both hubs is set as in
`gfxhub_v2_1_setup_vmid_config`: depth 3, block size 0, retry off, every
`*_FAULT_ENABLE_DEFAULT` bit, and the fault interrupts. Its
`SH_MEM_CONFIG`/`SH_MEM_BASES` follow `gfx_v10_0_init_compute_vmid`. A
flush is HDP first, then engine 17 for that VMID on both hubs.

`gmc=5` checks it. Two VMs (VMID 1 and 2) each map an IB, a code page
and an out page at the **same** VAs (`0x400000`, `0x401000`,
`0x402000`). Each VM's shader has its own base (`0xa000_0000` or
`0xb000_0000`). The VMID-0 queue runs both IBs by `INDIRECT_BUFFER` with
the VM's VMID, as `gfx_v10_0_ring_emit_ib_compute` does, then the fence.
On the iGPU each VM's 64 threads stored their own base + id, so neither
VM reached the other's pages.

In the fault run VM B's shader stores to `0x70_0000_0000`, which its VM
does not map. VM A's work lands. GCVM records a write fault for VMID 2 at
that address, and IH carries it from UTCL2 with VMID 2 and that page. SQ
then raises source `0xef` twice for VMID 2: the wave stopped on the memory
violation. The dispatch never ends, so neither does the fence, and the
queue stays busy until the mode-2 reset at detach. A per-queue reset is
5b's job. VM A has a fence of its own before VM B's IB: the one behind the
fault never lands, so without it nothing writes GL2 back, and the CPU can
check VM A's stores (NC pages) while they are still in GL2. That is the
likely cause of the two failed checks out of five in
igpu-20261227T094046Z-deadrace, where VM A had no fence; with one it
passed 40 of 40 (igpu-20261227T105637Z-cpcheck). Every client IB has a write-back behind it. Six runs in one guest
alternated clean and fault runs, each
followed by a reset, and all six passed.
Log: [two-vms.txt](../igpu-runs/igpu-20261220T193857Z/two-vms.txt).

### Stage 5b: queues of their own, and a per-queue reset (2026-12-20)

`rdna2/rdna2_hq.c`, with GC offsets and PM4 encodings in the leaf header
`rdna2/rdna2_gc.h`. A queue is one HQD on MEC1, at any pipe and queue
except the KIQ's pipe 0 (below). It runs in VMID 0. Since 2026-12-31 it is set
up as amdgpu does it: `hq_mqd_init` fills its MQD (`gfx_v10_0_compute_mqd_init`)
and the KIQ maps it (`MAP_QUEUES`, after one `SET_RESOURCES` a KIQ) and unmaps it
when idle (`UNMAP_QUEUES`, preempt). A queue with work on it, the KIQ itself, and
every queue where there is no doorbell BAR still go by registers
(`gfx_v10_0_kiq_init_register`). A queue programmed by registers has an MQD the CP
knows nothing of, and RLC power gating then loses its first job: 14 of 14, against
0 of 14 with the KIQ mapping it (igpu-20261230T192947Z-next56, on
`rdna2-hang-trail`). Which part of the setup saves the job was not separated.

The KIQ (MEC1 pipe 0 queue 0) never comes back from unmapping a queue of its own
pipe, while the 12 on pipes 1 to 3 went (igpu-20261230T192301Z-next55). So
`rdna2_hq_slot_ok` keeps compute queues off pipe 0. amdgpu puts its KIQ on MEC2; ours
fetched nothing there, and why is not known. sysctls `hq_maps`, `hq_map_us`,
`hq_unmaps` and `hq_unmap_us` count them and give the slowest. Its
ring, EOP buffer, MQD and writeback page are system pages in a per-queue
GART window (`0x20_0000` + slot × 64 KiB). The MEC polled each queue's
64-bit write pointer from its writeback page; since 2026-12-21 a submit
rings the queue's doorbell instead (see "Doorbells" below). Client
work goes in as `INDIRECT_BUFFER`s under the client's VMID.
`rdna2_hq_submit` copies the packets and appends a `RELEASE_MEM` fence
(32-bit sequence, CP_EOP interrupt). The IH entry's ring id names the
queue: `(queue << 4) | (me << 2) | pipe`. `rdna2_hq_wait` sleeps on the
MSI-X.

A queue whose work faulted or hung is reset alone, as
`gfx_v10_0_kiq_reset_hw_queue`'s compute path does: RLC safe mode, the
queue selected, `CP_HQD_DEQUEUE_REQUEST` = 2 (reset waves) and
`SPI_COMPUTE_QUEUE_RESET`, a bounded wait for `HQD_ACTIVE` to drop, then
the HQD programmed again, empty. Its owed fences are retired as void;
the client front-end (5c) fails the work behind them.

`gmc=6` checks it after the level-5 control. Queue A (pipe 2, queue 0; pipe 0,
queue 1 in the run below)
runs VM A's clean IB while queue B (pipe 1, queue 0) runs VM B's IB that
stores to a hole. A's fence lands with 64 of 64 threads right. B's fence
does not land within 200 ms, and GCVM names VMID 2 at `0x70_0000_0000`.
B alone is reset, which took under a tick. Then B runs VM B's clean IB
and A runs again: both fences land, both VMs' 64 threads are right, and
nothing faults. There is no whole-GPU reset until detach. In one guest the
sequence ran 6, 6, 5-fault, 6, 4, 4-fault, and all six runs passed.
Log: [queues.txt](../igpu-runs/igpu-20261220T193857Z/queues.txt).

### Stage 5c: the client node (2026-12-20)

With `kenv hw.atrium_rdna2.client=1` (and `psp=4`, `gmc=1`) attach makes
`/dev/atrium-gpuN` (the first free N, root 0600) speaking the RDNA4
module's ABI, `atrium_gpu_amd_abi.h`, for what a kernel-mode compute
queue can serve. The front-end is Rust, `rdna2/fe/`, a copy rather than a
crate shared with RDNA4 (§4); `rdna2/rdna2_fe.c` is its C side.

- **VMs** (`fe/vm.rs`): a VM fd is a VMID with its tables (5a) and a
  GPU-VA arena over `[4 GiB, 68 GiB)`. **BOs** are system pages, one
  `contigmalloc` page each, up to 256 MiB (the backend's largest image: a 4096x4096 D32 shadow map is 64 MiB plus its 64 KiB alignment slack).
  `VM_BIND2` honours `READONLY` and `EXEC` (W^X: `EXEC` only with
  `READONLY`); a binding holds a reference on its VM. `BO_WRITE`/`BO_READ`
  copy page by page.
- **A client context ends at 68 GiB** on both hubs (the arena's end), so
  a client address can never be taken as an MC address: the carve-out, the
  GART table and the system aperture are out of every client engine's
  reach (run igpu-20261226T211029Z: six targets, each faulted and read 0).
- **The fault-default page.** The hubs send every client fault to one
  dummy page. At each handover between owners the driver counts its
  non-zero words (sysctl `dummy_dirty`, and a log line) and zeroes it.
  Measured on gfx1036 (next26), with each writer's mapped control landing:
  compute stores, SDMA fills and CP `WRITE_DATA` at unmapped addresses
  wrote it 0 times. Rating LOW for those writers; draws (CB/DB, case 8c)
  are the one writer left. `dummy_plant` (inject 0x80000 at attach only)
  writes a known word there, the check's positive control.
- **Freeing respects the GPU.** Unbinding (or the BO's last close) clears
  the PTEs and flushes the VMID. If the VM still has submissions not
  retired or failed, the pages go on the VM's deferred list, freed when it
  has none, or with the VM, which outlives every queue and binding.
- **Queues** (`fe/queue.rs`): `QUEUE_CREATE` on a VM fd takes a free MEC1
  slot (5b; slot k is pipe k mod 4, queue k / 4) and gives a queue fd.
  There are 12: gfx10.3's MEC1 has 4 pipes of 4 queues, and pipe 0 is the
  KIQ's (15 until 2026-12-31, when only slot 0 was; 5b). With `turns` on two are
  kept, so clients get 10. The driver took it for 8 a pipe until 2026-12-27, so a 16th queue
  failed and cost a GPU reset charged to no one; now it gets `EBUSY`. The
  number comes from a table by GC version (`rdna2_hq_queues`). At attach each
  slot must take a queue (`rdna2_hq_slots_check`), or the client node is not
  made (inject 0x8000000 fails the last one); root's sysctl
  `slot_check` reads 0 if all did, else the first slot that failed. Test: `si_leftover slots`.
  Selecting queue k + 4 reads queue k's registers, on all 15 slots (run
  igpu-20261227T164012Z-turns), so a queue number past the table's can reach a
  live queue. That fits the first failure seen, "pipe 0 queue 4 would not
  drain before programming" (igpu-20261225T080932Z): pipe 0 queue 0 is the
  KIQ's. It does not explain why pipe 3 queue 7 never read ACTIVE while pipe 3
  queue 3 was idle (igpu-20261227T154730Z).
  Compute family, priority 0, kernel mode only (`USER_MODE` is
  `EOPNOTSUPP`: no MES). `QUEUE_SUBMIT` runs one IB under the VM's VMID,
  then a fence, with up to 16 out-syncobj points; in-dependencies are
  waited for in the ioctl. Up to 32 submissions are pending per queue;
  each pending entry holds file references on its syncobjs.
- **Completion and loss**: the EOP interrupt, and a 100 ms tick that also
  drains IH, queue one task that retires landed fences in order and
  signals their syncobjs. The same pass loses a queue that has work when
  IH reports a UTCL2 fault for its VMID, or whose oldest work is older
  than 4 s: the queue is reset alone (5b), its work fails with `EIO`, and
  it refuses more. Closing a queue stops it; what landed is signalled, the
  rest is cancelled (`ECANCELED`). A stopped queue answers from what the stop
  recorded (`rdna2_hq_end`): its dead ranges and the last fence that landed
  before any wave kill. Killing waves can let the CP run on to the killed
  work's fence, which must not read as done; and with
  `gfx_share` (off by default) the last graphics client's stop frees the
  shared ring, so its fence can't be read after.
  A KASSERT holds that: a graphics queue notes the ring's generation when it
  joins (`gq_gen`, moved on when a ring is freed), and it is checked before
  any read through the ring.
- **Syncobjs** (`fe/syncobj.rs`): RDNA4's timeline syncobj (blocking wait
  and kqueue) without its MES spin and display watcher.
- `QUERY_CAPS` reports ABI 2.3, a system heap, one compute family, bind
  features read-only, exec and unbind, and `CAP_ISA` family
  `ATRIUM_GPU_ISA_AMD_RDNA2` (4, new in `gpu_abi_v2.h`), revision
  `0x1036`. The control node's calls answer `EPERM`, doorbells and BO
  mmap/share `EOPNOTSUPP`.
- Detach is refused while any VM, BO page set, queue or syncobj is open.

`si_client_test` reads `CAP_ISA` at start. On RDNA2 it uses a gfx1036
`write_42` (`tests/si_w42_gfx1036.h`, hand-assembled, checked with
`llvm-mc-19 -mcpu=gfx1036`: an `ACQUIRE_MEM` then stage 4's dispatch) and
runs tests 1-8; 9 onward need MES, VRAM or gfx12 shaders.

**A queue after a reset one never completed.** The first run passed 24 of
27: the fault and hang tests lost only their queue, but the new queue the
test then made in the same slot ran its work (64 of 64 right) and its
fence never landed. The HQD keeps its EOP read and write pointers across
a dequeue; after the reset an EOP event of the killed dispatch was still
counted, so the new queue's event waited behind it forever. Linux loads a
queue from a fresh MQD (zero pointers) and then sets
`CP_HQD_EOP_RPTR.INIT_FETCHER` before `HQD_ACTIVE`
(`kgd_gfx_v10_hqd_load`). `hq_program` now clears the EOP and IB pointers
and sets `INIT_FETCHER`. Clearing without `INIT_FETCHER` broke every
reused slot instead, which is how the bit was found.

On the iGPU `si_client_test` passed 27 of 27 in four runs in one guest,
each followed by a clean detach, and the stage 5a and 5b checks still
pass after. Stage 5's done-criterion is met for the compute cases.
Log: [client-1-8.txt](../igpu-runs/igpu-20261220T195914Z/client-1-8.txt).

**Queue pages per slot (2026-12-21).** As first built, a freed queue's
GART window kept pointing at its freed pages until the slot was used
again. Now each HQD slot's ring, EOP, MQD and writeback pages are made
and mapped on the slot's first use and kept until detach
(`sc->hq_page`, `rdna2_hq_pages_free` after bus mastering is off); the
next queue in the slot clears them. si_client_test 27/27 in four runs and
the 5b check twice (fault and clean) in one guest.
Log: [slot-pages.txt](../igpu-runs/igpu-20261221T065051Z/slot-pages.txt).

### Stage 6 plan (2026-12-21)

frescod's compute renderer runs four kernels (`fresco-compute/shaders`:
bin, raster, compose, shift). Compiled for RDNA4 they use about 70
distinct instructions, every one of which gfx1036 has, most under another
name (`GLOBAL_LOAD_B32` is `GLOBAL_LOAD_DWORD`, `S_AND_NOT1_B32` is
`S_ANDN2_B32`, the `S_WAIT_*` counters are `S_WAITCNT`). What really
differs is below the names: the memory encodings' fields, the wait
counters (`vmcnt`/`lgkmcnt`/`vscnt` instead of GFX12's split counters),
the hazards (GFX10's `s_waitcnt_depctr` and `v_nop` cases instead of
`s_wait_alu`), the workgroup id (SGPRs after the user SGPRs, not GFX12's
architected registers), and the dispatch packets. So the compiler gets a
target generation rather than a second copy: isel stays shared, and
emission takes the generation's tables, names, waits and hazards.

- **6a, encodings** (done, below): RDNA2 tables in `atrium-rdna4-isa`.
- **6b, emission**: `atrium-rdna4-compiler` with a gfx10.3 target: name
  map, field layouts, `s_waitcnt`, GFX10 hazards (LLVM's
  `GCNHazardRecognizer` as the reference), workgroup-id SGPRs. An op
  without a gfx10.3 form is a compile error, not a panic. Every kernel's
  code must disassemble cleanly with `llvm-mc -mcpu=gfx1036`.
- **6c, dispatch**: the `Blob` packets for gfx10.3 (`ACQUIRE_MEM`,
  `RELEASE_MEM`, `COMPUTE_PGM_RSRC*`, scratch).
- **6d, kernels on the iGPU**: each fresco kernel on the client node,
  compared with the CPU reference.
- **6e, frescod**: an `rdna2` architecture in `fresco-compute` chosen by
  `CAP_ISA` 4, and frescod's eight check scenes on the iGPU.

### Stage 6a: RDNA2 encodings (2026-12-21)

`atrium-rdna4-isa` now carries AMD's RDNA2 machine-readable ISA
(`spec/amdgpu_isa_rdna2.xml.xz`, from the same MIT package as RDNA4's,
`AMD_GPU_MR_ISA_XML_2026_08_06.zip`, sha256 `82404f11...c082e2`) and its
generated `src/rdna2_tables.rs`. An `Isa` value (`RDNA4`, `RDNA2`) owns a
generation's tables and its `encode`/`decode`; the free functions stay
RDNA4's. One encoder change: RDNA2's FLAT identifiers also fix the
segment bits, so when no identifier matches every fixed bit the opcode
alone chooses one.

Checks: every RDNA2 base form except MIMG round-trips with random field
values (`tests/rdna2.rs`), stage 4's hand-assembled words come out
identical, and `gen/rdna2_llvm_check.sh` has `llvm-mc -mcpu=gfx1036`
disassemble each of the 1,320 base forms encoded with zero fields: no
mnemonic differs, and LLVM refuses only 8 whose zero fields are not valid
operands (GWS and ordered-count need GDS, `V_READFIRSTLANE_B32` in VOP3
an SGPR destination). The RDNA4 compiler's tests are unchanged (138 pass;
the 5 graphics tests that failed before still fail).

### Stage 6b and 6c: emission and dispatch (2026-12-21)

`atrium-rdna4-compiler` takes `Options::target` (`Gfx12` by default,
`Gfx1036`). Isel is shared; for gfx1036 it reads the workgroup id from the
three SGPRs after the input SGPRs, and `src/emit10.rs` encodes the machine
IR from the RDNA2 tables:

- **Names**: `name10` maps each GFX12 name to the GFX10.3 one. An op with
  no GFX10.3 form, a 16-bit (true16) VALU op, `v_cmpx`, scratch, images,
  DPP and graphics exports are `Error::Unsupported`. So are global offsets
  outside 12 bits and `S_LOAD_B96`.
- **Operands**: GFX12 swapped `null` and `m0` (GFX10.3: `m0` 124, `null`
  125).
- **Waits**: one `s_waitcnt` (loads in order on `vmcnt`, SMEM and LDS on
  `lgkmcnt`, waited to 0 because SMEM returns out of order), stores on
  `s_waitcnt_vscnt null`. Every branch and label waits for everything, as
  the GFX12 emitter does.
- **Hazards** (Mesa `README-ISA.md`, LLVM `GCNHazardRecognizer`):
  VMEMtoScalarWrite gets `s_waitcnt_depctr 0xffe3` unless a VALU came
  between (after a label any SGPR counts as read); SMEMtoVectorWrite gets
  `s_mov_b32 null, 0` unless a SALU or `lgkmcnt(0)` came between;
  LdsBranchVmemWAR gets `s_waitcnt_vscnt null, 0` at branches and labels
  of a kernel that uses both. GFX10 interlocks data dependencies, so
  there is nothing like GFX12's `s_wait_alu`.
- **Local id**: the SPI writes X, Y, Z to `v0`-`v2`; a three-instruction
  prologue packs them as isel expects (`x | y << 10 | z << 20`).
- **Memory barrier**: waits, then `buffer_gl1_inv` and `buffer_gl0_inv`.
  Device-scope loads set GLC and DLC; returning atomics set GLC.
- The code ends with 64 `s_code_end`.

`atrium-rdna4-cmd::gfx10::emit_dispatch_at` writes the dispatch: the SH
offsets and `DISPATCH_DIRECT` match GFX12, but `RSRC1` keeps `IEEE_MODE`
and `DX10_CLAMP` (bits 23 and 21) at 0, `RSRC2` enables the three
workgroup-id SGPRs with `TIDIG_COMP_CNT` 2, `RSRC3` is 0, there is no
dispatch interleave, and scratch, wave64 and more than 16 user SGPRs are
refused. `atrium-rdna4`'s `Options::target` picks the compiler target,
and `Kernel::record` picks the dispatch from the kernel's target.

Checks: `tests/gfx1036.rs` compiles the four fresco kernels for gfx1036
(bin 255 dwords, compose 826, raster 7235 with 152 VGPRs, shift 178);
every word decodes with the RDNA2 tables; `llvm-mc-19 -mcpu=gfx1036`
disassembles the same number of instructions with no warning; no GFX12
name or counter is left. The cache invalidates are checked against
`llvm-mc`'s encoding. RDNA4's tests are unchanged (the same 5 graphics
tests fail as before).

### Stages 6d and 6e: frescod on the iGPU (2026-12-21)

`fresco-compute` has an `rdna2` architecture (`gpu::by_name("rdna2")`,
`for_isa(4)`): `Rdna4Arch::for_target(Target::Gfx1036)`. ACQUIRE_MEM
(GCR_CNTL 0xc3b1, the same as stage 4's hand-built IB), EVENT_WRITE,
DMA_DATA and the 7-dword RELEASE_MEM have GFX12's layout on GFX10.3, so
only the kernels and their dispatches differ. frescod allocates its
surfaces, data and check target in system memory when the device reports
no device-local heap (`render_backend::local`), as the RDNA2 node does.
The gfx10.3 dispatch takes up to 16 user SGPRs: the workgroup-id SGPRs
are system SGPRs loaded after them (bin and raster bind seven buffers,
14 user SGPRs).

frescod's `FRESCOD_GPU_CHECK` on the iGPU client node (the architecture
chosen from `CAP_ISA`): all eight scenes (rects, damage, paths, pixels,
pixels-damage, stack, moved, fullscreen) match the CPU renderer with 0
pixels different, in three runs; fullscreen takes about 20 ms at
640x480. Negative control: `FRESCOD_GPU_ARCH=rdna4` (GFX12 code) on the
same device fails every scene, each queue's VM faults and the queue is
reset alone, and the module detaches and unloads cleanly. Log:
`docs/igpu-runs/igpu-20261221T071232Z/frescod-gpu-check.txt`. frescod is
cross-built for the stock guest with the guest image's sysroot and the
explicit crt objects of `.cargo/config.toml`.

Stage 6 is done.

### Stage 7: SDMA (2026-12-21)

`rdna2_sdma.c` brings up SDMA0 (5.2.6), whose firmware comes in with the
stage 1 PSP load. As amdgpu's `sdma_v5_2_start` does on bare metal, it
un-halts the engine, enables context switching, and sets up the gfx ring
by registers: a 1024-dword ring in GART (VMID 0), the write pointer in
`SDMA0_GFX_RB_WPTR` and in a poll location, no doorbell, the read pointer
written back to memory, UTCL1 on, and `SDMA0_CNTL.TRAP_ENABLE` set. The
offsets are from `gc_10_3_0_offset.h` (GC segment 0) and the packets from
`navi10_sdma_pkt_open.h`. IH counts SDMA0 traps (client 0x08, source
0xe0). Detach clears the ring and halts the engine before GART goes; its
pages are freed after bus mastering is off.

The check (`kenv hw.atrium_rdna2.sdma=1` with psp=4 gmc=1) makes one
submission of a dword `CONSTANT_FILL` over 64 KiB, a `COPY_LINEAR` of a
patterned 64 KiB buffer, a `FENCE` and a `TRAP`. Each buffer is 16 pages
mapped into GART in reverse order, so a copy that went by physical
address would show. It does this 64 times with a new pattern each time,
and the write pointer wraps the ring (1536 dwords through a 1024-dword
ring). Each run passes only when every word is right, the fence holds its
sequence number, the written-back read pointer equals the write pointer,
and IH saw the trap. On the iGPU: 64 of 64 runs right, in three attaches.
Afterwards si_client_test (27/27) and the gmc=6 CP and queue checks still
pass. Log: `docs/igpu-runs/igpu-20261221T072206Z/sdma.txt`.

Clients do not have SDMA yet: the client node offers only the compute
queue family. A copy queue (`ATRIUM_GPU_ENGINE_COPY`) on this ring, or on
an SDMA RLC queue per VM, is the next step for uploads.

### Failure containment: the RDNA4 lessons (2026-12-21)

Bringing up RDNA4 on the R9700, several hangs needed a reboot of the box
([atrium-gpu-amd-concurrency-audit.md](atrium-gpu-amd-concurrency-audit.md),
[r9700-bare-metal.md](r9700-bare-metal.md) §5). I checked each against this
module. Here a wedged iGPU costs a host reboot at worst, so the aim is that
nothing a client does leaves GC needing more than the mode-2 reset at detach.

| RDNA4 lesson | Here before | Now |
|---|---|---|
| F0: two TLB flushes on one invalidation engine never acked again (the G5 wedge) | client VM flushes held `vm_sx`; GART flushes for new queues held nothing | `inv_mtx` around every flush (`hub_flush_both`) |
| F4: a wedged hub cost 100 ms per flush, ~20 s of stalls | same | the first timeout marks `hub_wedged`; later flushes fail at once with EIO until a GPU reset ("Recovery while clients are open") |
| Writing a live HQD wedged CPF (stage 5f) | `hq_program` programmed after a failed dequeue | it refuses; a slot whose HQD will not stop or reset goes into `hq_bad` and no queue gets it until a GPU reset |
| Fault storms (5eff3373, 0069dc1f) | one console line per fault entry, from the interrupt thread | at most 8 fault lines a second; the count held back is printed later and at detach |
| IH | an overflow was printed, never cleared | `navi10_ih_get_wptr`'s recovery: skip past the write pointer and toggle `WPTR_OVERFLOW_CLEAR` |
| NULL IH at detach panicked the box (54939f76) | an interrupt between the `fe_on` check and the enqueue could queue the service task on a freed taskqueue | `fe_on` is cleared under `ih_mtx`, and IH kicks the task with `ih_mtx` held; the 100 ms tick stops itself |
| F1, F2 (GRBM select, RLC safe mode) | already one lock (`hq_mtx`) | kept |
| F5-F7 (MES) | no MES here | n/a |

Two clients at once found a race of this module's own. A queue made right
after another client's queue reset sometimes came up dead: every HQD
register read 0 and `GRBM_GFX_CNTL` had gone back to 0 under `hq_mtx`. This
happened 5 times in about 24 paired runs. The reset left RLC safe mode
without waiting for the RLC to take the message (as amdgpu's
`unset_safe_mode` does), and the RLC wrote the select after the lock was
released. `rlc_safe_mode` now waits for the exit too: 0 in 18 paired runs.
`hq_program` also tries again after 1 ms if the HQD does not take ACTIVE,
and prints what it read.

Checks on the iGPU (`contain.sh`; log
[containment.txt](../igpu-runs/igpu-20261221T072841Z/containment.txt)):
- **Normal:** si_client_test 27/27, SDMA 64/64, the gmc=6 CP and queue
  checks, and frescod's GPU check 8/8 bit-exact ×3.
- **Two si_client_test at once:** 18 paired runs with both clients 27/27
  after the fix.
- **`kenv hw.atrium_rdna2.inject`:** each bit makes one failure on purpose,
  and the next attach runs clean:
  - 1, the first client flush times out: the hub is marked wedged, client
    work is refused at once, the mode-2 reset at detach runs, and the next
    attach passes 27/27;
  - 2, the first queue stop fails: that slot goes out of use, later
    queues take others, 27/27, and the slot is back after the reset;
  - 4, no fault lines: "1 fault lines not shown" at detach, against 1
    fault line and no count without it.

Still open from the RDNA4 list:
- reset blame per uid (9e337339);
- power: GC idles at its lowest clock (below); GFXOFF exists but is
  opt-in (`hw.atrium_rdna2.gfxoff=1`, "GFXOFF" below; rule A3.7 in
  [gpu-power-management.md](gpu-power-management.md));
- a WITNESS kernel run.

### Idle power (2026-12-21)

GFX power is read from the SMU's metrics table: `rdna2_smu_metrics` sends
`SetDriverDramAddr{High,Low}` and `TransferTableSmu2Dram(TABLE_SMU_METRICS)`,
then reads `SmuMetrics_t` (driver interface 5) from the carve-out at
96 MiB. It only reads. `kenv hw.atrium_rdna2.power=N` takes N samples during
attach, and `sysctl dev.atrium_gpu_amd_rdna2.0.power_sample=1` takes one at
any time. One SMU conversation runs at a time (`smu_sx`).

The measurements showed two bugs, each confirmed by turning it on and off:
- **Write-pointer polling.** With no client queue, GFX idles at 600 MHz,
  0% busy. From a client's first queue until unload it sat at 2200 MHz,
  100% busy, about 5 °C warmer (`GRBM_STATUS` 0xa0003028), with nothing
  queued. The cause is the MEC's write-pointer polling
  (`CP_PQ_WPTR_POLL_CNTL.EN`): turned off by hand, GFX was idle within 1 s,
  and turned back on it was busy again. Polling now runs only while a
  queue has work outstanding. A submit turns it on (under `hq_mtx`). The
  client node's 100 ms tick (`rdna2_hq_idle`) turns it off once every live
  queue's fence has landed and its read pointer has caught up. Doorbells
  (below) have since removed the polling; this path is now the fallback.
- **Waves after a reset.** A reset queue's waves kept running: the HQD
  dequeue with `DEQUEUE_RESET_WAVES` stops the CP fetching, but the
  si_client_test hang shader went on spinning and GFX stayed at 2200 MHz.
  `hq_reset`, and a stop that has to reset, now kill the VM's waves first
  (`SQ_CMD` kill by VMID, broadcast, in RLC safe mode), as RDNA4's
  `amd_gfx12_sq_kill_vmid` does. `kenv hw.atrium_rdna2.inject=8` leaves
  them, as the control.

After si_client_test (27/27) GFX is back at 600 MHz, 0% busy, within a
second. The busy time is only the work itself and the hang test's 4 s
spin. With inject=8 it stays at 2200 MHz after the hang test. Two clients
at once (6 pairs), the SDMA, CP and queue checks, and frescod's GPU check
(8/8 ×3, the same GPU times as before) still pass. Log:
[idle-power.txt](../igpu-runs/igpu-20261221T081000Z/idle-power.txt).

GFXOFF (powering GC down between jobs) came later, opt-in: see "GFXOFF"
below.

### Copy queues for clients (2026-12-21)

Clients get SDMA0 as a third queue family, `ATRIUM_GPU_QUEUE_FAMILY_COPY`
(engine `ATRIUM_GPU_ENGINE_COPY`, gpu_abi_v2.h's 3), where the device has
one worth offering. `copy_detect` (rdna2_pci.c) offers it on a GPU with
VRAM of its own, where uploads cross PCIe. GC 10.3.1, .3, .6 and .7 are the
APUs (amdgpu sets `AMD_IS_APU` by PCI ID), which share system memory, so a
shader copies as well; the 9900X's gfx1036 is one, and leaves it off.
`kenv hw.atrium_rdna2.copy=1` offers it anyway (how it is checked here),
`copy=0` never. QUERY_CAPS lists the family only when offered, and
QUEUE_CREATE refuses it with EINVAL otherwise.

The client never writes engine commands. A copy queue's QUEUE_SUBMIT takes
`blob_va` as a user pointer to `blob_size / 32` `atrium_gpu_copy_op`
records: COPY (src, dst, size) or FILL (dst, size, a dword value). The
front-end (fe/queue.rs `read_copy_ops`) checks every one before the kernel
writes a packet from it: a known op, unused fields 0, size > 0, every byte
it touches inside the client arena (so no request reaches the kernel's IB
windows below it), fills dword-aligned, at most 64 requests and 256 MiB in
all. rdna2_fe.c then writes COPY_LINEAR / CONST_FILL packets in 2 MiB
pieces into the queue's IB window.

The IB window is 64 kernel pages per copy queue, mapped read-only into the
queue's VM at `0xc0000000 + slot * 256 KiB` (16 copy queues per device):
32 slots of 8 KiB, one per pending submission, so a slot is rewritten only
after the engine finished the submission before it. One kernel ring
(VMID 0, `rdna2_sdma.c`) serves every copy queue: per submission an
INDIRECT_BUFFER packet carrying the client's VMID (as
`sdma_v5_2_ring_emit_ib`), then a FENCE and a TRAP. All the client's
addresses translate through its own page tables.

Failure handling, the same containment as the compute queues:
- **Faults.** Copy work counts as landed only once the IH has passed its
  trap (`rdna2_sdma_trap` records the fence at each trap), and the IH
  counts faults per VMID (`vmid_faults`). A copy queue whose VMID's count
  moved since it was made is lost: its work fails with EIO, it refuses
  more. A fault entry comes through the IH before the trap of the work
  that raised it, so a faulting copy fails rather than retiring on its
  fence. A new copy queue on the same VM runs.
- **Hangs.** Work that has not landed after the 4 s hang check: if the
  engine did run it (only the trap went unseen) it retires; if another
  queue's work is ahead of it on the ring, this queue waits (that queue's
  check fires). Otherwise this queue is lost and SDMA0 is reset alone
  (`rdna2_sdma_reset`, see below); if the engine will not freeze it is
  halted instead and copy work fails with EIO until the mode-2 reset at
  detach. Compute runs on either way. `kenv hw.atrium_rdna2.inject=16` is
  the positive control: a fill of the marker 0x4a4e4721 is preceded by a
  POLL_REGMEM on memory that never changes.
- **Close.** Closing a copy queue waits (at most 1 s) for its newest
  submission, then unmaps and frees its window; if it never lands the
  engine is reset first.

Checked on the iGPU with `copy=1` (si_client_test case 9c, 22 checks): a
fill and a 9 MiB copy at odd offsets land exactly with the bytes around
them untouched; 40 fills back to back land in order; ten malformed
requests are refused with EINVAL and the queue runs on; a copy into a
read-only binding and one from unmapped VA fail with EIO and leave the
read-only BO unchanged; a queue closed with 9 MiB in flight is followed by
one that runs; compute runs beside it all. 49/49 four times, two clients
at once 6/6, the injected hang (EIO after 4.06 s, engine halted, the next
attach clean), and without `copy` the negative control (28/28, QUEUE_CREATE
refused). The SDMA, CP and queue checks and frescod's GPU check (8/8 ×3)
still pass. Log:
[copy-queue.txt](../igpu-runs/igpu-20261221T080244Z/copy-queue.txt).

The engine reset (added the same day) follows amdgpu's
`amdgpu_sdma_reset_engine` for sdma_v5_2: in RLC safe mode (under
`hq_mtx`), ring and IBs off, `SDMA0_FREEZE.FREEZE` and a bounded wait for
`FROZEN` (or `STATUS1` idle), F32 halted, UTCL1 off, a 50 µs pulse of
`GRBM_SOFT_RESET.SOFT_RESET_SDMA0`, unfreeze, then a fresh ring from 0.
The PSP-loaded microcode survives it. Each copy queue keeps a track of its
newest submission under `sdma_mtx` (`struct rdna2_cq_track`); the reset
marks every queue's unlanded range, (seen, last], dead, and the
front-end fails those with EIO, checked before "landed" since later work
lands with higher sequence numbers. The queues themselves run on. Checked
with inject=16 three times: the hung work fails after 4.06 s, another
queue's fill queued behind it fails with EIO, the hung queue refuses more,
the other queue's next fill lands, a new queue runs, all in the same
attach (54/54). Without inject, 49/49 twice and two clients at once 4/4;
without `copy` 28/28; SDMA, CP and queue checks and frescod 8/8 ×3 pass.

Open: a dGPU (gfx10.3.0/.2/.4/.5) also needs VRAM heaps before a
copy queue earns its keep; this module serves system memory only.

**Copies name bound memory only (2026-12-26, branch `rdna2-copy-bound`).** A
copy or fill whose source is not wholly inside one binding of the VM, or whose
destination is not wholly inside one writable binding, is refused at submit
with `EINVAL` (`fe/vm.rs` `copy_claim`, under the VM's range lock, which also
holds the submission's ranges until it lands or fails). A client's own
`VM_UNBIND` of a binding a pending copy reads or writes is refused with
`EBUSY`. Teardown (the BO's last close, process exit) is never refused. It
takes the binding out of the checked set (no new copy can name it), then
waits, holding no lock, for the recorded submissions that use it to land
(`fe/queue.rs` `settle`); only if they do not are the VM's copy queues
stopped, and then the PTEs are cleared and flushed. A copy queue's close
waits the same way for its own outstanding work. Such a wait ends a reset
charged to the app only when the engine's read pointer has not moved for
1 s and the oldest work not landed is the app's own (by sequence number,
the rule `fe_cq_hang` uses); stuck on another app's work, it waits for
that queue's own hang check. At the 30 s cap the reset is charged to the
owner of the oldest work not landed (the ring head) only if that one
submission has been the head for 10 s (`RDNA2_FE_HEAD_MS`; a 256 MiB
submission takes far less at any working rate), and a live queue owns it
(`charge_ring_head`; a closing queue, already out of the queue list, goes by
its own snapshot). If the head kept changing (everything moved, if slowly,
say with graphics taking the bandwidth) or nobody live owns it, the reset is
uncharged (`copy_uncharged`). The engine reset only marks the copy queues'
work dead and kicks the service task; it never calls back into the Rust
front end, so it cannot block on a queue lock a caller holds. The cap is not reached by legitimate work: a submission
carries at most 256 MiB (`ATRIUM_GPU_COPY_MAX_BYTES`; the ICD splits larger
copies) and a copy queue holds at most 1 GiB in flight (EAGAIN past it, as
for a full ring), so the engine's 16 copy-queue slots hold at most 16 GiB,
under 30 s at anything over 0.6 GB/s (si_client_test 9e measures the
rate, alone and with a compute client running). This holds because every
copy queue feeds the one SDMA0 ring, which runs strictly in order: hardware
queues per client (MES, or several SDMA rings) would break it, and the
bound must then be redone. So a normal exit loses nothing, and an app whose work queued behind
another's is never charged. Open: a teardown's wait can hold an exiting
process up to 30 s; the follow-up is to leave the binding mapped with its
pages kept and let a taskqueue settle, clear, flush and free it. Before this, such an access faulted,
and the hubs send a faulting access to their fault-default page, which every
VM shares (a channel between apps). Memory safety did not depend on it: the
free order already kept unbound pages until the VM was idle. si_client_test
9c checks the refusals and the `EBUSY`. Each request must fit in one binding,
which no Vulkan copy breaks; the ICD must never merge copy regions across
buffers (sparse binding would need this revisited). `kenv hw.atrium_rdna2.inject=0x10000` skips the binding check so
si_client_test (`SI_COPY_UNCHECKED=1`) can still show a copy fault stays in
its VM. 9d (`SI_COPY_BEHIND=1`, inject SDMA_HANG) and 9e (`SI_COPY_MOVING=1`,
inject 0x20000: a 10 ms cap and a head that counts at once) use two minted
clients, A and B: B exits with work behind A's hung (9d) or still-moving
(9e) copies, and exactly one reset is charged, to A's uid (`copy_charges`,
`copy_charge_uid`); B mints again and A, banned, cannot; nothing is reset
uncharged. 9g (same inject) has A close its own queues mid-copy: charged to
A by its own snapshot. 9f (`SI_COPY_MOVING=2`, inject 0x40000: the head
never counts) expects one uncharged reset and no charge.

### Doorbells for compute queues (2026-12-21)

A submit rings the queue's doorbell instead of relying on the MEC's
write-pointer polling, as amdgpu does (`gfx_v10_0_ring_set_wptr_compute`).
At attach the module maps BAR2 (2 MiB, the doorbell aperture). When the
MEC starts (`rdna2_mec_enable`) it enables the NBIO doorbell aperture
(`RCC_DEV0_EPF0_0_RCC_DOORBELL_APER_EN`, NBIO 7.2 segment 2, as
`nbio_v7_2_enable_doorbell_aperture`), sets the MEC's doorbell range
(`CP_MEC_DOORBELL_RANGE_LOWER/UPPER`, Navi10's KIQ to user-queue end) and
`CP_PQ_STATUS.DOORBELL_ENABLE`, and leaves `CP_PQ_WPTR_POLL_CNTL.EN` off for
good. Each HQD gets a 64-bit doorbell at Navi10's layout,
`AMDGPU_NAVI10_DOORBELL_MEC_RING0` + slot, programmed into
`CP_HQD_PQ_DOORBELL_CONTROL` (offset, `DOORBELL_EN`) when the queue is
programmed, and a submit writes the new write pointer to it after the ring
writes (`wmb`). The writeback copy of the write pointer is still written,
for the hang report and the idle check. Without BAR2, or with
`kenv hw.atrium_rdna2.doorbell=0`, the module polls as before.

`kenv hw.atrium_rdna2.inject=32` skips the doorbell write, the negative
control: si_client_test then fails every test whose work must run
(14 passed, 13 failed, 3 runs), so the work runs because of the doorbell
and nothing polls. Without it: 28/28 ×3, copy queues forced on 49/49 ×2,
two clients at once, the SDMA, CP and queue checks, frescod's GPU check
8/8 ×3, and GFX at 600 MHz, 0% busy, whenever no work is queued, with no
polling to switch. Run log: `docs/igpu-runs/igpu-20261221T080244Z/doorbells.txt`.

The negative control found a leak older than doorbells: pages a VM held
after an unbind during outstanding work (its deferred list) were never
freed, so the BO count never reached zero and the module could not
detach. kpi's `LinkedList` has no `Drop`, so dropping or replacing the list
freed neither its nodes nor the pages in them. `fe/vm.rs` now keeps the list itself
(`Deferred`, freed entry by entry); with the control, the module unloads
after each of the three runs.

### Recovery while clients are open (2026-12-21)

Some failures leave GC in a state only a reset clears: a TLB flush that
never acks (`hub_wedged`), a copy engine that will not freeze
(`sdma_wedged`), an HQD that will not stop (`hq_bad`). Before, each made
the device refuse client work until the mode-2 reset at detach, which
needs every client gone. Now `rdna2_recover.c` resets GFX under the open
clients, as amdgpu's mode-2 recovery does (`sienna_cichlid_mode2_*`):

1. SDMA0 halted (`rdna2_sdma_quiesce`), the MEC halted, the IH drained;
2. our TMR and PSP ring destroyed, BAR0 kept (`rdna2_psp_unload`);
3. the SMU's mode-2 reset (`rdna2_gfx_reset`);
4. the PSP ring, TOC, TMR, every GFX/SDMA image and the RLC autoload again
   (`rdna2_psp_reload`), then 100 ms and a check that the RLC runs;
5. GFXHUB's GART (`rdna2_gfxhub_restore`; MMHUB kept running), then every
   live VMID's context and `SH_MEM` apertures, and a flush of each
   (`rdna2_vm_restore`, from `vmid_root`);
6. the MEC with doorbells, and every live queue's HQD programmed afresh,
   empty (`rdna2_hq_restore`); SDMA0 with a fresh ring
   (`rdna2_sdma_restore`).

Clients keep their VMs (the page tables are in the carve-out, which the
reset leaves alone), BOs and queues. Every submission that had not landed
is dropped: each compute queue gets a dead range (fence, seq], as copy
queues already had for an engine reset, and the front-end fails those with
EIO (`rdna2_fe_q_state`, `QState::landed`). The queues take new work at
once. A queue whose HQD will not take after the reset is the only one lost.

A dropped submission reads as failed from then on, never as done, whatever
the fence says later. Each hardware queue keeps up to `RDNA2_HQ_DEAD_N` (4)
dead ranges, one per reset that dropped work (`rdna2_hq_dead_add`): a GPU
reset, a shared GFX ring reset, and a compute queue reset
(`rdna2_hq_reset`, which moves the fence past the dropped work only after
recording it). A compute queue reset takes the start of its range from the
fence read before the hung waves are killed: killing them can let the CP
reach the end-of-pipe write, so a fence read afterwards can name work that
never finished (igpu-20261227T041943Z recorded no range at all). Work whose
fence lands between that read and the kill reads failed too: EIO for work
that may have finished, never done for work that did not. The hq self-test
forces that case: inject 0x400000 writes the fence forward to the hung number
between the read and the kill, and the hung work must still read failed; with
0x800000 as well the reset reads the fence after the kill, the old order, and
the self-test must fail with the hung work reading done. A range that touches
the newest one joins it; otherwise it is a range of its own, so work that
landed between two resets stays done.
When the ranges run out, the two oldest merge, so the work between them
reads failed (the safe side). A copy queue's single range is widened by a
second engine reset, never replaced.

When a compute queue's or the graphics ring's own reset fails, a GPU reset
is owed, and the fence can still move until it runs. What had not landed
before the failed reset's wave kill reads failed from then on (`hq_lost`),
and the GPU reset makes it a dead range. It is kept apart from the dead
ranges until then, since those decide whom the reset is charged to
(`hq_mark_bad`). `si_leftover ringfail` checks it on the shared ring: A's
endless job, B's behind it, the ring stuck (inject 0x8, the waves left) with the
fence pushed past both (0x400000): B's work must read `EIO`. With 0x800000 as
well B's reads done.

**The VM's other queues** (run igpu-20261227T140435Z-killsib: without the marks the killed job read done every time). A
wave kill hits every wave of the VMID, so another queue of the same VM has its
running work killed too, and its fence still lands. Before each kill
`hq_kill_mark` reads the fence of every live queue of that VMID and records
what had not finished; that work reads `EIO` once its fence lands, never done.
Not sooner, unlike a dead range: work still queued may yet run, so its memory
must stay. Two kinds of work read `EIO` though they may have run whole, both
deliberately, to never read done for killed work: work whose fence lands
between that read and the kill, and work that was queued and not started.
Marks are one range a kill, kept on the client's own queue (on the shared
graphics ring the virtual one, so no other client's work is touched) and given
up once the front end is past them. Work that finished between two kills stays
done; only past four unretired ranges do the two oldest merge.
`si_leftover killsib` checks it; with inject 0x40000000
nothing is marked, the control.

**RESET_QUEUES does nothing on this chip's graphics queue**, idle or hung: the
KIQ lands its fence and the HQD stays active (18 of 18, runs
igpu-20261227T132838Z-killcharge and igpu-20261227T140510Z-resetqprobe), while
PREEMPT with the same fields works on an idle one. The driver no longer sends
it: a ring the wave kill does not free goes straight to a GPU reset.

**Before `gfx_share` goes on**, two tests must exist: the merge past four
ranges, and another account's jobs interleaved on the shared ring during a
kill (they must stay done).

Every client entry point that touches the GPU (`rdna2_fe_*`) holds
`reset_sx` shared; the reset holds it exclusive, so no ioctl is midway
through a register sequence while GC goes down. The reset runs on the
client node's service task, after a service pass, and the pass runs again
after it, so dropped work fails at once. A wedge kicks the task; so does
`sysctl dev.atrium_gpu_amd_rdna2.0.recover=1` (root), and
`dev.atrium_gpu_amd_rdna2.0.gpu_resets` counts them. A reset that fails,
or a fourth within 60 s, leaves the device dead: new objects and work are
refused with EIO, no engine is touched again, closes still work, and
detach and a fresh attach recover. `rdna2_cp_vmid_init` now takes
`hq_mtx`: it selects through `GRBM_GFX_CNTL`, which HQD programming uses
too.

Checks on the iGPU (log
[recovery.txt](../igpu-runs/igpu-20261221T080244Z/recovery.txt)):
- si_client_test 9d (`SI_RECOVER=1`): a queue's never-ending job fails
  with EIO 301 ms after the reset is asked for, well before the 3 s hang
  check; then that queue, another VM's queue open across the reset, and a
  copy queue (with `copy=1`) all run clean work, so VMs, mappings and
  queues came through. 32/32 ×3, and 55/55 ×3 with copy queues. A reset
  takes 284-307 ms.
- `inject=1` (a client flush times out) and `inject=2` (a queue stop
  fails), two runs in one attach: each failure resets GFX in place and the
  second run passes 28/28 without a detach.
- 60 frescod GPU-check runs in one attach while three resets ran: 60/60
  passed. The resets fell between runs, so this shows new clients after
  each reset; work in flight across one is 9d's case.
- A fourth reset within 60 s gives up: client work fails with EIO and the
  sysctl answers ENXIO; detach and a fresh attach run 28/28.
- Regressions: CP, queue and SDMA checks; 28/28 ×3; two clients with copy
  queues; frescod 8/8 ×3; GFX back at 600 MHz, 0% busy, after work.

Not done: blaming the client that caused the reset (all unlanded work
fails alike), and resubmitting innocent work.

**Nothing is freed under a failed TLB flush (2026-12-31).** Until a GPU reset has
completed, a destroyed VM keeps its VMID and tables (sysctl `vmids_dead`), a copy
queue its window (`cq_parked`), and BO pages wait with those parked for a GL2 flush
(`gl2_parked_pages`). The first two are bounded by the VMIDs and the window slots;
past `RDNA2_GL2_PARKED_MAX` pages no new BO is given out. Before, the tables and the
window went back at once and the BO pages once their VM was idle, while the hub could
still hold translations of them. Only root is known to make a flush fail: inject 0x1, or
sysctl `flush_fail`, which `si_leftover flushpark` uses to check all this. At detach
kept tables go back once bus mastering is off (`rdna2_cp_free`).

### GFXOFF (2026-12-25)

**A graphics queue's first job was lost with `gfxoff=1`** (kits next59 to next67,
2026-12-31, `docs/igpu-runs` on branch `rdna2-hang-trail`). It takes clock gating and RLC
power gating together. The first job of a queue just made is lost when it comes while GFX
is clock-gated and power gating is due but not done, about 100 to 330 us after the
clear-state preamble, later with a longer `RLC_PG_DELAY_3`. The CP takes the
INDIRECT_BUFFER packet, no fetch of the IB is under way, and only a GPU reset helps. A
queue that has run a job lost none of 8400 more, after gaps of 0 to 3 ms. Why only the
first job is not known. No TLB flush or context rewrite cures it (next63).

The cure (`pg_hold`): RLC power gating only while GFX may go off. `gfx_pg` sets
`GFX_PG_ENABLE` just before each `AllowGfxOff` (100 ms after the last hold) and clears it
after each wake's ping, so that while GFX is in use the RLC never gates it. If the bit
can't be set, no allow goes out; if it can't be cleared, GFX is taken as lost. In next67 0
of 546 first jobs were lost with it, at the times where without it each run lost its
first. What it gives up is power gating between jobs less than 100 ms apart. kenv
`pg_hold=0` is the old way (the negative control); sysctls `pg_ons`, `pg_offs`. With
`gfxoff=0` nothing changes.

Run on the iGPU (kit next68, 2026-12-31, no freeze). With the cure 0 of 2100 first jobs
were lost: 540 on queues made by the call that woke GFX and 1560 back to back, sent at
once, 100 us and 150 us after the queue was made, turns off and on. With `pg_hold=0` the
new queue's first job was lost 3 of 3. The hang, kill, reset and turns modes passed with
`gfxoff=1`, and so did a soak of 25 attaches of 10 wakes: 1329 wakes in that guest. The
power with one queue and a small job each 16 or 500 ms was too noisy (GFX 1.5 to 7.8 W) to
show what the cure costs.
The merged driver, with the fix for memory after a failed flush, passed the full set with
`gfxoff=0` (kit next69: 5, 3 and 55 checks).

**The cure had a hole, found in kit next70** (2026-12-31; hold.sh, `wakenew` with turns
on, run 3): the first queue made after the attach lost its first job. Its wake came within
1 ms of the allow. Then the bit is cleared while the RLC may already be gating, which it
does not take back (the likely cause; `si_leftover wakeat` tests it at set times from the
allow on). Every wake tested before came 100 ms or more after its allow. So a wake now
waits until `off_min_us` (kenv, 2000) after the bit was set, and only then sends
`DisallowGfxOff`: GFX goes down first, and the wake is one like the others. It costs up
to 2 ms, only for work that comes in those 2 ms. `off_min_us=0` is the negative control;
sysctls `off_waits`, `off_last_us`.

**That was not the cause, or not all of it** (kit next71, 2026-12-31): 2 of 1123 wakes
lost their job, one with the wait and one without, 10.6 and 15.6 ms after the bit was
set. The SMU takes 4 to 10 ms to answer the allow, so the wait never came into play. What
is suspected now is the time after the wake: from GFX up to the bit cleared, GFX is idle
with gating armed, and the driver looks for the SMU's answer only each millisecond. If
the RLC starts to gate in there, the clear comes in the middle of it. `si_leftover
wakegap` tests that with a delay put in there (sysctl `wake_gap_us`), and kenv `pg_delay`,
sysctl `smu_poll_us` and `clear_last_us` go with it. A stuck graphics queue's report ends
with its last wake's times, `RLC_GPM_STAT` and `RLC_PG_CNTL` (`rdna2_gfxoff_say`).

The same run showed that with `turns=1` GFX was never off for more than about 1 ms while a
queue was open: `rdna2_turn_run`, which runs with the service task every 100 ms, held GFX
before it looked whether any job waits. It looks first now.

What did not work (branch `rdna2-gq-first`): the bit cleared only while a queue starts, and
an empty kernel IB run on it before the bit is set again. That IB itself never landed, 30
of 30. It came within microseconds of the bit's change and of the preamble; which of the
two matters is not known, so `si_leftover wakenew` makes queues in the very call that
wakes GFX.

Opt-in: `kenv hw.atrium_rdna2.gfxoff=1` before attach, with the client
node and doorbells (the polling fallback writes GC registers from the
tick, so GFXOFF refuses to start without doorbells). Code:
`rdna2/rdna2_gfxoff.c`.

**It froze the whole host twice.** On 2026-12-30 the machine froze hard with
`gfxoff=1`, each time while a compute queue was being programmed by registers just
after a wake, at the 5th and the 7th wake (branch `rdna2-hang-trail`,
`docs/igpu-runs/*-hostfreeze*`). What froze it was never seen. Two things changed
since, and together they passed 750 wakes with no freeze and no lost job
(igpu-20261230T194037Z-next57, that branch's trial code; 0 in 750 bounds the rate
below about 0.4 %):
- queues are mapped by the KIQ from a filled MQD (5b);
- after each wake `gfx_ping` asks the KIQ for a fence, through memory and a
  doorbell, before any GC register is touched (the slowest took 1.0 ms). With no
  answer in 100 ms GFX is taken as lost: no GC register is touched again until the
  host is power cycled. Inject 0x80000000 loses the ping. sysctls `pings`,
  `ping_max_us`. A KIQ that goes silent later, under a hold, is a GPU hang with GFX
  up, so a GPU reset (`turns_test` 0x10000 makes it silent for one app's unmap), and
  GFXOFF is not allowed while a reset is owed, or its wake would ask that KIQ: the
  skip is logged and counted (`gfxoff_allow_skips`) and tried again each second.

Which of the two keeps the freeze away was not separated. This code itself then passed
1367 wakes with no freeze and no lost first job (kit next58, 2026-12-31; the rate is
below 0.22 %, 95 %); the slowest ping took 80 us, the slowest map 10.1 ms.

Before each allow the KIQ is asked too (`gfx_ping_allow`), so that one that hung
unnoticed is found while GFX is still up. With no answer in 100 ms there is no allow,
`allow_ping_fails` counts it (`allow_ping_skips`: it could not be asked), and a GPU reset is owed that no one is charged for; the
allow is asked for again each second and goes out once that reset is done. Before, the
next wake's ping was lost and the device with it. `turns_test` 0x20000 makes the KIQ
silent from an allow until the reset. sysctls `allow_pings`, and `gfxoff_ms`: how long
GFXOFF was allowed, up to the last wake (the SMU doesn't say when GFX was really off).
Not run on the iGPU yet.

After a GPU reset the gating goes back on only once a graphics queue has read its
preamble (`recover_gating`): put on before that, the CP never read the preamble, and
nothing revived it. With this order draws after a reset passed 3 of 3 (next59). With
no graphics queue at all the gating stays off, and that is logged.

The driver has no suspend method. One added later must first hold GFX on
(`rdna2_gfx_get`), as shutdown does, or a retried allow could come during it.

Before `gfxoff=1` can be the default (review, 2026-12-30), still owed after the full run with the cure above:
- several thousand wakes under real use (drawing by turns, Ludus, idle and resume)
  over several cold boots, with crash recording on;
- the idle power it saves, measured, less what `pg_hold` gives up between jobs: without
  that there is no reason to switch;
- the case left open closed: a KIQ that was wedged, unnoticed, before GFX went off
  costs the device at the next wake. A KIQ ping before each allow would find it.

**RLC power gating is made sure of, not assumed.** It needs no SMU message, and
the iGPU gets no full power cycle between guests, so an earlier guest or the
firmware could leave it on. `rdna2_pg_off` clears `GFX_PG_ENABLE` in RLC safe
mode and reads it back at attach (once the RLC runs), after every GPU reset and
at detach. If it still reads as on, or the RLC does not answer safe mode, attach
fails and a recovery gives the device up. Root reads it with sysctl `pg_cntl`. This matters because gfx1036 is reported
on Linux to lose GPU writes after some 0.2 ms of idle, which the reporters put
down to this gating rather than to GFXOFF (ROCm/rocm-systems issue 13469, not
checked by us). `si_leftover idlejob` looks for that with `gfxoff=0`: kernel jobs
after idle gaps of 0.1 ms to 1 s. Every one landed, 3 of 3 runs (next58).

What it turns on, following amdgpu for GC 10.3.6 / SMU 13.0.5 (MIT):
- **SMU side** (`smu_v13_0_gfx_off_control`): `AllowGfxOff` (22) and
  `DisallowGfxOff` (23). At start the driver reads
  `GetEnabledSmuFeatures` and refuses unless `FEATURE_GFXOFF_BIT` (49) is
  set; on this chip it is (features `0x0006ff37a15fefbf`).
- **RLC side**, in RLC safe mode: GFX clock gating as
  `gfx_v10_0_update_gfx_clock_gating` does it (fine grain, medium grain
  with RLC and CP memory light sleep, 3D and coarse grain CGCG/CGLS with
  idle threshold 0x36, `CP_RB_WPTR_POLL_CNTL` idle count), the CP's GUI
  idle signals (`CP_INT_CNTL_RING0/1` CMP_BUSY, CNTX_BUSY, CNTX_EMPTY,
  GFX_IDLE), then the save-restore machine, `RLC_PG_CNTL.GFX_PG_ENABLE`
  with the RLC-SMU handshake left on (bit 23 clear) and a CGPG hysteresis
  of 0x4E20 refclks in `RLC_PG_DELAY_3` (`gfx_v10_cntl_power_gating`).
  `hw.atrium_rdna2.gfxoff_cg=0` leaves the clock gating out.

The rule that keeps it safe: GC registers are touched only while GFX is
held on. `rdna2_gfx_get` / `rdna2_gfx_put` count holds (`gfx_sx`); the
first hold sends `DisallowGfxOff` (the SMU answers once GFX is up), and
100 ms after the last hold goes (amdgpu's `GFX_OFF_DELAY_ENABLE`) a timeout
task on the client node's taskqueue sends `AllowGfxOff`. Every client
entry point holds GFX (`FE_GATE` in `rdna2_fe.c`), as do the service
task's fault clearing, a GPU reset (`rdna2_recover`, which turns the RLC
gating back on after the reset) and detach (`rdna2_gfxoff_stop`: GFX held
on for good, gating off). Work already queued needs no hold: the SMU keeps
GFX up while the CP is busy, and a doorbell wakes it. The power sample
(`power_sample=1`) does not wake GFX: while GFXOFF is allowed it prints
`0xdeadbeef` instead of reading `GRBM_STATUS`. sysctls `gfxoff_allows` and
`gfxoff_wakes` count the transitions. (`gfxoff_probe=1`, a bring-up probe that
read `RLC_GPM_STAT` with GFXOFF allowed and nothing holding GFX on, gave the
values below; it is removed.) Attach sends `DisallowGfxOff` before its first GC
access, and is refused without an answer; detach and a guest's shutdown send it
too. Not after a clean detach, though: sent 2 ms after detach's mode-2 reset the
SMU did not answer it in 30 s, and the next attach still found its mailbox busy
(2026-12-30).
So detach sends it only before its reset, and attach skips it when the PSP's last
ring command was a destroy (`rdna2_psp_ring_gone`), which only a detach with GFX
held on sends; the next attach found GFX readable after it 120 times of 120. With
GFX possibly down, detach leaves the ring, so that attach asks first.
`rdna2_gfx_reset` also waits 150 ms after the SMU's answer before any GC register
or SMU message, for the answer can come before the reset is over. Not tested: a
host suspend or a long idle between a detach and the next attach, in case the
SMU's firmware allows GFXOFF again after a mode-2 reset. While GFX may be down (`gfx_off`), GC register accesses are refused, counted
(`gfx_refused`) and logged, and the first one gives the device up, as does a hold
the SMU does not answer. A refusal in a log is a bug to find (a path without a
hold), not the guard working: a path that looks just before GFXOFF is allowed
still reaches the bus after GFX went down. Only holds close that. (2026-12-28,
no refusal in any run of next58 and next59.)

What was measured (logs:
[gfxoff.txt](../igpu-runs/igpu-20261221T080244Z/gfxoff.txt)):
- **GFX powers down when idle.** With the SMU and RLC power gating alone,
  the probe read `RLC_GPM_STAT` 0xb40016: GFX power and clock status on,
  so GFX never went down. With clock gating added it was 0x140016, still
  on. With the CP's GUI idle signals added it is 0x40000: GFX power and
  clock off. The probe's GC read itself did not hang (the RLC answers).
- **Watts: no visible change.** The SMU metrics' VDD and SOC rails are
  shared with the CPU cores and the rest of the SoC; idle SOC was
  10.2-10.9 W in both arms over 3 runs of 15 samples each, and VDD moved
  with the host's CPU load (5-46 W). GFX's own share at 600 MHz idle is
  below that noise. There is no per-GFX power reading on this chip.
- **SMUIO's GFXOFF status** (`SMUIO_GFX_MISC_CNTL`, 0x00c5 in yellow
  carp's SMUIO) read a constant 0x17 in both arms: this chip's SMUIO is
  13.0.10, and Linux has no reader for it (whether the register is elsewhere
  there is not known). SMUIO
  is now in IP discovery (`rs/ipinfo.rs`), and the raw value is printed
  in the power sample; it is not used.
- **Work across it (2026-12-24; later runs lost jobs and froze the host, see
  above).** si_client_test 9e (`SI_GFXOFF=1`): a queue used,
  idled 2 s three times (GFXOFF allowed each time), runs again, as does
  another VM's queue and a queue made after; GFX woken for each. The full
  test 46/46 ×3, with copy queues 69/69 ×2, frescod's GPU check 8/8,
  recovery (inject 1 and 2, the 60-run reset load, the give-up limit), two
  clients at once, and 4 attach cycles all pass as without GFXOFF.

Why it stays opt-in: no measurable saving on this chip yet, and the
evidence that the SMU itself (not only the RLC's coarse power gating)
takes GFX off is indirect. Since 2026-12-30 the freeze comes first: it is not to
be turned on, by default or on a machine in use, until that is fixed and shown
fixed over some hundreds of wakes.

### Stage 9 plan: 3D graphics for Ludus (2026-12-25)

Ludus (the game) first runs on real hardware here, so graphics comes before
display. Until now the iGPU ran compute only: the compiler refused vertex
and pixel shaders for gfx1036, the module had no graphics queue, and the
command builder and the Vulkan backend knew only GFX12's draw state.

What Ludus's renderer needs (ludus-render/src/vulkan.rs and shaders/,
Vulkan 1.0, no extensions; the list came from the Ludus thread):
- shaders: `shadow.vert` (push mat4, one vec3 attribute, position only,
  depth-only pass with no pixel shader); `scene.vert` (push constants,
  vec3 + vec2 attributes, a vec3 and a vec2 varying); `scene.frag` (push
  constants, one uniform buffer, two `sampler2D`, `dFdx`/`dFdy`,
  `normalize`/`cross`/`dot`/`length`, `floatBitsToUint`, `textureLod` at
  lod 0, branches, a vec4 and a uvec2 output). No loops, discard,
  geometry or tessellation.
- targets: R32G32B32A32_SFLOAT and R32G32_UINT colour in one pass,
  D32_SFLOAT depth, up to 4096 wide; a 4096x4096 D32 shadow map rendered,
  then sampled as an ordinary texture; R8G8B8A8_SRGB textures, no mips;
  samplers linear+repeat and nearest+clamp-to-edge.
- pipeline: indexed triangle lists with 32-bit indices, one instance,
  R32G32B32 and R32G32 float attributes from one binding; no culling, no
  blending, one sample; depth test and write with LESS (and GREATER);
  push constants in both stages; clears on load; image-to-buffer and
  buffer-to-image copies.
- the gate: `scripts/ludus-m1-check.sh` against the CPU oracle.

Order, each step checked before the next:
1. **Compiler, gfx1036 graphics** (host only). An NGG vertex shader, as
   on GFX12 (`GS_ALLOC_REQ`, primitive export), with positions by `EXP
   POS0` and varyings by `EXP PARAMn` (GFX11+ write an attribute ring
   instead). Pixel shaders interpolate
   with `V_INTERP_P1/P2_F32` (VINTRP, `m0` = the primitive mask) instead of
   GFX12's `LDS_PARAM_LOAD`; colour by `EXP MRTn` (`compr` for 16-bit),
   depth-only pipelines with no pixel shader. Then MIMG sampling, DPP
   derivatives, and the scalar loads for push constants and the uniform
   buffer. Checked by `tests/gfx1036.rs` and `llvm-mc -mcpu=gfx1036`.
2. **Kernel graphics queue.** The legacy ring CP_RB0 did not take a
   write pointer at stage 3; amdgpu runs gfx on 10.3 as a gfx HQD
   (`gfx_v10_0_gfx_mqd_init`, `CP_GFX_HQD_*`), with the clear-state
   preamble. Offered to clients as the graphics queue family.
3. **Command stream** (`atrium-rdna4-cmd`): gfx10.3 context registers
   (VGT, PA, SPI, SX, CB, DB), `DRAW_INDEX_2`, colour and depth targets
   in gfx10.3's surface layout (linear first).
4. **Vulkan backend**: the iGPU arch in the native backend; a triangle
   against the Tier-2 oracle, then the three Ludus shaders, then the gate.

The Vulkan steps follow the R9700's bring-up
([atrium-vulkan-delivery-plan.md](atrium-vulkan-delivery-plan.md)),
Shankar's call (2026-12-24): phase 0 (storage-buffer compute that turns
the seed into 42, a solid and a smooth triangle, through the Khronos
loader, every pixel checked), phase 1 (the capability audit: each query
against what the iGPU does), then Ludus, then paired timings against
RADV on this same iGPU, three runs per arm, workload by workload, as the
R9700 did for W1-W15. The RADV arm needs the iGPU bound to `amdgpu` on the
host for the run and returned to `vfio-pci` after; ask first.

The native backend (`aqueduct-gpu-host/src/tier3_rdna4/`) is GFX12
throughout: shader compiles, dispatch and draw emission, and image and
buffer descriptors. The iGPU path takes the target from
`QUERY_CAPS.isa_family` when the backend opens and passes it to those
four places: `Target::Gfx1036` for the compiler, `gfx10::emit_dispatch_at`
for dispatches, a gfx10.3 draw builder (`atrium-rdna4-cmd`, modelled on
si-client-test's `tri10_build`) for render passes, and gfx10.3
descriptors. Anything not yet done for gfx10.3 is refused by name, never
emitted as GFX12.

### Stage 9a-9b: shaders and the graphics queue (2026-12-25)

**9a, compiler** (d9859bce1). `Target::Gfx1036` takes vertex and fragment
shaders. Vertex shaders are NGG as on GFX12. The SPI inputs differ: user
SGPRs from s8, and 9 input VGPRs with the vertex id in v5 and the
instance id in v8. Varyings go out as `EXP PARAMn`, in location order.
Fragment inputs use VINTRP (`v_interp_p1/p2_f32` with `m0` = the
primitive mask, `v_interp_mov_f32` P0 for flat inputs), and the last
colour export sets VM. Writing a VGPR that an export still reads waits on
`expcnt`. DPP16 is VOP1 with SRC0 0xfa and a second dword. `S_LOAD_B96`
becomes two loads, and MIMG is used for sampling. 16-bit colour exports
(`EXP COMPR`) are refused for now. `tests/gfx1036_graphics.rs` compiles
Ludus's `shadow.vert`, `scene.vert` and `scene.frag`. It checks that
every word decodes with the RDNA2 tables and that `llvm-mc -mcpu=gfx1036`
gives the same instruction count with no warning. It also counts the
exports, the VINTRPs and the sample.

**9b, graphics queue** (`rdna2_gq.c`, `kenv hw.atrium_rdna2.gfx=1`). ME
pipe 0 queue 0 is mapped by the KIQ (MEC1 pipe 0 queue 0, named in
`RLC_CP_SCHEDULERS`) with `MAP_QUEUES` engine 4.
The MQD is built as `gfx_v10_0_gfx_mqd_init` builds it. Before the ME
starts, the RLC gets the clear-state buffer (`gfx10_csb.h`, generated
from Linux `clearstate_gfx10.h`, 949 dwords) in `RLC_CSIB_*`, and the CP
gets `CP_MAX_CONTEXT` 7 and `CP_DEVICE_ID` 1. The write pointer goes by
doorbell 0x116, Navi10's `GFX_RING0`, with `CP_RB_DOORBELL_RANGE_*` set
to it. The check sends the clear-state preamble as `gfx_v10_0_cp_gfx_start`
does, then `SET_BASE` CE, a `WRITE_DATA` and a `RELEASE_MEM` fence. Both
land within 1 ms, and the rptr reports 966. si-client-test 28/28 then runs
with the KIQ in place. When the HQD was programmed by registers instead,
it went active and took the doorbell, but the ME sat in a `PFP_SYNC_ME`
with the PFP busy and read nothing, so the queue is mapped through the
KIQ. Logs:
[docs/igpu-runs/igpu-20261224T210655Z](../igpu-runs/igpu-20261224T210655Z/).

**The graphics queue for clients.** The gfx queue is a kind of
`rdna2_hq` (`gfx`), in slot `RDNA2_HQ_GFX_SLOT` (32) past the 32 compute
slots, so it shares submit, fence, wait, report and stop with compute
queues. `rdna2_hq_create_gfx` maps the KIQ and the clear-state page
once, then maps ME pipe 0 queue 0 for one owner at a time (`gq_owner`).
A second client gets `EUSERS` after the 3 s wait below, not `EBUSY`:
`EBUSY` means a ban or a queue owing a GPU reset (`gq_bad`), which the
executor waits out for up to 70 s, while a held queue would not end in
that time, so the executor fails at once and says another client holds
the graphics queue. `gq_program` does the whole bring-up above and
waits for the CP to read the preamble before the queue is handed out.
Stop first lets the newest work land (1 s), else kills the VMID's waves
and lets the CP run on to its end (200 ms), and only then unmaps with
`UNMAP_QUEUES` preempt. If the ring stays stuck or the preempt fails, its
owner owes a GPU reset, for nothing else takes the queue off (below); an
inactive HQD does not say that the CP can run the next queue (next29,
27 Dec: the queue after a hung one lost its first job, 6 of 6). With this
stop another account's first job ran 2 to 3 ms after the close, 3 of 3
(igpu-20261227T122521Z-gfxclose); the stuck-ring path was not exercised. Reset after a hang or a fault kills the waves and waits up to 200 ms for
the newest submission's end-of-pipe fence, not for the read pointer: once the
work reads failed the client may reuse its memory, so its waves must be gone.
Then the queue stays mapped and what had not finished is a dead range. The
wait drops `hq_mtx`; `reset_sx`, held shared by every caller, keeps a GPU
reset and a detach out. A fault of this VMID still latched is cleared before
anything else runs on the ring (root sysctl `fault_left` counts any that
stay); another VMID's is left for the service task (`fault_other`). A known narrow window:
another VM's fault that latches between that read and the clear is wiped from
the status register. The client's
queue is lost either way and refuses new work. Without the fence a GPU reset
is owed (run
igpu-20261227T143511Z-gfxhang; before it every hung graphics queue the
hang check found cost one, since the reset unmap never worked).
`si_leftover gfxhang` checks it for a hang and a fault; its control is
inject 0x8. A queue that will not stop or reset sets `gq_bad`, and
`rdna2_recover_needed` then asks for a GPU reset. When the 9b check
passes at attach, the front end offers `ATRIUM_GPU_QUEUE_FAMILY_GFX` in
`QUERY_CAPS` and accepts it in queue create. On the iGPU the 9b check
passes on this path, and si-client-test stays 28/28. No client test makes
a gfx queue yet; the first triangle (9c) is that test. Log:
[docs/igpu-runs/igpu-20261224T212130Z](../igpu-runs/igpu-20261224T212130Z/).
**9c, first triangle** (si-client-test 22 and 23 on the RDNA2 module).
The GLSL `tri` and `tri_color` shaders, compiled for gfx1036, draw on a
client gfx queue with radv's GFX10.3 state (`tri10_build`): `CLEAR_STATE`,
the gfx10 preamble, an NGG passthrough VS (wave32, address in
`SPI_SHADER_PGM_LO_ES`, `RSRC*_GS`, user SGPRs from `USER_DATA_GS_0`),
varyings by `EXP PARAM`, a linear 64x64 8888 target. The client IB's
`INDIRECT_BUFFER` on the ME leaves VALID clear. Register addresses come
from Mesa's `gfx103.json` through `tests/gen_gfx103_regs.py`. Both
triangles are pixel-exact (solid, and interpolated within 3/255); the
statistics read IA verts 3, VS 3, prims 1, PS 640. si-client-test 32/32.
The first runs drew nothing: the GE counted one vertex fewer than the
draw asked for. The clear state leaves `GE_MULTI_PRIM_IB_RESET_EN` on
with restart index 0, so auto-index vertex 0 restarted the strip.
radv writes it 0 before every draw, and so does `tri10_build`. Found by
diffing against radv's own command stream for the same draw on gfx1036,
captured on the host with Mesa's amdgpu noop drm-shim
(`AMDGPU_GPU_ID=raphael_mendocino RADV_DEBUG=dumpibs`; Mesa 26.2.4 built
in `~/tools/mesa`, harness `~/tools/radv-tri/tri.c`). That capture is
the reference for the Vulkan backend's GFX10.3 draw state. `TRI10_FIX`
bits in the test switch on bring-up variants (radv's remaining draw
registers, readbacks, no draw) for the next difference hunt. Log:
[docs/igpu-runs/igpu-20261225T043010Z](../igpu-runs/igpu-20261225T043010Z/).

**Vulkan backend on the iGPU.** The native backend takes its target
from `QUERY_CAPS` (gfx1036 shaders and dispatches; render passes,
indirect dispatch, image and sampler descriptors refused by name on
gfx10). For it the front end now serves the BO fd's own ioctls
(`BO_MMAP_INFO`, `BO_QUERY`) and `mmap` of a BO fd: a device pager whose
faults hand out fake pages for the BO's system pages
(`rdna2_fe_bo_mmap`), each pager object holding a reference on the
pages so they outlive every mapping. `BO_ALLOC` takes `BO_VRAM` and
`BO_CPU_ACCESS` and gives system pages (device memory is system memory
on this APU); `BO_DCC` stays `EINVAL`. Its direct gate
(`rdna4-direct-gate` through an unconfined broker, `vkdirect.sh`)
passes W1-W5 on the iGPU: vector add, cross-submit, LDS reduction, UBO
matrices, a 10-SSBO table. W3 first summed garbage: `emit10` let a VALU
read an LDS load's result before `LGKMCNT` reached 0 (it waited only
before the next LDS op); it now tracks LDS destinations and waits on
any instruction that touches one. Logs:
[docs/igpu-runs/igpu-20261225T044255Z](../igpu-runs/igpu-20261225T044255Z/).

**Vulkan backend draws on the iGPU.** `rdna4-direct-gate` passes 6/6
on the iGPU, W6 the 8x8 vertex-colour triangle with its clear. The
render-pass builder (`atrium-rdna4-cmd/src/graphics.rs`) emits GFX10.3
state when `set_gfx10` is on (`graphics/gfx10.rs`, registers from
Mesa's `gfx103.json` by `tools/gen_regs10.py`): `CLEAR_STATE` and the
radv preamble, linear colour targets (no pitch register on GFX10: the
pitch is the width rounded up to 256 bytes), an NGG passthrough VS
(`ES_VGPR_COMP_CNT` 3, varyings by `EXP PARAM`, no rings) and a wave32
PS, the same state `tri10_build` drew pixel-exact with. The backend
sets it from the target, keeps colour images linear on GFX10.3 and
skips its prototype fast path (GFX12 only). Refused by name on
gfx1036 at the time: tiled, DCC or 4x targets, depth/stencil, indexed and indirect
draws, occlusion queries, FP16 colour exports, wave64 PS, scratch, VS
LDS, `gl_PrimitiveID`. W6 first cleared but drew nothing: its
pipeline blob came from a derived `Default`, whose colour-write-enable
mask is 0 (a decoded blob without the field gets all ones), so
`CB_TARGET_MASK` was 0; on the R9700 the fast path hid it.
`Tier2PipelineStateBlob::default()` now matches an empty decoded blob.
For bring-up, `RDNA4_DIRECT_DUMP=1` prints every IB and shader upload
to the worker's stderr (`DUMP ib|code <tag> <dwords>`). Logs:
[docs/igpu-runs/igpu-20261225T051000Z](../igpu-runs/igpu-20261225T051000Z/).

**Depth and indexed draws on the iGPU.** `rdna4-direct-gate` passes
7/7 on the iGPU. W7 draws a near green and then a far red triangle
over the whole target in one draw against a D32 depth target cleared
to 1.0 with a LESS test that writes; every pixel is green, so the
test ran (red would win without it) and the clear landed (the clear
colour would show otherwise). The depth target follows radv's gfx1036
stream (captured with `radv-tri-depth.c` under drm-shim, kept with the
logs): `DB_Z_INFO` Z_32_FLOAT with `SW_MODE` 24 (`SW_64KB_Z_X`, whose
64 KiB blocks have the footprint the backend already allocates for
GFX12's `SW_64KB_2D`), `ITERATE_FLUSH` and `ZRANGE_PRECISION`, no
HTILE, stencil off (`TILE_STENCIL_DISABLE`), `DB_RESERVED_REG_2`
`RESOURCE_LEVEL` 1. The backend clears it with a full-rect DMA fill,
which is layout-blind; a partial depth clear or a depth copy still
assumes the GFX12 swizzle and is wrong on gfx1036 until the image
paths learn `SW_64KB_Z_X`. Indexed draws need nothing new (same
packets and `VGT_INDEX_TYPE`). Still refused on gfx1036: stencil,
indirect draws, occlusion queries. Logs:
[docs/igpu-runs/igpu-20261225T052141Z](../igpu-runs/igpu-20261225T052141Z/).

**Textures, a sampled depth target and two colour targets on the
iGPU.** `rdna4-direct-gate` passes 10/10 on the iGPU. W8 samples an
8x8 RGBA8 texture, a different value in every texel, through a
combined image sampler at pixel centres and gets it back texel for
texel. W9 draws depth into a D32 target and samples it in a second
pass, the way Ludus reads its shadow map: 0.25 under the triangle, 1.0
elsewhere. W10 writes RGBA8 colour and an R32G32_UINT id at once, the
pair Ludus's main pass writes; every pixel of both is right. Image and
sampler descriptors for gfx1036 are in
`atrium-rdna4-cmd/src/descriptors/gfx10.rs`, from the `_gfx103` word
types in Mesa's `gfx10-rsrc.json` and `ac_build_gfx10_texture_descriptor`:
`FORMAT` is 9 bits at 28:20 from the `GFX10_FORMAT` table (it agrees
with GFX11's below 30 and is renumbered above), `RESOURCE_LEVEL` 1, a
linear pitch other than width rounded to 256 bytes goes in
`DEPTH`/`PITCH_MSB`, and a tiled depth image is `SW_64KB_Z_X`, the
swizzle the DB wrote. Sampler word 1 holds 4.8 LODs (at most 15.996)
and `PERF_MIP`; the other words are GFX12's. Refused by name on
gfx1036: image descriptors other than single-mip single-layer 2D (the
backend's multi-mip, array and BCn linear layouts use GFX12's 128-byte
rows, GFX10.3 derives 256-byte rows), tiled colour, MSAA, DCC, and
shader image loads and stores. Logs:
[docs/igpu-runs/igpu-20261225T053333Z](../igpu-runs/igpu-20261225T053333Z/).

**Ludus runs on the iGPU.** The Ludus yard (`ludus-yard` with
`ludus-worker`, 300 frames at 640x360, the still and pushed inputs)
renders through `atrium-vk-icd` and the direct backend on gfx1036:
both runs exit 0, the pushed ball ends at 2.1927 0.4999 0.0002, every
commit is shown (179 of 179) and the device bytes at the end equal
those at open. The frame is lit, shadowed and textured
(`ludus-pushed.png`). Steady frames take about 24-35 ms, almost all in
the draw (the first frame builds the pipelines); these are bring-up
numbers from an unconfined broker, not product timings. The gate's W10
now uses Ludus's own pair, R32G32B32A32_SFLOAT and R32G32_UINT. Two
driver changes were needed. A BO may now be up to 256 MiB, the
backend's largest image: a 4096x4096 D32 shadow map is 64 MiB plus the
64 KiB the backend adds to align it, which the old 64 MiB cap refused.
A new graphics-queue owner waits up to 3 s for the previous one to
stop before `EBUSY`, because Ludus probes the device from one process
and renders from the next while the first is still exiting. Two
clients drawing at once still cannot (there is one graphics queue;
the second gets `EUSERS`). The host now logs every refused checked mutation
(`refused op ...`), since the client sees only "initialization
failed". This run reached `atrium-vk-icd` through `vkshim.c`, a
bring-up `libvulkan.so.1` that forwards to the ICD; the Khronos-loader
run is phase 0's. Logs and frames:
[docs/igpu-runs/igpu-20261225T055200Z](../igpu-runs/igpu-20261225T055200Z/).

**Phase 0 through the Khronos loader on the iGPU.** With the Khronos
loader (Vulkan-Loader `vulkan-sdk-1.4.341.0`, the sha256 pinned in
`scripts/vaahana-amd64-dev/vulkan/build.sh`) and an `icd.json` naming
`libatrium_vk_icd.so`, the compute round trip, the solid triangle and the
smooth (vertex-colour) triangle each pass 3 runs out of 3 on gfx1036.
Every 8x8 RGBA8 readback matches the Mac reference sha256, and the Ludus
yard passes its still and pushed runs through the same loader. The
first try hung the GPU on the second smooth-triangle process; the driver
recovered each time with a mode-2 reset. The cause was the ISA disk
cache, which did not keep `Abi::gfx10`. A cached gfx10 vertex shader with
varyings came back with the RDNA4 user-SGPR layout (four
attribute-ring SGPRs that gfx10 does not have), so its descriptors were
loaded into the wrong SGPRs. The record now carries the flag (cache tag
`w39-v4`), and `gfx10_abi_survives_the_record` fails without the fix.
Logs: [docs/igpu-runs/igpu-20261225T062000Z](../igpu-runs/igpu-20261225T062000Z/)
(`phase0-before-fix.txt` is the hung run).

**Phase 1 capability audit on the iGPU.** The loader probe showed the
iGPU posing as the R9700. It reported backend `amd:0x1201` ("RDNA4
(GFX1201)") and offered everything the R9700 does: ray queries and
pipelines, 4x MSAA, BC formats, 16-bit and 8-bit shader arithmetic,
multiview, and depth/stencil formats. gfx1036 refuses all of these by
name today. The direct backend now reports `amd:0x1036`, "RDNA2
(GFX1036)" (the adapter reads `atrium-vk-icd (amd:4150)`), and
withholds those capabilities (`target::offered_caps`). Its profile
lists D16 and D32 only. A cached signed-fixture module can no longer
take the GFX12 retained path on gfx1036, because that path keys on the
R9700's identity. With these changes, phase 0 passes 3/3 again and Ludus
passes both runs (`phase1-probe.txt` in
[docs/igpu-runs/igpu-20261225T064500Z](../igpu-runs/igpu-20261225T064500Z/)).

The ICD still advertises 100 device extensions on gfx1036, and these
are not yet proven there: `VK_KHR_buffer_device_address`,
`VK_EXT_descriptor_indexing`, `VK_KHR_draw_indirect_count`,
`VK_EXT_shader_atomic_float{,2}`, `VK_KHR_push_descriptor` and
`VK_KHR_swapchain` (no display on the iGPU guest), timeline semaphores and
GPU queries. Known gaps that are refused by name rather than advertised
include stencil, mips and array layers, tiled or DCC colour, shader
scratch, wave64 PS, FP16 colour exports, `gl_PrimitiveID` in the PS,
image load/store, and indirect dispatch. Next is to run the existing
`atrium-vk-icd/examples/loader_graphics_*` set on the iGPU and withhold
whatever fails.

**The control node and minted clients.** Next to the client node, the
module makes `/dev/atrium-gpuNctl`, root 0600, and checks `PRIV_DRIVER`
on every call, so a ctl fd passed to an unprivileged process carries
nothing. It serves `CLIENT_OPEN`, which is also allowed without
`PRIV_DRIVER` to the uid that opened the node for writing, so a non-root
broker that owns the node (a devfs rule) can mint (ABI §4.1). Checked on the
iGPU (docs/igpu-runs/igpu-20261225T073458Z, `ctl2.sh`): with the old module
the owner `nobody` got `EPERM` on mint; with the new one it mints and still
gets `EPERM` on reset, a fd root opened and passed to uid 65533 mints
nothing, and a non-owner can't open the node. Gate 10/10 and Ludus both runs
on the new module. RDNA4 has the same rule (rs/ioctl.rs `may_mint`), built,
not run on the R9700.

**What one app may hold.** A minted fd goes to a jailed executor running an
app's work, so it is bounded (`fe/account.rs`): every BO page, queue, VM and
object made through it, or through a VM made through it, is charged to its
app's account and refunded when the object is freed (the charge outlives
the client fd). Every mint for one `jail_id` (> 0) shares one account
(`FEAT_ACCOUNT_PER_JAIL`), so the limits bound the app, not each
descriptor; `jail_id` 0 gets an account of its own. The first mint for a
jail sets its limits; a later one may only lower a field (each non-zero
field it asks takes the lower of the two); a jail's mints must name one
`owner_uid` (`EPERM`). The table holds 128 apps, 16 per `owner_uid`
(`ENOSPC` past either); an entry is freed once no mint is open on it and
nothing is charged, so a jail id handed out again starts clean (FreeBSD
hands jail ids out in increasing order, so a reuse within the minute a ban
lasts needs the id space to wrap). Over a limit the call fails `EDQUOT`.
With a zero quota the limits are 1 GiB of BO pages, 8 queues,
4 of the 15 VMIDs and 4096 objects. A broker may ask other limits in
`CLIENT_OPEN`'s quota: `system_bytes` + `vram_bytes` (one pool on the APU),
`max_queues` (at most 32), `max_vms` (at most 15) and `max_syncobjs`, which
here caps all objects (at most 65536). `va_bytes` and `max_inflight` are
refused with `EOPNOTSUPP`. `jail_id` is the app's jail; mints for one jail do
not yet share an account. The client node itself is not charged (only root
and the compositor's jail open it). Checked on the iGPU
(docs/igpu-runs/igpu-20261225T080932Z): on the old module one minted fd took
15 VMs and 15 queues (the 16th hung a queue slot and forced a reset) and 2
GiB of BOs; on the new one it stops at 4 VMs, 8 queues and 1 GiB with
`EDQUOT`, an asked quota (8 MiB, 2 queues, 1 VM, 6 objects) holds, a freed
BO is refunded, and asking 33 queues is refused. `tests/si_quota.c` is the
standalone form for a gate: on `ATRIUM_GPU_DEVICE_FD` it exits 0 only when
VMs, queues and 64 MiB BOs all stop at `EDQUOT`. Gate 10/10 and Ludus both
runs pass on the new module.

**A client IB is unprivileged.** The kernel writes the only
`INDIRECT_BUFFER` on the ring (`rdna2_pkt_ib`, opcode 0x3F): `VALID`, size
and VMID, never bit 31 (`PRIV`); the client gives only the IB's VA and size.
`tests/si_privreg.c` checks it on the GPU: a client IB writes
`SDMA0_PUB_DUMMY_REG0` (a dummy register, high 16 bits kept) by
`WRITE_DATA` to a register, then from a nested IB that sets `PRIV` itself.
The register is read through the root-only sysctl
`dev.atrium_gpu_amd_rdna2.N.priv_canary` (root's write shows a landed write
would be seen). On the iGPU, through the client node and a minted fd: both
IBs ran up to the write, the CP stopped there, the write never landed, and
the submission failed `EIO`. The CP stalls the queue, so each attempt
costs a GFX reset; a minted client's is charged to it (next paragraph),
so after its first it is refused (`EBUSY`) instead of running the
device into giving up. Resetting only the offending queue
(`PRIV_REG_INT`/`PRIV_INSTR_INT`) is not done: the stalled HQD will not
dequeue on gfx10.

**A reset an app causes is charged to it.** Some client work can only be
cleared by a GFX reset: on gfx10 a CP stalled on a privileged packet will
not dequeue (amdgpu resets the GPU there too), and a queue that will not
stop or reset marks its slot bad (`hq_mark_bad`). Each such queue records
its app's jail and person (`owner_uid`, from `CLIENT_OPEN` with
`CLIENT_OWNER_UID`). When every queue that stuck belongs to a minted client
(any number of them: the record has room for every queue slot, and a
culprit that did not fit would pause minted work at once) and nothing else
is wrong (no TLB or copy-engine wedge), the reset is charged
(`FEAT_RESET_CHARGED`): it does not count toward the three-a-minute rule
that gives the GPU up. Each culprit's jail and uid are banned for 60 s:
`QUEUE_CREATE`, `CLIENT_OPEN` and `QUEUE_SUBMIT` on the queues they already
have get `EBUSY`. After four charged resets in a minute, every minted
client waits a minute: no mint, queue or submission (`EBUSY`); the client
node is not held. There is no other way to start client work (no
doorbells or queue mappings are served), so submission is the gate. A
reset that involves a kernel or client-node queue, or has no one to blame,
counts as before.

**Killed hung queues** (on main since 2026-12-27, run `igpu-20261227T132838Z-killcharge`). A hung
queue whose waves can be killed needs no GPU reset, but the others wait 4 s
for the hang check or 1 s for a close, so a loop of it must cost something.
`rdna2_kill_note` counts each such kill, at a hang or a close, to the
account: the app's uid (each app has its own for each person), else the jail,
so a new client of the same app does not start at none. Three events a minute
(`RDNA2_KILL_FREE`) are free; the next bans the jail and the uid for 60 s, as
an owed reset does. Kills within 0.9 s (`RDNA2_KILL_EVENT`) of an event's
first are that event, so an app that exits with several busy queues is one or
two, while hung queues closed one after another count as time passes,
whenever they were made. There is no minting pause, since nobody else lost
work; before `gfx_share` goes on, a kill that drops other clients' work must
be charged at once, never free. The windows are in `sbinuptime`, which does
not wrap as `ticks` does. A kill that leaves a GPU reset owed is charged as the reset, not here.
Counters (root): `hang_kills`, `kill_charges`, `reset_charges`,
`charge_uid`; `gq_close` says how the last close with a kill went. Tests:
`si_leftover killcharge`, and `stuckclose`, which forces the stuck-ring path
(inject 0x1000000) and the failed preempt (0x2000000); 0x4000000 charges
nobody, the control for both.

Copy queues are tagged the same way. A copy-engine hang on a minted copy
queue's work (the hang check, or work left unfinished at close) is
charged when the engine resets: the app's jail and uid are banned and it
counts as one charged event. If the engine will not reset it is halted
and the GFX reset it needs is charged the same way, unless the client
node's copy work was the cause. Banned apps' copy queues, and all minted
ones during a pause, get `EBUSY` on submit. A charged event during a pause
extends it. With every ban entry live (128 of them), the oldest jail ban is
dropped before any uid ban.

What is left:
- Minted clients can cost the others at most four resets a minute, plus
  minted work already in flight when the pause began (at most one reset
  per minted queue with work pending), never the device.
- Each reset (about 290 ms) fails every app's work that had not landed,
  the compositor's included.
- A copy-engine reset likewise fails every app's copy work still on the
  engine.
- During a pause every minted app's drawing stops for up to a minute, and
  an attacker who can cause four resets can cause that pause.
- Jail ids are not given a generation: that holds while the kernel picks
  every jid ([app-jails-via-jaild.md](app-jails-via-jaild.md) §3.2).
- A queue that would not stop only because another queue wedged the CP is
  named a culprit too. A queue that has had no work submitted since the
  last GPU reset (the driver's own record, `ran_gen`, set at submit; never
  ring or fence state a client writes) can't have hung the CP: when a
  culprit that did run is among them, the idle ones are let off, so a
  hostile app can't get its neighbours banned. With no culprit that ran,
  every one is charged, never an uncounted-for anonymous reset.
- Left over: a neighbour that has run work since the last reset, and whose
  queue won't stop only because another queue wedged the CP, is still
  named a culprit and banned with the real one for the minute.
- A client's work counts as done only when the end-of-pipe fence after it
  lands: every graphics and compute submission is the client IB then a
  `RELEASE_MEM` with `CACHE_FLUSH_AND_INV_TS_EVENT`, event index 5
  (end of pipe, `rdna2_hq.c` `hq_put`, as in
  `gfx_v10_0_ring_emit_fence`), which waits for the IB's waves; the fence
  is in the kernel's GART writeback page, outside every client VM. A copy
  queue's IB is followed by an SDMA `FENCE` (`rdna2_sdma.c`), which the
  engine runs only after the IB's copies, in order. No path fences with
  `WRITE_DATA`.

Checked on the iGPU (`tests/si_contain.c`, logs in
`docs/igpu-runs/igpu-20261225T083035Z/`): 18/18 on the new module, which
the old one refuses (no `CLIENT_OWNER_UID`). Every queue is made before
the first reset. A uid ban stops another of that person's jails on its
existing queue while another person's runs; nine jails stalled at once are
all charged; after the fourth charged reset, existing queues of culprits
and of an innocent app get `EBUSY` (no fifth reset) and mints are refused,
while the client node runs work. The gate (10/10), Ludus (both runs),
`si_quota` and `si_privreg` on the client node pass on the same module.
With the copy queues covered (`docs/igpu-runs/igpu-20261225T085749Z/`):
19/19, case 6 the copy-engine hang charged to its jail and uid and the
same person's existing copy queue refused; gate, Ludus, `si_quota` and
`si_privreg` pass again. That run also showed the over-attribution above:
a queue just made, with no work yet, whose stop timed out during another
group's teardown was named beside the real culprit.
With idle queues let off (`docs/igpu-runs/igpu-20261225T091204Z/`): 24/24,
an idle neighbour runs work and may mint after the culprit's reset; a
culprit whose earlier fence retired is still charged; two jail-0 mints
get separate ban tags (logged as `jail 0 (ban tag -N)`) and share only
their uid's ban. Gate, Ludus, `si_quota`, `si_privreg` pass on it.
Case 8 (`igpu-20261225T092834Z`, 27/27): two fds minted for one jail and
uid; the second's hang gets the first's existing queue EBUSY on
`QUEUE_SUBMIT`, the only submit call (`rdna2_fe_q_submit`).

**The example sweep.** Every `atrium-vk-icd/examples/loader_*` (57, without
the RT gate, benches and traces) through the Khronos loader on the iGPU, one
broker (`exs.sh`, logs in igpu-20261225T073458Z/exs): 35 pass. Refused with
an error (9): mip or array images (array, cube, lod, mipmap), stencil,
pixel-shader depth export (fragdepth), `PrimitiveId` in a fragment shader,
16-bit ALU (half), 4x MSAA (msaa; already withheld, the example doesn't
check). Wrong output with no error (13) at first; after the fixes below
47 pass and 10 are refused (stencil_dynamic joins stencil), none draw
wrong (`docs/igpu-runs/igpu-20261225T092834Z/full-run.txt`; gate 10/10,
Ludus both runs). Two driver-stack bugs: the gfx10 builder set
`SPI_BARYC_CNTL.FRONT_FACE_ALL_BITS`, so the front-face VGPR was the
integer 1, a denormal to the compiler's `V_CMP_LT_F32 0 < f` (now 0, as
RADV); and the compiler handed FrontFacing's lane mask on as the I32 value
GIR gives it, so one front-facing lane made the wave front-facing (now
0/1 per lane; `atrium-rdna4-compiler/tests/graphics_ext.rs`). The rest
were the examples, written to the old software rasterizer: dynamic state
set but never declared dynamic (a bound pipeline overrides it), a "back
facing" triangle that is front-facing by Vulkan's area rule, points and
lines on pixel edges (the rasterizer's tie-break), a depth bias sized for
a UNORM target on D32_SFLOAT (r = 2^(e-23)), and shadow samplers on RGBA8
with the compare reversed or off. The hardware compares on one-channel
float textures (R32_SFLOAT); on RGBA8 every compare read 0.

Mips, arrays, cubes and storage images (`igpu-20261225T101038Z`, 53 of 59
pass, 6 refused, none wrong; gate 10/10, Ludus both runs). The gfx10
image descriptor (`descriptors/gfx10.rs`) takes 2D, 2D-array and cube
views with mip chains: `BASE_LEVEL`/`LAST_LEVEL`, `MAX_MIP`, `DEPTH` (last
layer) and `BASE_ARRAY`; the backend lays a linear chain out as addrlib's
`Gfx10Lib::HwlComputeSurfaceInfoLinear` (levels smallest first, every
level's rows padded to 256 bytes, the chain repeated per layer), and the
builder checks the image's bytes against that rule
(`gfx10_linear_chain_matches_the_descriptors_footprint`). Tiled stays
depth-only and single-level; a one-channel R32/R16 view of a tiled image
gets the depth swizzle (`SW_64KB_Z_X`), since on gfx1036 only depth is
tiled, which is how the D32 upload's retile kernel stores. The gfx1036
emitter encodes image loads, stores and atomics as MIMG with GFX10.3
names (`IMAGE_ATOMIC_ADD`, `_SMIN`, ...), GLC/DLC as for global memory
and GLC on returning atomics (`tests/gfx1036.rs`, LLVM agrees);
`loader_compute_storage_image` checks every texel of a load, a 2D-array
store and an atomic add (and passes on host RADV as its control). The
shadow examples sample D32_SFLOAT (a format with
`SAMPLED_IMAGE_DEPTH_COMPARISON`), and pass; their texture is a uniform
0.5; `loader_compute_depth_upload` checks the swizzle itself: a 200x136
D32 upload (four 64 KiB tiles), a different exact value per texel, reads
back 27200/27200 both by `texelFetch` and by copy (`igpu-20261225T101917Z`;
host RADV as its control). lod and mipmap had
`maxLod = 0`: Vulkan clamps every LOD to `[minLod, maxLod]`, so level 0 was
right, and the old software renderer, which ignored the clamp, had hidden
it (it now clamps; `loader_graphics_lod_clamp` keeps a `maxLod = 0` case).
Under load the SMU reports gfx at 2200 MHz, 100% busy (5 samples; 600 MHz
idle), so the timings below run at the top clock:
`rdna4_perf_parity_bench` medians W1 delta ~1238 us, W2 130-131 us
(~257 GFLOP/s), W5 2054-2075 us, W3 7813-7819 us (guest, 4 vCPUs).

Stencil (`igpu-20261225T102534Z`, 56 of 60 pass: 55 print PASS and `loader_smoke` exits 0 with no output): a D32_SFLOAT_S8_UINT
target's 8-bit stencil plane is bound as `STENCIL_8` with the depth
plane's `SW_64KB_Z_X` (only the DB touches it; clears are a DMA fill),
`DB_DEPTH_CONTROL`/`DB_STENCIL_CONTROL` take the faces' funcs and ops,
and GFX10.3's packed `DB_STENCILREFMASK`/`_BF` are rewritten whole from
the last reference, compare and write masks on every dynamic update.
Without a stencil plane the test is off (as Vulkan says), and D24S8 is
refused. `loader_graphics_stencil` and `_stencil_dynamic` tested stencil
with no stencil attachment; they now render into a D32S8 one and pass. A
stencil copy through an R8 view of the tiled plane is still refused.

`igpu-20261225T103426Z` (59 of 62 exit 0; `exs.sh` now counts by exit
status, so `loader_smoke` is in the total): `loader_graphics_stencil_faces`
checks front and back faces with different ops in one pipeline, a 0x0f
write mask over 0xff and depth_fail ZERO behind an occluder;
`loader_graphics_depth_bias_dynamic` sets the bias with
`vkCmdSetDepthBias` before binding a pipeline whose static constant is 0
(the host merges dynamic state, set before or after a bind, into the
pipeline state on every draw). Dynamic depth bias writes the PA_SU poly
offset registers, at the same addresses on GFX10.3, with D32's encoding
(-23 bits, float). gl_FragDepth exports MRTZ red (`SPI_SHADER_32_R`,
`Z_EXPORT_ENABLE`); a sample-mask export is still refused. Samplers:
infinite LOD bounds clamp to [0, 1000] (the GPU path to [0, 17]); a NaN
bound, or an empty clamped range, is refused at `OP_GPU_SAMPLER_CREATE`
with a validation error. Refused: fp16 (`half`), MSAA, PrimitiveId.

`igpu-20261225T104112Z` (60 of 63 exit 0): binding a pipeline re-sends
every state it does not declare dynamic (the ICD's
`emit_static_pipeline_dyn_state`), so a static reference wins over a
dynamic one set before it, and a dynamic pipeline keeps the value set
for it; `loader_graphics_stencil_rebind` checks that order on the GPU
and the ICD's `wave22` test checks the op stream. `DB_SHADER_CONTROL.Z_ORDER`
is `LATE_Z` on both generations when the pixel shader exports depth, or
writes memory (`spirv_writes_memory`) without `EarlyFragmentTests`.
`loader_graphics_fragdepth` now has the interpolated depth the other way
round from `gl_FragDepth` on each half, so it fails if either an early
test or the interpolated depth decides. The DB plane sizes match addrlib's
GFX10 64 KiB block (256x256 at 1 byte, 128x128 at 4), checked by a test.

`igpu-20261225T104719Z` (61 of 64 exit 0): `loader_graphics_fs_writes_memory`
counts fragments with an atomic in a pixel shader whose every fragment
then fails the depth test: 256 of 256 ran (LATE_Z), and 0 with
`EarlyFragmentTests`. `spirv_writes_memory` gives every result whose type
is a pointer that type's storage class (loads, phis, selects, bitcasts,
`ConvertUToPtr`), counts `CopyMemory`/`CopyMemorySized` as stores, and
answers true for a store through a pointer of no known class and for
SPIR-V that does not parse. A pipeline bind now also re-sends static
depth bounds and blend constants. The guest's ICD (`libatrium_vk_icd.so`)
must be linked without `Scrt1.o` (`cross-env.sh` adds it for binaries):
with it every instance creation fails `ERROR_INCOMPATIBLE_DRIVER`. Positive control
(`igpu-20261225T105248Z`, a scratch broker whose `z_order()` gave
EARLY_Z_THEN_LATE_Z to a memory-writing shader, not committed): the
example fails with the late-Z counter at 0 of 256; the committed broker
on the same boot gives 256. The parse runs under `catch_unwind` and
answers true on a panic. `DYN_STATE_BITS` in the ICD is the one list of
dynamic states a bind re-sends; the wave22 test fails for a row whose
static value is not sent and for an `EXT_DYN*` constant with no row.

**The control node** answers `QUERY_CAPS` (read-only) for its owner as well
as root, on both drivers, so the broker reads `FEATURES_V1` before it mints
(`ctlprobe`, `igpu-20261225T092834Z/ctl-caps-run.txt`: features 0x60 as root
and as the owning uid; a fd passed to another uid gets EPERM). The R9700
side is built, not run (that card drives the host's display). The
FrontFacing compiler fix changes R9700 code too (an I32 FrontFacing was
the wave's mask there as well): the next R9700 reference run must include
a front-facing shader (`loader_graphics_frontface`) and the control node's
`QUERY_CAPS` (`ctlprobe`), neither of which has run on that card. Since
then it also owes: `loader_graphics_lod`, `_mipmap` and `_lod_clamp`
(no record of them on the R9700), and the `LATE_Z` change of
`4492f3953` (GFX12's `DB_SHADER_CONTROL.Z_ORDER` too): `loader_graphics_fragdepth`
and a pixel shader that writes memory without early tests
(`loader_graphics_fs_writes_memory`). The answer is a minted device fd (a
`ClientFile`) that takes exactly the client node's calls. It counts as an
open object, so the module will not detach under it. This is what the
broker's `GpuCtl::client_open` hands a jailed executor as
`ATRIUM_GPU_DEVICE_FD`, and that executor needs no device node in its
jail. rdna2 keeps no per-jail quotas, scheduler weights, user-mode
queues or perf counters yet. A `CLIENT_OPEN` that asks for any of them
is refused with `EOPNOTSUPP`; the broker's defaults (zero quota, weight
100) pass. The node's other calls (reset, scheduling, quotas, leases,
eviction) answer `EOPNOTSUPP`. On the iGPU, the gate passed 10/10 and
Ludus passed both runs on minted fds, with no `client_open` failure in
the broker log, and an unprivileged user could not open the node
([docs/igpu-runs/igpu-20261225T070000Z](../igpu-runs/igpu-20261225T070000Z/)).

### Paired timings against RADV

`rdna4_perf_parity_bench --skip-rt`, 3 counted runs per arm after a
warm-up, gfx clock at 2200 MHz in both (`clk.txt`). Ours:
`docs/igpu-runs/igpu-20261225T101038Z` (the iGPU passed to the guest,
our kernel module and broker). RADV: `docs/igpu-runs/radv-20261225T112200Z`
(the iGPU on host amdgpu, Mesa 26.2.4, `RADV RAPHAEL_MENDOCINO`). GPU
medians:

| Workload | Ours | RADV | |
|---|---|---|---|
| W1 calibration, 1024 | 1685 µs | 1755 µs | ours 4% faster |
| W2 compute | 130.4 µs (257 GFLOPS) | 116.8 µs (287) | RADV 11% faster |
| W5 sustained compute | 2059 µs (261 GFLOPS) | 1826 µs (294) | RADV 12% faster |
| W3 graphics, 512x512, 1024 tris | 7813 µs | 1979 µs | RADV 3.9x faster |

All workloads pass in both arms. W3 is 1024 overlapping triangles (about
33 M pixels written, no depth, no blending): RADV writes about 17 Gpix/s,
we write about 4.2. The likely causes, not yet measured: no DCC or RB+
on our colour target, and our CB/DB setup per draw. That gap is the next
performance item; the compute gap is the compiler's (as on the R9700
before its parity work). Ours ran in a Vaahana guest with the iGPU passed through
(vfio-pci, KVM), RADV on the host: GPU timestamps exclude the submit
path, but the wall-clock columns are not comparable across the arms.

RADV's W3 split (`BENCH_W3_SIZE`/`BENCH_W3_TRIS`, 3 runs each,
`radv-20261225T112200Z/w3-split.txt`): time is linear in pixels written
and nothing else, about 17 Gpix/s (7.7 per clock at 2200 MHz) from 256²
to 2048² and from 256 to 16384 triangles; 16384 triangles at 64² take
559 µs, so per-triangle work is under 35 ns. `RADV_DEBUG=nodcc` changes
nothing (1980 µs), `nobinning` adds 8% (2136), both 2135-2228
(`w3-radv-debug.txt`): DCC and binning are not the gap. Where radv's
gfx1036 stream (the drm-shim capture, `~/tools/radv-tri/dumps/ib.clean`)
differs from ours for an RGBA8 UNORM target: the pixel shader exports
`SPI_SHADER_FP16_ABGR` (we export `32_ABGR`, twice the export bits),
`SX_PS_DOWNCONVERT` MRT0 `8_8_8_8` and `SX_BLEND_OPT_EPSILON` 6 (RB+;
ours 0 and 0). The capture's own target is linear, as ours is, so linear
colour is not shown to matter either.

Our split (`igpu-20261225T113155Z/w3-split.txt`, same 8 points): also
linear in pixels and nothing else, 4.3 Gpix/s (1.95 per clock), 3.95x
radv's time at every point, 64² with 16384 triangles included (2013 vs
559 µs). The gap is per pixel. Experiments (`igpu-20261225T113814Z`,
3 runs each at 512², 1024 triangles; scratch builds were not committed):

| Our state | W3 µs |
|---|---|
| as before: 32_ABGR export, linear colour | 7814 |
| FP16_ABGR export (EXP COMPR) + RB+ down-conversion, linear | 7829 |
| tiled colour (`COLOR_SW_MODE` 24, 25 or 27), 32_ABGR | 7750 |
| tiled + FP16 + RB+ | 3871 |
| tiled + FP16 + RB+ + `SX_MRTn_BLEND_OPT` blend-disabled | 2555 |
| the same + radv's `PA_SC_MODE_CNTL_1` | 2360-2560 |
| radv | 1979 (2136 without binning) |

Each half alone gains nothing: RB+ needs both a 16-bit export and a
tiled target, and with them the SX's blend bypass is worth another 1.5x.
What remains is about binning (radv's own `nobinning` costs 8%).
Primitive batch binning is on by default (branch `rdna2-binning`;
`ATRIUM_RDNA2_BINNING=0` turns it off): `PA_SC_BINNER_CNTL_0` 0x19fc00a0,
radv's word in its gfx1036 capture (binning allowed, 128x64 bins, one
context and one persistent state a bin, so no batch breaks on state
changes), and `PA_SC_BINNER_CNTL_1.MAX_ALLOC_COUNT` 84 with `MAX_PRIM_PER_BATCH` 1023.
The CNTL_1 word is Mesa's formula, not the capture (it is preamble state
the capture does not hold): `ac_gpu_info.c` gives 256 parameter-cache
lines for `CHIP_RAPHAEL_MENDOCINO` and `pbb_max_alloc_count` = lines / 3
= 85 on GFX10+, and `ac_cmdbuf.c` writes that less one below GFX11. radv's `radv_gfx10_compute_bin_size` gives 128x64 for
every single-sample target on gfx1036 (one RB: its tag budgets stay under
that floor), so the word does not depend on the attachments. A 4x pass would
take the disabled word (4x passes are refused on gfx1036 for now, and
radv's table picks smaller bins there, unchecked). Pixel shaders run wave64 where the compiler finds them straight-line and
free of wave-size-dependent ops (`is_wave64_safe`, the same test as GFX12),
with `ATRIUM_RDNA2_PS_WAVE64=1` (radv runs every gfx1036 pixel shader
wave64 by default; ours stays wave32 by default, see the timings below): `PS_W32_EN`
clear, `SPI_SHADER_PGM_RSRC1_PS.VGPRS` in granules of 4, `S_WQM_B64` on
entry, and the gfx10 `V_INTERP_P1/P2` inputs unchanged. Compute and vertex
shaders stay wave32. The executor logs its first eight wave64 pixel
shaders (`gfx1036 pixel shader ...: wave64`). Ludus's scene shader has
control flow, so it stays wave32. Timed in `igpu-20261226T085310Z-wave64`
(3 alternated runs an arm): W3 512² 2034 to 2022 µs (0.6%), 2048² 0.15%;
Ludus's shadow and scene passes 1079 to 1123 and 1369 to 1409 µs (ranges
overlap), frames identical. A pass with both wave sizes is exact
(`loader_graphics_mixed_waves`; the executor logs such passes). More Ludus
runs decide the default. A pipeline barrier
inside a pass (a subpass self-dependency) emits `BREAK_BATCH`,
`PS_PARTIAL_FLUSH` and an L0/L1 invalidate on gfx1036, so a draw that
reads what an earlier draw's pixel shader stored sees it in every bin
(`loader_graphics_pass_barrier`). When the barrier's source stages hold
the fragment tests or the colour output, the DB (and its HTILE lines) and
the CB are written back first (`DB_CACHE_FLUSH_AND_INV`,
`FLUSH_AND_INV_DB_META`, `CACHE_FLUSH_AND_INV_EVENT`) and the acquire is
`acquire_all`, as at the end of a pass; no example reads an attachment
inside its own pass yet (no input-attachment example exists). The
write-back is enough for every attachment gfx1036 has today, so nothing is
expanded or refused there: colour has no DCC or CMASK, and its clears (the
fast RB clear's triangle, the DMA fill, the rect fill) write real texels;
a depth image with HTILE is TC-compatible, and the only descriptor that can
read it is a sampled one carrying `COMPRESSION_EN` and the HTILE address
(the descriptor builder refuses any other use, and such an image has no
storage or transfer usage), so the texture unit reads compressed and
fast-cleared tiles as depth. That mid-pass depth read is argued, not
run: `htile_sample` proves only a read after the pass ends, and a
mid-pass sampled-depth case is to come with an example that can do it.
A broad barrier (`ALL_COMMANDS`,
`MEMORY_READ`) that reads no attachment only costs the extra write-back. Indirect
draws are refused on gfx1036, so no indirect argument can follow a
fragment store there; when they come, the in-pass acquire has to reach
the PFP. Before this the in-pass barrier emitted nothing on either
generation; GFX12 still emits nothing there, which needs its own change
and an R9700 run.
Committed now: FP16 colour exports on gfx1036 (`EXP COMPR`, two VGPRs of
`V_CVT_PKRTZ_F16_F32` pairs, EN 0xf; `ATRIUM_RDNA2_FP16_EXPORT=0` turns
them off), `FP16_ABGR`/`SX_PS_DOWNCONVERT`/`SX_BLEND_OPT_EPSILON` and
`SX_MRTn_BLEND_OPT` (`OPT_COMB_BLEND_DISABLED` for a target that does not
blend) as radv sets them. They change nothing measurable on linear
targets (7833 µs; sweep 61 of 64, gate 10/10,
`sweep-sx-opt.txt`) and wait on tiled colour targets, which need the
gfx10 swizzle in allocation, sampling and copies (and the D32 guard,
which assumes a tiled gfx10 image is depth, changed with it).

`V_CVT_PKRTZ_F16_F32` rounds toward zero, so an FP16 export to a 10-bit
UNORM target can land one LSB below a 32-bit export, as radv's does. RB+
is held to radeonsi's rules: `CB_COLOR_CONTROL.DISABLE_DUAL_QUAD` for
logic ops and dual-source blending (an `SRC1` factor), and
`SX_BLEND_OPT_CONTROL` COLOR/ALPHA_OPT_DISABLE for a write mask that
leaves out RGB or A (a one-channel format's channel counts as alpha):
`loader_graphics_write_mask` (R|A with and without blending, G only, every
pixel) passes, sweep 62 of 65 (`igpu-20261225T114935Z`). Alpha-to-coverage
had no path on either GPU (`DB_ALPHA_TO_MASK` stays 0) and was silently
ignored; the ICD now refuses a pipeline that enables it, by name, until
the MSAA work implements it. No example or Ludus shader uses it.

#### Tiled colour images on gfx1036

A colour image is tiled `SW_64KB_R_X` (the swizzle radv picks for gfx1036
render targets) when it is single-sample 2D (any number of mips and layers), above
64x64, a 4 or 8 bpp colour format, its usage is only transfer, sampled,
colour attachment or transient, and its client marked it
`ImageCreatePayload::USAGE_DEVICE_PRIVATE_BIT`. The ICD sets that bit only
for an optimal-tiling image that is not a swapchain image and whose memory
requirement it already sized for 64 KiB tiling (`tiled_colour_candidate`),
so a client that does not know the bit, a linear-tiling image and a
presented image all stay linear. Storage and input-attachment images stay
linear until they are checked tiled. Depth stays `SW_64KB_Z_X`.

Every layer of a tiled image is a whole mip chain, one after another
(`one_layer_bytes` is the chain, the image `array_layers` of them; addrlib
gives that slice and total on 1900 sizes with 2 to 2048 layers). The
swizzle XORs the slice index into the address (addrlib's
`ComputeSurfaceAddrFromCoord` for slice `s` differs from slice 0's plus
`s` slices for about half the texels), so a layer is never reached by
moving the address: each texel stays inside its own slice's bytes (a
uniform fill of one layer is a fill of those bytes), but every view of a
layer is the image's base with the layer named, as radv makes them.
`DirectTarget::layer_view` gives that for the copy, readback and clear
kernels and the blit (a 2D-array descriptor from `BASE_ARRAY` to the last
layer, read by the kernel's 2D access); a sampled view names its layers
the same way (a cube from any layer: `BASE_ARRAY` counts layers); a
colour target into layer `l` is the image's base with
`CB_COLOR*_VIEW.SLICE_START`/`SLICE_MAX` `l` and
`CB_COLOR*_ATTRIB3.MIP0_DEPTH` the last layer, as
`ac_init_gfx10_cb_surface` sets them (`SLICE_MAX` is that layer too: the
driver offers no geometry shaders or `shaderOutputLayer`, so no shader picks
another, and a multiview pass draws each view's layer apart). `ClearColorImage` of a layered tiled
image clears each subresource through its own view. A resolve into one is
refused (gfx1036 has no MSAA). Depth layers (`SW_64KB_Z_X`) stay separate
surfaces reached by moving the VA, which holds because nothing names a
depth slice (the DB draws slice 0 of the layer's address, the depth
descriptor refuses layers) and each layer is whole 64 KiB blocks (a debug
assertion at image create); layered depth views must move depth to named
layers too. `loader_tiled_layers_sample` samples every
layer and mip through 2D, 2D-array and cube views after an upload,
subresource clears and draws into a layer's mip; `loader_mip_render` draws
into mips of layer 2 of 3.

A tiled image's mips are laid out as addrlib does on gfx1036
(`aqueduct_gpu::tiling::gfx10_colour_mip_chain`, which the driver sizes the
memory by and the executor lays the image out by, checked against addrlib
on 2394 sizes): the largest mip last, each in whole 64 KiB blocks, and the
mips that fit half a block wide and a block high (at most 12 to the end)
together in one tail block at offset 0. Nothing in the driver or executor
addresses a level itself: every view of a mip (the copy, clear and
readback kernels, sampled views, the blit) is the image's address with
`BASE_LEVEL`/`LAST_LEVEL` and `MAX_MIP`, and a colour target into mip `m`
is the image's address with mip 0's extent, `CB_COLOR*_VIEW.MIP_LEVEL` `m`
and `CB_COLOR*_ATTRIB2.MAX_MIP`, as radv's `ac_init_gfx10_cb_surface` sets
them. A whole-layer fill is only for a one-mip image, and
`ClearColorImage` clears each mip of such an image through its own view.
The driver's memory requirement is the larger of the chain and the linear
levels, so the image fits whichever the executor picks. The chain function
takes only what was checked (4 and 8 bytes a texel, 1..4096 a side, up to
13 mips, 2762 sizes against addrlib); anything else stays linear. Every
gfx1036 pass sets the screen scissor to its extent (a mip's, for a pass
into one), so an app scissor or viewport larger than the level can't reach
the next mip of a chain (`loader_mip_render`'s wide cases check it).

The swizzle is chosen once, in `compute_image_footprint`, and kept on the
image (`ComputedImageFootprint::sw_mode`, `DirectTarget::sw_mode`). Every
descriptor of the image, including the R32/RG32 views the upload, readback
and copy kernels use, takes it from there (`SW_MODE_GFX10_64KB_R_X` in the
gfx10 descriptor builder; the GFX12 builder refuses that value), and the
colour target writes `CB_COLOR0_ATTRIB3.COLOR_SW_MODE` 27 (the host refuses
a tiled attachment allocated otherwise). `gfx10_tiled_swizzle_ok` refuses a
footprint whose swizzle does not fit its kind and generation, replacing the
old "tiled means depth" refusal. A tiled image cannot be shared
(`share_surface_token` refuses it by name), and gfx1036 colour images get no
DCC. `ATRIUM_RDNA2_TILED_COLOR=0` keeps every colour image linear, for A/B.
When colour DCC or CMASK lands on gfx1036, `FLUSH_AND_INV_CB_META` joins
the in-pass barrier's attachment write-back (see binning, below) and the
end of a pass, and a fast clear that lives only in that metadata has to be
expanded, or the read refused, before a later draw reads the image in the
same pass.

Checked on the iGPU (`igpu-20261225T140056Z`): `loader_graphics_tiled_colour`
uploads a distinct value into every texel of 300x200 R32_UINT and
R32G32_UINT images (6 and 12 64 KiB blocks, partial ones included) and
renders a distinct value into every pixel of another, then reads each back
by `texelFetch` and by copy: 60000/60000 and 120000/120000 exact in all
four ways, with the broker logging swizzle 27 for every such image (and 0
with the switch off). Sweep 64 of 67 (the same three refused), gate 10/10,
module `a09c7c6b`.

| 3 runs each, 2200 MHz | linear (`=0`) | tiled |
|---|---|---|
| W3, 512x512, 1024 tris, GPU µs | 7829 / 7829 / 7827 | 2300 / 2195 / 2236 |
| Ludus yard, still, frame µs (median) | 24302 / 24281 / 23838 | 24392 / 24754 / 24843 |
| Ludus yard, pushed, frame µs (median) | 23473 / 24191 / 23796 | 24495 / 24705 / 24789 |

W3 is 3.5x faster and within 13% of radv's 1979 µs. Ludus's yard at 640x360
does not move: its frame time is not the GPU's pixel rate. Its colour target
(R32G32_UINT, format 101) is tiled; its R32G32B32A32 target (16 bpp) and its
textures stay linear. Ludus frames differ from run to run by 13 to 266 of
230400 pixels within either arm, and by as many across arms, so tiling adds
no difference of its own.

What a client cannot get past (reviewed 2026-12-25): a view of an image must
have the image's element bytes and block shape (`DirectImageKind::
view_fits_image`, checked when the view is made and again when a descriptor
is built from it), so a larger element never addresses past the footprint
and a smaller one never misplaces texels in a tiled image; Vulkan's own
compatibility classes (R32_UINT as R32_SFLOAT, RG32 as RGBA16) still pass.
Present refuses a tiled image in the host on gfx1036 (the client sets the
private bit itself, so the ICD's rule binds nothing), as `share_surface_token`
does. On this backend an image never lives inside the client's
`VkDeviceMemory`: each image gets its own buffer object sized from the host's
own footprint plus 64 KiB for alignment, and the alias reuse at the same
(memory, offset) checks that size and alignment again. No buffer object is
mapped into a client: a client's mapped memory is its own copy, moved over
the socket on flush and invalidate. Host image copy is not offered, and no
CPU path writes a tiled colour image row by row (clears of a tiled image go
by DMA fill of the whole footprint or by the retile kernel).

`loader_graphics_tiled_colour` now covers R8, R16, R32, RG32 and RGBA32 UINT
(1, 2, 4, 8, 16 bytes) at 300x200, 65x65 and 513x65 (tiled for 4 and 8
bytes, the last two ending one texel into the next block) and 65x33 and
513x7 (linear by size), through upload, render, image copy, blit, clear,
`texelFetch` and copy back: every value exact in all seven readbacks of all
25 images (`igpu-20261225T141352Z`), gate 10/10. Render values are masked to
the channel width in the shader: an integer output the format cannot hold is
undefined in Vulkan, and the RB clamps it.

`vkCmdBlitImage` converts between any two formats Vulkan lets it join
(`direct_wave_a::blit_conversion`): one format byte for byte; any two
normalized or float colour formats through RGBA floats (sRGB encoded and
decoded, nearest or linear, scaled either way); any two integer formats of
one signedness through integers, saturating when narrowing. A pair Vulkan
forbids (integer with non-integer, signed with unsigned, depth or
block-compressed with another format) is refused. Before this the executor
refused every blit between pixel sizes ("Blit incompatible pixel bpp") while
`BLIT_SRC` and `BLIT_DST` were advertised for every colour format, so an app
blitting RGBA32F to RGBA8 sRGB lost its device; a nearest blit between two
formats of one size (RGBA8 to BGRA8) copied bytes and swapped channels. The
blit runs on the CPU in the executor (read the source, convert, write the
destination), as it did before for one format. `loader_graphics_blit_convert`
checks RGBA32F to sRGB8 (nearest 1:1 and linear 2:1), RGBA16F to UNORM8
(nearest 1:2), RGBA8 UINT to RGBA16 UINT, UNORM8 to RGBA32F, and RGBA8
200x200 to RGBA16F 100x100 linear, both tiled `SW_64KB_R_X` (a tiled image
is read through the GPU detile and written through the retile path, and
has one mip and one layer); `BLIT_TIME=1` also times a 1920x1080 RGBA32F
to sRGB8 blit.

Blits between float or normalized colour formats run on the GPU
(`direct_wave_a::build_blit_compute_spv`, one dispatch of 8x8 threads per
region and layer on the client's own compute queue): the source is read
with `texelFetch` (the hardware decodes its format, sRGB included) and
written to the destination as a storage image (the store converts). Nearest
and linear use the CPU path's coordinate rules, so both paths give the same
bytes. An sRGB destination is stored through its UNORM alias with the encode
in the shader, since image stores do not encode. The CPU path stays for
what the kernel does not take: integer formats, DCC, MSAA, 3D images,
destinations that are swizzled (BGRA) or snorm, a same-format snorm blit (a
raw -128 must stay -128), and every blit when `ATRIUM_GPU_BLIT=0`. On
gfx1036 a 1920x1080 RGBA32F to sRGB8 blit takes about 2.0 ms from submit to
idle on the GPU and about 212 ms on the CPU (3 runs each,
`igpu-20261225T170339Z`), and every case of `loader_graphics_blit_convert`,
tiled images included, reads back the same bytes on both paths.

The CPU blit is bounded per submit: `BLIT_TEXEL_BUDGET` = 2^30 texels,
counting every source texel read (a whole source slice per region and
layer) and each destination texel written, four times for a linear filter.
Past it the submit fails. Ordinary work is far below it: a 3840x2160 linear
blit counts 4 x 10^7, the whole mip chain of an 8192x8192 image built by
linear blits in one submit 1.8 x 10^8; one 16384x16384 linear 2:1
downscale counts 2^29. The destination buffer is taken with `try_reserve`,
so an allocation that fails is an error, not an abort. The blit runs in the
client's own executor process, under its jail's `memoryuse` (1 GiB) and
`pcpu` (100) limits from the executor bundle's `[resources]`
(`require_memory_limit`); it takes no lock shared with another client.

The Vulkan driver checks both rules while recording (`aqueduct_gpu::blit`,
shared with the executor): a pair Vulkan forbids, or a command buffer whose
blits pass the budget, records nothing more and `vkEndCommandBuffer`
answers `VK_ERROR_OUT_OF_HOST_MEMORY` (logged once by name); the device
stays usable and the command buffer can be begun again. The budget is per
command buffer, as the executor's is per frame: the driver sends each
command buffer of a `vkQueueSubmit` (and each resubmission) as its own
frame, and a secondary's blits are added to the primary that executes it.
The executor keeps
both checks as the backstop for a client that skips the driver. Any submit
the executor refuses is answered `VK_ERROR_DEVICE_LOST` by the driver,
which Vulkan makes final, so the session then refuses every later submit
of that client too ("device lost: an earlier submit was refused";
`session::tests::a_refused_submit_loses_the_device_for_every_later_submit`).
Depth + stencil formats no longer
advertise `BLIT_SRC`/`BLIT_DST` (Vulkan requires neither): the blit has no
aspect and carries the depth plane only.

Six other executor refusals could be reached by work Vulkan allows (or by
invalid work the driver can catch), and each lost the device. Each is now
refused where the app can see it, or no longer refused:

- A pipeline whose `rasterizationSamples` the device does not offer (only
  4x, only with `CAPS_MSAA_4X`) fails `vkCreateGraphicsPipelines`, not the
  submit that draws with it in a single-sample pass.
- `vkCmdCopyImage` with a multisampled image runs when it copies the whole
  of one 4x image to another alike (format, size, usage, one mip and
  layer): the executor copies the footprint byte for byte
  (`msaa_whole_copy`). Any other multisampled copy fails the command buffer
  while recording (`msaa_copy_recordable`). Buffer copies with a
  multisampled image are invalid in Vulkan and stay refused. Only colour
  images qualify (a depth image's stencil plane is stored apart), and no
  FMASK or CMASK is ever allocated, so the footprint is the whole image.
  **Known conformance gap:** Vulkan allows a copy of part of a
  multisampled image, and the driver refuses it. The fix is a copy kernel
  that works sample by sample.
- No stencil format offers mips (`max_mip_levels` 1 for D16S8, D24S8, D32S8
  and S8), since the executor copies stencil at mip 0 only.
- `vkCmdSetPrimitiveTopology` with an adjacency or patch list (they need
  geometry or tessellation shaders, which are not offered) fails the
  command buffer while recording; pipelines with them already failed
  creation.
- Blend constants and depth bias have no range in Vulkan: a NaN reaches the
  register as 0 and an infinity as the largest finite float of its sign
  (`finite_reg`), dynamic and pipeline state alike. Depth bounds must lie in
  [0, 1]: a non-finite `vkCmdSetDepthBounds` fails the command buffer.
- A tiled or DCC single-sample image always has a plane format the host
  upload and readback know (colour tiles only at 4 and 8 bytes a pixel,
  every depth format is listed), so their "format unsupported" refusals
  are not reachable from a valid app; the multisampled ones are reached
  only by the copies above, which are now refused while recording.

Each recording refusal answers `VK_ERROR_OUT_OF_HOST_MEMORY` from
`vkEndCommandBuffer`, as the blit's do (test in
`wave5_security_regressions_bounds_leak_rollback_pnext_and_caps`).

#### Pages are mapped NC: the depth test was non-deterministic under UC

Redraws of one still Ludus snapshot differed on gfx1036 by 13 to 276 of
230400 pixels, and not on radv. The pixels were inside one object where two
of its surfaces lie about 0.2 m apart (never on triangle, tile or block
edges); the farther surface won at random. Every switch of ours left it
(linear colour, FP32 export, fast clear, deferred flush, the fast draw path,
vertex reuse, a full idle between passes, the shadow map kept), and the
build before tiled colour (`769081f`) had it too. Only `LATE_Z` nearly hid
it, at a 21% cost in the scene pass. `loader_graphics_depth_order` shows it
without Ludus: up to 2000 rectangles at distinct depths in one draw, depth
test `GREATER`, the id of each into R32_UINT, every run compared with the
CPU's answer and with the first run.

The cause was the leaf PTEs' MTYPE. They were UC; amdgpu maps GTT and APU
memory NC by default (`gmc_v10_0_get_vm_pte`). With NC GL2 caches the pages
and the CP's acquire and release around each submission invalidate and
write back, as for every other client of the pages. Over two alternating
rounds of each (`igpu-20261225T144642Z`, `mtype-uc-vs-nc.txt`):

| | UC | NC |
| --- | --- | --- |
| `loader_graphics_depth_order`, 4 sizes x 32 runs | 127 of 128 runs wrong | 128 of 128 exact |
| Ludus redraws of v50 and v100 (sun, map kept, no sun; 3 each) | all 36 differ | all 36 identical |
| Ludus scene pass, GPU | 1.55 / 1.61 ms | 1.44 / 1.43 ms |
| Ludus shadow pass, GPU | 4.35 ms | 4.35 ms |
| W3, GPU median of 3 | 2071 / 2065 µs | 1972 / 1968 µs |

The `loader_*` sweep is 65 of 68 under NC (the three refused features), and
the module's own checks pass on it (si_client_test 32/32, stage 7 SDMA,
si_contain, cycle, power) with the gate 10/10 (`kmod-checks-nc.txt`). Why
UC loses depth writes is not known: the DB's reads and writes of the same
lines bypass GL2 under UC, and something in that path reorders them. NC is
what amdgpu and radv run with, so nothing chases it further.
`loader_graphics_depth_order` stays in the sweep as the check that repeated
draws of a still scene match bit for bit.

#### Cache upkeep under NC

GL2 is physically tagged and shared by every VMID, so under NC a client's
lines can outlive its queue, and a page's next owner can read them or have
them written back over its own data. The kernel keeps clients apart:

- Every client IB is preceded by a kernel `ACQUIRE_MEM` that invalidates and
  writes back GL2 and the caches above it, so host writes are seen.
- A BO a GPU VM has mapped goes back to the system only after a GL2
  write-back and invalidate on the KIQ that started after its last unmap
  and TLB flush (`fe_gl2_sync`). Concurrent frees share one flush, a VM's
  deferred pages are freed as one batch, and the wait is asleep with no
  lock held across it.
- A free never waits for a GPU reset. When no flush can run (a reset is in
  progress) or one times out on a live KIQ (which asks for a reset, charged
  to no one), the BO is parked. Parked BOs are freed after the next good
  flush, which `fe_task` runs after every recovery and every 100 ms. A
  successful recovery counts as a flush only after its own KIQ flush once
  the queues are back (`gpu_resets_ok`). That a GFX reset drops GL2 is not
  assumed. A recovery that fails turns off bus mastering before the device
  is marked dead, and only then are parked pages freed. While 65536 pages
  are parked, new BOs are refused.
- After a VM's page tables go back to the pool, one more flush runs after
  `vm_sx` is dropped. This is a precaution: a stale PTE line can only name
  a page whose BO is still waiting on its own flush. If it fails, it is
  only logged.
- Copy queues: the SDMA `GCR_REQ` layout (PAYLOAD2 with `BASE_VA_47_32` in
  15:0 and `GCR_CONTROL_15_0` in 31:16) is **unverified** against
  `sdma_v5_2_pkt_open.h`. `FEAT_CACHE_ISOLATED` is withheld while copy
  queues are offered. It stays unverified until a copy-queue case fails
  under `inject=0x40` and passes without it.
- `kenv hw.atrium_rdna2.inject=0x40` (`RDNA2_INJECT_NO_CACHE`, set at boot,
  root-only) drops all of this and withholds `FEAT_CACHE_ISOLATED`. It is
  the negative control for `tests/si_cache.c`.
- `kenv hw.atrium_rdna2.inject=0x80` (`RDNA2_INJECT_VM_UC`, read at attach,
  root-only) maps every client page MTYPE UC instead of NC, so GL2 keeps
  none of them. It is a diagnostic, to tell a stale GL2 line from other
  faults. UC made the depth test non-deterministic on gfx1036, so depth
  results under it say nothing.

`FEAT_CACHE_ISOLATED` means that the kernel does amdgpu's cache upkeep
(the per-IB acquire, a write-back and invalidate before freed pages are
reused). It does not mean a stale line has been shown to reach a client
on this chip without that upkeep. No negative control has failed yet: with
`inject=0x40` (and on `e0d212cb`, which has no upkeep) checks 1, 2 and 4
still pass, so the checks show the upkeep breaks nothing, not that it is
needed. The SDMA `GCR_REQ` layout is matched only to the reviewer's memory
of the header, not to the header itself.

Built and run on gfx1036 as module `0166eaea`
([igpu-20261225T151217Z](../igpu-runs/igpu-20261225T151217Z/cache-checks.txt)).
That run found the KIQ was made only along with the graphics queue, so
compute-only clients had no flushes; the KIQ is now made with the first
client queue (`rdna2_hq_kiq_ensure`). si_client_test 28/28 (22 and 23
skipped: no `gfx=1`), the gate 10/10 and the sweep 65/68 pass, and old
against new shows no cost (depth order and Ludus redraws exact on both,
W3 and the Ludus passes within noise).

`si_cache` checks five things:

1. Host writes reach the shader.
2. Freed pages read zero to their next owner.
3. The feature bit is reported.
4. A killed queue's dirty lines never reach the next owner.
5. A client killed during a reset leaves the GPU up for the others, with
   nothing left parked.

Under `inject=0x40`, checks 1 to 4 must fail. They do not (see above).

`gl2_selftest` (`rdna2_gl2test.c`, only in a `RDNA2_SELFTEST=yes` build,
never shipped) moves one page between two VMs inside the kernel, without
the page allocator. A reads P and is stopped before its fence by a queue
reset (stale-clean), or fills P and is stopped the same way (dirty); B then
reads P, with the GL2C request and miss counters around its first read.
The run is held under `reset_sx` shared with GFX on, one at a time, and
refused if a GPU reset happened during it. Every fence writes GL2 back and
invalidates it (`RELEASE_MEM_GCR`, as amdgpu's), so a case that lets A's
IB finish cannot fail; the first version had that flaw.

On gfx1036 (this firmware), a compute submission that ends at its fence,
or is stopped by a queue reset, was seen to leave no line of its pages in
GL2 (gl2_selftest, 3 runs per arm). The kernel's cache upkeep remains
required, not optional: it is what isolates a page freed while its owner's
other work still runs, copy-queue work, and host writes between
submissions, none of which that observation covers.
([igpu-20261225T162003Z](../igpu-runs/igpu-20261225T162003Z/README.md):
B read 0/64 and every one of its GL2 requests missed on both arms; the CPU
saw none of A's dirty fill before the queue reset and all of it after.)
The next case, the real negative control: A keeps an IB running on a
second queue that holds lines of P while P is freed and given to B.


#### Memory types and reading back (2026-12-25)

- **What backs memory.** Every gfx1036 BO is system pages (`rdna2_fe.c`,
  one contigmalloc page each), whatever its flags say. The CPU maps them
  write-back, since the pager takes each page's own memattr. The GPU maps
  them `SYSTEM | SNOOPED`, MTYPE NC. For the CPU to see a GPU write, GL2's
  NC lines must be written back. The end-of-IB release does that, and
  `submit_ib` waits on the fence.
- **Types.** The ICD shows the RDNA4 layout, and on gfx1036 Types 0 and 2
  are also `HOST_CACHED`. An app's mapping is still the ICD's private copy:
  `vkInvalidateMappedMemoryRanges` (`pull_mapped_ranges`) reads the range
  from the host over the socket, copies it into that copy and hashes it.
  So the flag helps an app pick the type to read back from, but reading
  still costs a round trip and two copies.
- **Measuring it.** `ATRIUM_VK_PULL_PROF=1` (off by default) prints one
  `pull-prof` line per pull. It has the time of the plan, the buffer reads,
  each step of an image pull, the store into the private copy and the hash.
  The broker with the same switch prints `host-read-prof` for each read,
  so the socket's share is the read's time minus the host's.

#### HTILE for depth images (2026-12-25, on by default; `ATRIUM_RDNA2_HTILE=0` turns it off)

A depth image may get a TC-compatible HTILE, the layout radv uses on gfx1036.
That lets a fast clear write 8 KiB per 512x256 pixels instead of every texel,
and lets the DB keep tiles compressed. Ludus's 4096² shadow map is cleared in
full every frame. It is on by default on gfx1036, after the reviewer's gate:
the example sweep off and on in one boot, and Ludus's jailed gate, on the
branch that turns it on. Each executor writes one stderr line per HTILE it
allocates (`htile: depth image WxH format, N bytes`), up to 16 per client,
then one line saying the rest go unreported.

- **Which images.** gfx1036 only, and only when the driver reports
  `FEAT_CACHE_ISOLATED`: the host writes HTILE words through its mapping,
  which the GPU sees only because the kernel invalidates GL2 before every
  client IB. D32 or D16 without stencil, at least 8x8 pixels as radv, with
  one sample, one mip and one layer, `SW_64KB_Z_X`, and no DCC. Usage must be depth
  attachment, plus at most sampled, transient and input attachment, so no
  transfer, storage or host access ever reads or writes the texels behind
  the DB's back. That mask also leaves out
  `ATTACHMENT_FEEDBACK_LOOP_BIT_EXT` (0x80000; the ICD sends the full
  usage word), as radv does: a draw that samples the depth it is writing
  races inside the draw, which no barrier can fix. The ICD offers
  `VK_EXT_attachment_feedback_loop_layout`, so the mask must keep leaving
  that bit out.
- **Where it lives.** The HTILE is in its own BO (`DirectTarget::htile`), so
  an image aliasing the memory can only leave it stale, which Vulkan already
  calls undefined. It starts with every word expanded (`0xfffc000f`), so the
  texels hold the depth.
- **Registers.** `atrium-rdna4-cmd` `graphics/gfx10.rs` writes them, checked
  against radv's dump of a 4096² D32 shadow map: `DB_Z_INFO`
  (`DECOMPRESS_ON_N_ZPLANES` 5, `TILE_SURFACE_ENABLE`, `ZRANGE_PRECISION` 0
  only after a fast clear to 0.0), `DB_HTILE_SURFACE` (`FULL_CACHE`,
  `PIPE_ALIGNED`), `DB_HTILE_DATA_BASE` and `_HI`, `DB_DEPTH_CLEAR`, and
  `DB_RENDER_CONTROL.STENCIL_COMPRESS_DISABLE`. `FLUSH_AND_INV_DB_META` is
  sent before the pass and with the DB flush after it.
- **Sampling.** A sampled view's descriptor gets `COMPRESSION_EN`,
  `META_PIPE_ALIGNED` and the HTILE address (`gfx10_set_htile_meta`, the same
  words as radv's descriptor). A storage view of such an image is refused.
- **Size.** `gfx10_htile_bytes` is 8 KiB per started 512x256 pixels, at
  8 KiB alignment. It matches radv's (addrlib's pipe-aligned Gfx10 HTILE)
  size at 22 sizes, including ones that end mid-block (65x33, 1921x1081,
  2049x1023), thin ones (4096x1, 1x4096) and 8x8. The test lists them.
- **Clears.** A whole-image clear to 0.0 or 1.0 fills the HTILE with the
  clear word and leaves the texels alone. Any other whole-image value fills
  the texels and expands the HTILE. The fill (`RenderPassBuilder::htile_fill`)
  first has the DB write back and drop its metadata lines, after a
  `PS_PARTIAL_FLUSH`. Its `DMA_DATA` has `CP_SYNC`, `acquire_all` follows,
  and the pass begins with another `FLUSH_AND_INV_DB_META`.
  A whole-image `vkCmdClearAttachments` does the same on the host after the
  work before it has landed.
- **Part clears.** A load-op clear of a part render area, or a
  `vkCmdClearAttachments` rect, goes through the DB, as radv does. Tiles at
  the rect's edge may hold compressed data a fill can't see. The executor
  (`htile_db_clear`) submits a depth-only pass at once: the fast-clear
  triangle with the test `ALWAYS`, writes on and the scissor on the rect.
  At a load-op clear the pass's builder is submitted first, so the clear
  can't overtake what it holds. By today's paths it never holds client
  compute there: compute is merged into a pass's builder only in
  `ensure_rp_builder_ready`, only for a fast clear, no clear, or pre-clears
  already applied, and that same call applies the pre-clears at once
  (`pre_clears_applied` is set before any clear is emitted). A part clear
  isn't fast, so open compute is submitted on its own before the builder
  exists. This rests on one fact a later change could break: a fast RB
  clear needs a full render area and a depth image the size of the pass
  (`can_use_fast_rb_clear`), so when compute is merged ahead for one, the
  clear rect is always the whole image and no part clear follows. The
  submit stays as a guard for a later path that merges first.
- **Whole-image fills.** A load-op clear fills the whole image (a DMA fill,
  or an HTILE fill) only when the rect covers the pass's extent *and* the
  image is that size with one mip (or the fill is one layer's mip 0). An
  attachment may be larger than the pass, so otherwise the clear goes to the
  rect fill, or to `htile_db_clear` with HTILE; colour, depth and stencil
  alike. Before this a 512² pass's clear on a 1024² image wiped the whole
  image. The ninth `htile_sample` case (a smaller framebuffer's whole area
  cleared) checks it. A `vkCmdClearAttachments` has
  submitted its pass already. With nothing unsubmitted holding a fast-clear
  push slot, the clear starts at slot 0 and leaves the count at 0 after its
  wait. A frame may make any number of them. The slot writer's refusal at
  capacity stays only as a backstop.
  `DepthHtile::decompress` (`DB_RENDER_CONTROL.DEPTH_COMPRESS_DISABLE`, radv's
  expand) is in the builder for a reader that doesn't know HTILE, but no
  eligible image has one.
- **To shader reads.** The end of a pass with HTILE flushes the DB, then
  `FLUSH_AND_INV_DB_META`, then `CACHE_FLUSH_AND_INV` and `acquire_all`
  (GL0, GL1 and GL2 invalidated), and the next IB starts with the kernel's
  acquire. Input attachments get their descriptors from the same lookup as
  sampled images, HTILE included.
- **Lifetime.** Every submit waits on its own fence, so when an image is
  destroyed no submit still uses its HTILE BO, which goes with it.
- **Accepted.** A GPU reset in the middle of a pass can leave the texels and
  the HTILE out of step. The result is wrong depth in that client's own image
  only, and the next clear rights it.
- **Check.** `loader_graphics_htile_sample` clears a 1000x600 D32 image
  (whose size is not a multiple of the metablock), draws 200 rectangles at
  distinct depths and samples every pixel as bits. It has eight cases: fast
  clears to 1.0 and 0.0, a clear to 0.5, a whole-image
  `vkCmdClearAttachments`, a `vkCmdClearAttachments` rect after half the
  rectangles, a second pass with a part render area, and the same with a
  dispatch recorded just before it that reads the whole image and must see it
  before the clear. On RADV (the R9700) every case is exact, with hashes
  `ca2ff2593315b764`, `bc411d71f551daa2`, `96a6f076bfba3013`,
  `bc411d71f551daa2`, `d7169d33a7ed4755`, `aeabbd2f60431a79`,
  `aeabbd2f60431a79` and, for 300 small `vkCmdClearAttachments` rects in one
  pass (more than the 256 push slots), `833eb34bbbb2ffca`. The iGPU run has to give the same hashes with the
  switch off and on, and `loader_graphics_depth_order` has to stay exact.
  On gfx1036 (2026-12-25, `docs/igpu-runs/igpu-20261225T191147Z-htile`) six
  of the eight were exact with the switch off and on. The two part-render-area
  cases were wrong in the same way off and on, and on the executor before
  HTILE too: a pass with no colour target took its extent from the render
  area's size and dropped its offset, so a clear clipped to that extent
  stopped short of the area's far edge. The extent of such a pass now holds
  the whole area, offset included (`extent_without_color`), which the RDNA4
  path shares. On the rerun (`docs/igpu-runs/igpu-20261225T194346Z-verify`)
  all eight are exact with the switch off and on, with the hashes above.
  Case 7's control (this build without the pre-clear submit) passes too, as
  the paragraph on part clears explains: case 7 doesn't prove the submit, and
  stays marked so until a control reaches the merged-compute case and fails
  without it.
- **Fresh images.** The HTILE BO is the executor's own, never a slab, never
  client memory and never exportable. The kernel hands out zeroed pages, and
  `alloc_htile` writes the expanded word into every HTILE word before the
  image is first used, so a new image never inherits another image's or
  client's metadata.
- **The switch.** `ATRIUM_RDNA2_HTILE=0` turns HTILE off, for bisecting a
  depth fault. A jailed executor gets no environment from the broker, so
  the switch doesn't reach it there; if bisecting a shipped system needs
  that, it can become a broker option.

### Vertex reuse (2026-12-26)

With `VGT_REUSE_OFF` 0, gfx1036 indexed draws of a mesh with shared
corners lose instances: some instances are drawn with another instance's
attributes. The first case found was Ludus's crate, 8 corners and 36
UINT32 indices drawn 10,000 times. It loses 1 to 57 of them a draw, mostly
in runs of three, in places that move from run to run (run
`igpu-20261226T123316Z-cube`).

- The rows the GPU copies in the same submit match the host's, so the row
  data reaches the GPU intact.
- The loss is not depth, HTILE, HiZ, early Z, binning, tiling, the GL2
  cache, direct map or FP16 exports: the example and Ludus fail with each
  of those off (runs `-rows`, `-htile`).
- Quads (4 shared corners), single triangles and 24-vertex meshes without
  shared corners do not show it.
- `VGT_REUSE_OFF` 1 fixes it, and so does `GE_CNTL.BREAK_WAVE_AT_EOI` for
  the cube example. Ludus's 10,000-crate test needs reuse off.
- One draw per instance still loses pixels with reuse on, so reuse also
  misleads across draws, not only across instances.

radv runs gfx1036 NGG with reuse on. Our GE_CNTL, VGT_GS_ONCHIP_CNTL,
GE_MAX_OUTPUT_PER_SUBGROUP, PA_CL_NGG_CNTL and the shader's count handling
match radv and ACO:

- GS_ALLOC_REQ comes from wave 0 with gs_tg_info's totals;
- the export guards come from merged_wave_info bits 7:0 and 15:8;
- the primitive is exported from v0 unchanged.

Run `igpu-20261226T125047Z-reuse` tried the two settings where we differ
from radv. Neither fixes reuse:

- `PRIMGEN_PASSTHRU_NO_MSG` with no GS_ALLOC_REQ (radv's way on Navi23
  and later);
- `VGT_VERTEX_REUSE_BLOCK_CNTL` at 0, at 30, or unwritten after
  CLEAR_STATE. We write 14; radv leaves it at the clear-state value on
  gfx10. We keep writing 14.

The same run found:

- one instance of a 33x33 grid (1,089 shared corners, 2,048 triangles) is
  right with reuse on, so the fault is not count handling;
- with reuse on, one draw per instance is still wrong. Reuse goes wrong
  when the instance changes and the index does not, between instances in a
  draw or between draws.

So the RDNA2 command builder sets `VGT_REUSE_OFF` 1 for every pipeline.
It costs about 1% on the grid, where reuse can help: medians of 325.2 to
325.4 µs with reuse off, 321.9 to 324.0 with it on. With it off, Ludus's
probe matches llvmpipe and Ludus's batch tests pass.

Open: why reuse is wrong here, which no radv setting explains. The
reviewer's guess is that reuse keys on the index and the GE's own
instance id, and carries across a draw boundary or an instance step the GE
does not see. Two arms for a later run, both with reuse on:

1. `EVENT_WRITE VGT_FLUSH` between draws. If one draw per instance then
   passes, reuse carries across draws.
2. instanceCount = first + count, with the shader skipping instances
   below first. If multi-instance draws then pass, the GE does not see
   the instance step.

`loader_graphics_instance_rows` with `INSTANCE_ROWS_LUDUS=1` is the test.
It includes the grid pass, and `INSTANCE_ROWS_TIME=n` prints GPU times.

#### A discard with nothing to export (2026-12-27)

A depth-only pass whose pixel shader discards (Ludus's `cut.frag`) had
`SPI_SHADER_COL_FORMAT` 0, so no export memory. radv
(`radv_needs_null_export_workaround`) says the hardware then ignores EXEC,
and kill does not work. Such a draw now gets 32_R there and in
`SX_PS_DOWNCONVERT`, over a COLOR_32 FLOAT MRT0, with `CB_SHADER_MASK` 0
and the CB off, and the shader ends in a NULL export carrying the valid
mask, as radv's. GFX12 already did this. The missing export was the cause of Ludus's
failing cut-out shadow tests: in igpu-20261227T085544Z-bootnext all 34
reference tests pass with it on, and with it off the three cut-out ones fail
in 3 of 3 runs, two with igpu-42's own counts. With it off the discard does
nothing at all: the fixture's 8-pixel squares, whole waves discarded, are
written too, not only the mixed waves of the checkerboard. Ludus's software run with a shadow
shader that never discards fails the same two tests by almost the same
counts (17,222 and 14,151 pixels against 17,233 and 14,088), nearly all too
dark. `loader_graphics_depth_discard` checks it alone: a checkerboard, 8-pixel
squares and everything discarded in a depth-only pass.

#### Diagnostic switches (gfx1036 executor)

All off by default. Each one is an environment variable of the unjailed
executor.

| Switch | Effect |
|---|---|
| `ATRIUM_RDNA2_REUSE_ON=1` | Vertex reuse back on (`VGT_REUSE_OFF` 0), to reproduce the fault |
| `ATRIUM_RDNA2_GE_EOI=1` | `GE_CNTL.BREAK_WAVE_AT_EOI` |
| `ATRIUM_RDNA2_VS_W32=1` | `VGT_SHADER_STAGES_EN.VS_W32_EN`, as radv sets it |
| `ATRIUM_RDNA2_DB_OVERRIDE=<u32>` | `DB_RENDER_OVERRIDE` (0x2a forces HiZ and HiS off) |
| `ATRIUM_RDNA2_LATE_Z=1` | Late Z: `DB_SHADER_CONTROL.Z_ORDER` 0 |
| `ATRIUM_RDNA2_HTILE=0` | No HTILE on depth targets |
| `ATRIUM_RDNA2_BINNING=0` | No primitive binning |
| `ATRIUM_RDNA2_KILL_EXPORT=0` | No export memory for a depth-only draw whose pixel shader discards, so its discards are ignored (negative control). For a jailed executor: the file `no-kill-export` at its bundle's root. The executor says once on stderr which arm runs |
| `ATRIUM_RDNA2_TILED_COLOR=0` | Linear colour targets |
| `ATRIUM_RDNA2_FP16_EXPORT=0` | 32-bit colour exports |
| Module `hw.atrium_rdna2.inject` 0x80 | Client pages mapped MTYPE UC (root only) |

### Leftovers between clients (2026-12-26)

**Until the cleaner and one owner per account are in, two apps on the
iGPU can read each other's leftovers.** `si_leftover`
(`atrium-gpu-amd/tests/si_leftover.c`, branch `rdna2-shared-gq`) found that
nothing clears LDS or the VGPRs and SGPRs between VMIDs on gfx1036. A
shader reads what another client's shader left, whether the two ran one
after the other on compute or on the graphics queue, or at the same time on
compute ([run](../igpu-runs/igpu-20261226T133637Z-leftover/leftover.txt);
the numbers are in the HANDOFF row). frescod composites on the CPU by
default (`render_backend.rs`), so window pixels are exposed only with
`FRESCOD_RENDERER=gpu`, which is not safe with apps on the iGPU until this lands; app to app is exposed today. The fix
([design note](../design/rdna2-shared-gfx-queue.md) §0): a cleaner shader
that clears all LDS of the WGP, every VGPR and SGPR, at each change of
account, and one account owning the device at a time (the graphics ring
and every MEC queue). The R9700 needs `si_leftover` to pass before minted
apps are allowed there.

**Who counts as one owner** (branch `rdna2-shared-gq`, not yet measured).
Exclusivity is checked when a shader queue is created (`rdna2_fe_q_new`,
compute and graphics). Copy (SDMA) queues, minting and client open are not
checked. Each VM carries an owner, a kind and an id that are compared
together (`fe/vm.rs` `Vm::owner`):

- **A minted client** is its account: the jail and the person's uid. Every
  mint for one jail shares one account, so an app's processes share the
  device with each other and with probes that run under its jail:uid. A
  mint with no jail (jail id 0) gets a fresh negative tag for each mint
  (`fe/account.rs` `NEXT_TAG`). So two jail-less mints are two owners even
  when they are for the same person, and mints for different people never
  merge.
- **An unminted VM** (root's own tools) is an owner of its own, with an id
  that is never reused. Two VMs in one process are two owners.

A queue for another owner waits up to 3 s for the holder's last shader
queue to stop. It then gets `EUSERS`, or `EBUSY` while a GPU reset is
owed. The reset runs by itself from the service task, so `EBUSY` lasts
for one recovery. The cleaner runs when the first queue is created after
no client shader queue was live.

**Turns between owners** (`rdna2_turn.c`, `rdna2_switch.c`; `kenv
hw.atrium_rdna2.turns=1` at attach, off by default; design note §9; the full set
passed on the iGPU, kit next62, 2026-12-31). Every owner may hold queues, and one owner's work is on the hardware at
a time, with the cleaner between owners.
- While one owner has queues, submissions go straight to the ring, as before.
  While two or more have, one job runs at a time; the rest wait on their
  queue (`q->wait`) and the service task writes the next when a fence lands.
  Graphics clients get virtual queues on one kernel ring, which take turns the
  same way and with compute (design note §9.8). With `turns` off the graphics
  queue has one owner at a time (`EUSERS` for another).
- Its cost when two accounts alternate, so with a clean at every job: 92.9 us a
  job against 90.4 on main with turns for compute only, 2.8 % more (next62,
  middle of 3 runs of 500 rounds). With `turns` off an owner's open, job and close
  takes 1351 us against main's 1366.
- `q->seq` is the last number *written*, so kill marks, dead ranges and stops
  never touch a job that waits. The hang clock starts when a job is written.
- Round robin is by account (the uid); work through the client node, which
  is the compositor's, goes after every app's turn.
- With another account waiting a job has `turn_ms` (250; `turn_comp_ms`, 100,
  while the compositor waits), checked every 100 ms. Past it its queue is
  killed, which is one of the three free events a minute (`rdna2_kill_note`);
  so is a close that kills. Only a 4 s hang found with another account waiting
  is charged at once. With the default limits that is rare: the other must
  have begun to wait within the hang's last 0.35 s or so.
- A job is dropped unwritten (`rdna2_hq_skip`) only while its queue is idle
  and no GPU reset is owed, for a stuck ring's old fence can still land.
- Root's sysctl `turn_log` gives the last 256 jobs written (number, account,
  queue, submission), oldest first; the order tests read it.
- GDS, GWS and OA are closed to every client VMID (`rdna2_gds_close`, at
  attach and after every GPU reset). The cleaner does not wipe them, so if GDS
  is ever opened to clients, the cleaner must wipe it at each handover.
- Two of the 12 compute slots are set aside: the cleaner keeps a queue of its
  own on pipe 3 queue 3, and only the client node (the compositor) may take
  pipe 2 queue 3. So apps have 10 between them, and can't keep it out.
- `turns` is refused, with a line in the log, with `excl=0`, `gfx_share=1` or
  copy queues on.
- Sysctls: `turns`, and for root `turn_handovers`, `turn_us_last`,
  `turn_us_max`, `turn_overruns`, and two that must stay 0, `turn_overlap`
  and `turn_foreign`. `kenv hw.atrium_rdna2.turns_test`: 1 writes a job under
  another owner's, 2 runs the hang clock while a job waits, 4 marks waiting
  jobs as killed with their VM's (the controls); 8 leaves one app's queue
  stuck at a close that kills, so a GPU reset is owed.
- Tests: `si_leftover` modes `turn*`.

**The cost of a clean (baseline, igpu-20261227T094046Z-deadrace):** 65 to
90 us over 20 single handovers, median 74 us; the longest of the 60 cleans
before those, 203 us. That is `clean_us_last` and `clean_us_max`
(`sbinuptime`), `rdna2_clean_run` from start to landed. Making and stopping
the cleaner's queue around it is not counted.

`hw.atrium_rdna2.excl=0` at attach lets owners share. It is a diagnostic,
and leftovers may then cross. `dev.atrium_gpu_amd_rdna2.0.excl_n` counts
the holder's live queues.
