# Atrium on the R9700 box: bare-metal bring-up

Status: in progress (started 2026-11-12). Supersedes the "never write the box's disk" plan in
[x86_64-port.md §5](x86_64-port.md#5-phase-e--native-boot-over-ipmi): the box was
reprovisioned with no OS, and Shankar chose dual boot (2026-11-12).

## 1. The box

Hostkey bare metal: Xeon E-2288G, 62 GB RAM, one disk, AMD Radeon AI PRO R9700 (Navi48,
GC 12.0.1, PSP/SMU 14.0.3, SDMA 7.0.1, DCN 4.0.1, 32 GB VRAM, 256 MB BAR without resizable
BAR). Managed through Hostkey's Invapi panel: the Console tab gives the IPMI KVM (Java or
HTML5, access lasts 2 h), Mount ISO + Boot from ISO works on Supermicro X9–X11 boards, and
own ISOs can be added by static URL (2 files, 7 GB each). Hostkey's terms forbid changing
IPMI/BIOS settings ourselves, so nothing here needs the BIOS: boot selection is done with
UEFI variables from the running OS.

## 2. Disk layout: dual boot

| partition | contents |
| --- | --- |
| ESP (1 GB, FAT) | Ubuntu's shim/grub, `EFI/atrium/loader.efi`, `EFI/atrium/net.conf`, `EFI/atrium/authorized_keys` |
| Ubuntu `/` (~40%) | Ubuntu Server 24.04: amdgpu oracle/bench runs, Orbis jobs |
| `atrium` (rest, GPT type freebsd-ufs) | Atrium root, UFS2 labelled `atriumroot` |

Ubuntu stays first in `BootOrder`. Atrium is booted **once** with `efibootmgr --bootnext`;
a hang, panic or IPMI power cycle returns the box to Ubuntu. Nothing can leave the box
without a working OS.

## 3. Install

1. Ubuntu Server 24.04 from the Invapi console: custom storage layout (ESP, `/` ext4 about
   40%, rest left free), OpenSSH, keys imported from GitHub.
2. Build the bundle in a cloud session: `scripts/r9700/make-image.sh` (stock 16-CURRENT
   `base.txz` + the fork kernel `ATRIUM-NODEBUG` + `overlay/` + `atrium-gpu-probe` + the
   atrium-gpu-amd modules, not loaded). Output `atrium-r9700-<date>.tar`: `root.ufs.zst`,
   `loader.efi`, `SHA256`.
3. On Ubuntu: `scripts/r9700/install-from-ubuntu.sh plan`, then `partition` (once),
   `install <bundle>`, `boot-once`, reboot. Watch the boot on the IPMI KVM.
4. `atrium_netbymac` (rc.d, before `netif`) mounts the ESP, finds the NIC by Ubuntu's MAC,
   names it `wan0` and gives it Ubuntu's address. The root image is the same for every box;
   only the ESP files are box-specific.

Updating Atrium later is `install <new bundle>` + `boot-once` again from Ubuntu (or from
Atrium itself once it can write the partition, which it should not while running from it).

## 4. GPU driver on silicon: stages

`atrium-gpu-amd`'s client half is hardware-neutral, but its hardware half was written
against gpusim's simplified model: firmware load, MES init, reset, per-VMID page-table
bases, HQD select and modeset/EDID use registers only gpusim has (`0x2xxxx`/`0x3xxxx` in
`atrium_gpu_amd.h`). Silicon needs the real sequence. Stages, each checked before the next:

1. **Boot.** Atrium up on the box, console on the KVM, ssh in. vgapci + efifb own the GPU.
2. **Read-only probe** (`atrium-gpu-amd/probe`, `atrium-gpu-probe`). Firmware headers
   (`fw`), the IP discovery table (`pci <dev> --vram-top` with no driver bound; on Ubuntu
   compare against amdgpu's view). Parsers are the kmod's own Rust (`rs/fw.rs`,
   `rs/discovery.rs`), host-tested in `rs-host-tests` and checked against the real
   gc_12_0_1/psp_14_0_3/sdma_7_0_1/smu_14_0_3/dcn_4_0_1 files.
3. **PSP and firmware.** Register bases from discovery, PSP bootloader (SOS sub-binaries
   from `psp_14_0_3_sos.bin`), TMR, then CP/MES/IMU/RLC/SDMA microcode through the PSP.
   Firmware is loaded as opaque blobs; nothing is disassembled (licence).
4. **GMC, IH, MES, first dispatch.** Real GMC/MMHUB, IH ring, MES API, the HQD dequeue
   handshake and TLB-invalidate ack (TODO in `cp.c` / `rs/queue.rs`), one compute dispatch
   checked against the oracle corpus.
5. **Acceptance.** `atrium_gpu_test` and `test_gpu_isolation` (82 checks) on silicon; this
   gates jaild's attestation of the driver.

Per-IP code is chosen by discovery version, not by device id (never hardcode RDNA4).

## 4.1 Stage 3 plan: PSP bootloader load

Sources: the hardware interface as Linux's MIT-licensed `psp_v14_0.c`, `amdgpu_psp.c`
and `mp_14_0_2_offset.h` describe it (register offsets, command codes, order). The
firmware is loaded as opaque blobs; only container headers are parsed (`rs/fw.rs`).

1. **Gate.** Only for MP0 14.x from discovery; anything else is refused by name and
   version. Skip if C2PMSG_81 != 0 (sOS already running). Never on gpusim.
2. **Buffers in VRAM.** The PSP needs a 1 MiB, 1 MiB-aligned staging buffer (later also
   the ring and fence buffers). We use VRAM through BAR0, amdgpu's
   `debug_use_vram_fw_buf` path, so no GART or system-memory DMA is needed yet. Its GPU
   address is `(MMMC_VM_FB_LOCATION_BASE << 24) + offset`, as the VBIOS programmed it
   (read by `atrium-gpu-probe --status`).
3. **Components, in order**, each from `psp_14_0_3_sos.bin`'s descriptor table, each only
   if present: KDB (0x80000), SPL (0x10000000), SYS_DRV (0x10000), SOC_DRV (0xB0000),
   INTF_DRV (0xD0000), HAD_DRV (0xC0000), RAS_DRV (0xE0000), IPKEYMGR_DRV (0xF0000),
   SPDM_DRV (0x20000000), then SOS (0x20000). For each: wait for C2PMSG_35 bit 31
   (bootloader ready), copy the blob to the buffer, write `mc >> 20` to C2PMSG_36 and the
   command to C2PMSG_35, wait for bit 31 again. After SOS: wait 20 ms, then for C2PMSG_81
   to change (sOS sign of life).
4. **Then** the KM ring (C2PMSG_69/70/71, command in C2PMSG_64, response bit 31) and the
   GFX command interface (TMR setup, then each IP's microcode through the PSP).
5. **Memory training** (PSP_BL__DRAM_*_TRAIN) is skipped: the VBIOS trained GDDR6 at
   POST (the discovery table was read from VRAM fine). Revisit if VRAM misbehaves.
6. **Failure = stop.** Timeouts leave the device unattached and vgapci-free; recovery is a
   reboot (the PSP's state is not resettable from the host without a full reset, which is
   stage 4 work).

The step runs as a separate, explicitly loaded test module first (`atrium_gpu_psp_test`),
not in the normal attach, so a hang cannot happen at boot.

## 4.2 Stage 3c plan: IP microcode through the PSP

Same sources as §4.1, plus `amdgpu_ucode.c` (which region of each file is an image) and
`gfx_v12_0.c` (what the driver waits for). Selected by discovered versions: GC 12.x,
SDMA 7.x, SMU (MP1) 14.x, PSP 14.x. Opt-in: `kenv hw.atrium_gpu.psp_ipfw=1` together
with `psp_bootload=1`.

1. **After the ring:** FB_FW_RESERV_ADDR / _EXT_ADDR (0x50 / 0x51), read only: where the
   PSP keeps its firmware at the top of VRAM, logged for the VRAM allocator. Then
   LOAD_TOC as before. No SETUP_TMR: PSP 14.0.x sets up its TMR at boot (amdgpu's
   `boot_time_tmr`); the TOC reply's TMR size 0 confirms it.
2. **Files** from `/boot/firmware/amdgpu/`, names from the versions:
   `smu_14_0_3.bin`, `sdma_7_0_1.bin`, `gc_12_0_1_{pfp,me,mec,uni_mes,imu,rlc}.bin`.
   amdgpu picks `*_kicker.bin` variants for a few boards by PCI id and revision; ours
   (rev c0) takes the plain files. Choosing kicker images without a device id is open.
3. **Plan** (`rs/ip_fw.rs`, host-tested on the real files): 20 images, in amdgpu's order.
   SMU first, then SDMA (TH0), RS64 PFP/ME/MEC, their stacks (MEC P0 and P1), unified MES
   code and data for both pipes, IMU I/D, RLC restore lists (GPM, SRM), RLC IRAM/DRAM,
   RLC_G last. About 3.7 MiB, staged 4 KiB aligned at VRAM + 68 MiB, one HDP flush.
4. **Load:** one LOAD_IP_FW (0x06) per image; any non-zero status stops. Then
   AUTOLOAD_RLC (0x21), and wait up to 2 s for `RLC_RLCS_BOOTLOAD_STATUS` bit 31 and
   `CP_STAT` = 0 (GC segments 1 and 0 from discovery).
5. **Once per cold boot.** If the RLC already reports bootload complete, nothing is sent.
   Reloading needs a mode-1 reset first (amdgpu resets on init when it finds the sOS
   running); that is stage 4 work. A failure part-way leaves the card for a power cycle.

## 4.3 Stage 3d plan: SMU bring-up

The stage 3c run left GC unpowered: `atrium-gpu-probe --status` (33b3972e) read every GC
register as 0, `GB_ADDR_CONFIG` included (never 0 on a powered GC). Only the always-on IMU
answers: `GFX_IMU_CORE_CTRL` 0x8 (core out of reset), `GFX_IMU_GFX_RESET_CTRL` 0x30
(`HARD_RESETB` still 0, so GFX is held in reset). amdgpu's PSP-load path never touches the IMU
on dGPU. Between the PSP step and GFX's wait for autoload it runs the SMU's `smu_hw_init`,
which is where GFX gets powered.

`smu.c`, opt-in `kenv hw.atrium_gpu.smu_init=1`, needs MP1 14.x. The mailbox is MP1 segment 1:
C2PMSG_66 message, 82 argument, 90 response; 1 means OK. The messages are those of
`smu_hw_init` / `smu_smc_hw_setup` on 14.0.2/3. No pptable write (14.0.2 has none), and no
SCPM-gated messages. In order:
- TestMessage, GetSmuVersion, GetDriverIfVersion
- SetDriverDramAddr High/Low (1 MiB at VRAM + 84 MiB)
- RunDcBtc
- SetAllowedFeaturesMask High/Low (all, as `smu_v14_0_2_init_allowed_features`)
- EnableAllSmuFeatures
- GetRunningSmuFeatures
- DisallowGfxOff, for bring-up, so GC stays readable

After that, the step waits for RLC bootload complete and logs `GB_ADDR_CONFIG`. It needs no
reload of the IP firmware, which the PSP already holds this boot. Until `GB_ADDR_CONFIG`
reads non-zero, all-zero GC registers mean "off", not "idle".

## 4.4 Stage 4 plan: GMC, IH, CP/MES, first dispatch

Gated on power P1 + P2 (done 2026-11-12: telemetry, GC idle sequence proven by telemetry,
mode 1 reset on detach). Every step below is another opt-in hook, runs after stage 3 +
the idle sequence, re-checks idle in telemetry, and ends in the mode 1 reset, so a box run
never leaves the card powered or hot. Each step logs its registers and is checked before
the next. Interfaces are Linux's MIT-licensed files, selected by discovered IP version:

| Step | What | Linux source | IP |
|---|---|---|---|
| 4a | **Hubs and GART.** FB location, AGP/system apertures, VMID0 GART page table in VRAM (inside the driver's area, clear of the PSP reservations at 0x7f3e00000 / 0x7d6c00000), L2 + TLB setup, context 0 enable, TLB invalidate on engine 17 with ack | gmc_v12_0.c, gfxhub_v12_0.c, mmhub_v4_1_0.c | GC 12, MMHUB 4.1 |
| 4b | **IH ring.** Ring in system memory through the GART, rptr/wptr, MSI-X; a self-test interrupt | ih_v7_0.c, amdgpu_ih.c | OSSSYS 7.0 |
| 4c | **GFX remainder.** Golden registers, constants (SH_MEM per VMID, compute VMIDs), RS64 config, gfxhub enable; CP stays halted | gfx_v12_0.c | GC 12 |
| 4d | **MES.** MES and KIQ pipes unhalted, MES ring, SET_HW_RESOURCES, the MES API for ADD/REMOVE_QUEUE; the HQD dequeue handshake and TLB-invalidate ack (`cp.c` / `rs/queue.rs` TODOs) | mes_v12_0.c, amdgpu_mes.c | GC 12 (MES 12) |
| 4e | **First dispatch.** One compute queue through MES, doorbell, EOP fence to the IH; result compared against the oracle corpus | gfx_v12_0.c compute path | GC 12 |

The gpusim-only registers in `atrium_gpu_amd.h` (0x2xxxx/0x3xxxx) stay gpusim's; silicon
gets its own per-IP files (`gmc12.c`, `ih7.c`, `mes12.c`), picked by discovery version.
After 4e, the driver stays attached on silicon for the first time, so P2's remaining parts
(the scoped GfxOff guard, the attached teardown: CP/MES quiesce, defaults, then the reset)
land with it.

## 4.5 Stage 5 plan: the driver attached on silicon, then acceptance

Through 4e every hook brings the card up, tests and resets it inside one attach that ends
in ENXIO. Stage 5 needs the driver to stay attached and serve clients, so the gpusim-shaped
half of the gpu module (`queue.c`/`rs/queue.rs` per-queue SIM block, SIM VMID select,
`regMES_INIT`, SIM firmware load, clear engine) gets silicon implementations behind the
same `atrium_gpu_backend_ops`, picked by discovered IP version. The front-end, the
isolation rules and the tests' ABI stay as they are. Display stays gpusim-only for now
(the box's console is the BMC VGA).

| Step | What |
|---|---|
| 5a | **Attached lifecycle.** Attach runs stages 3–4 (PSP, SMU, GC idle, GART, IH, GFX, MES) and stays up: GfxOff disallowed only while work is queued, telemetry watch, A3 rules. Detach: queues removed, MES and CP halted, PrepareMp1ForUnload, mode 1 reset. Box test: load, idle 60 s proven by telemetry, unload cold. |
| 5b | **Per-client VMs on silicon.** VMIDs 1–7 owned by the kernel (MES keeps 8–15); real GCVM_CONTEXTn page-table bases and the gmc_v12 PDE/PTE format; TLB invalidate with ack per VMID; UTCL2 faults from the IH into the existing VM-fault path. |
| 5c | **Queues: MES user queues with an Atrium interface** (decided 2026-11-12). MES schedules (priorities, time slicing, preemption, per-queue reset) and assigns VMIDs per process; the driver supplies each client context's page-table base. Interface: a queue is a file descriptor (submit right; SCM_RIGHTS / Capsicum; close = REMOVE_QUEUE); completion is a kqueue filter woken by the IH EOP; explicit timeline syncobjs only; the doorbell page is a revocable managed-pager mapping; per-uid/jail quotas on queues and VRAM; priorities from the power/posture federation; only the queue's fd reports device-lost on a hang. The kernel is the only MES client; map_legacy_kq stays for the kernel's own queues (scrub, self-test). |
| 5d | **VRAM.** The allocator's range clear of the PSP reservations; scrub-on-free through DMA_DATA on a kernel queue (the 4e path). |
| 5e | **Tests on silicon.** Dispatches that use gpusim's SIM_COMPUTE_KERNEL get a real-shader variant (oracle-built, like write_42); WAIT_REG_MEM parking works unchanged. |
| 5f | **Acceptance.** `atrium_gpu_test` and `test_gpu_isolation` (82 checks) on the box. |

Decided 2026-11-12 (Shankar): MES user queues, not kernel queues carrying the client's
VMID, because the hardware's scheduler is MES and fixed HQDs cap clients at a handful.
Not amdgpu's interface: the fd/kqueue/capability surface above. 5b changes with it: MES
owns VMID slots (8–15); the driver owns page tables per context. The isolation tests move
from "a queue shared between VMs" to "a queue fd can only reach its own context", tested
through fd passing, close and jail death.

### 4.5.1 Step 5c-2b plan: queue fds on MES user queues

5c-2a proved the client node on silicon over the kernel queue. 5c-2b replaces that path:
every client queue is a MES user queue, and the kernel queue carries only the kernel's own
work (self-test, scrub).

- **Queue fd.** `QUEUE_CREATE` on the client node takes a VM fd, an engine (compute first,
  gfx after), a priority class and flags, and returns a queue fd holding a reference on the
  VM. The backend adds the MES user queue then (5c-1's ADD_QUEUE: MQD and process/gang
  contexts in the GART, the VM's page-table base, VMID chosen by MES). The fd is the right to
  submit; it passes over SCM_RIGHTS and is limited by Capsicum rights like any fd. Its last
  close is REMOVE_QUEUE, after which its pages are freed. Per-uid (and per-jail) caps on live
  queues, alongside the BO caps.
- **Queue memory.** Ring, rptr/wptr writeback and EOP buffer are kernel-allocated system
  pages mapped into the client's VM at a kernel-reserved VA range above the BO window (the
  arena never hands it out). The ring and the wptr word are also mappable into the client's
  CPU address space from the queue fd (user mode only).
- **Kernel-mediated submit** (`QUEUE_SUBMIT` on the queue fd; ABI v2 §5.7). The kernel
  appends IB + RELEASE_MEM (fence + EOP interrupt) to the queue's ring, writes wptr and rings
  the queue's doorbell. The EOP IV of a MES user queue names its doorbell (src_data[0]), so
  the IV is routed to exactly one queue; the fence decides how much retires. The fence lives
  in the client's own VM, so a client can lie only about its own work: it can make its own
  syncobjs signal early, never another queue's, and never a free (below).
- **User-mode queue** (flag `USER_MODE`, client must be allowed user queues; ABI v2 §5.9).
  `QUEUE_MAP` on the queue fd returns mmap offsets of the ring, the wptr page and the
  doorbell page; mmap is on the queue fd itself (fo_mmap), so the capability is the fd, not
  the client node. One queue per doorbell page (the userqueue range, one page apart). The
  doorbell is a managed-pager object revoked (pages removed) on REMOVE_QUEUE, reset or close.
- **Frees.** A BO unbind writes the invalid PTEs and flushes the VMID with ack. For a VM with
  live user queues the backing is then held until MES has preempted that process's queues
  once (SUSPEND then RESUME of its gang), so nothing translated before the flush is still in
  flight; never on a fence value a client can write (ABI v2 §5.11).
- **Faults and hangs.** A UTCL2 fault IV names the VMID; the kernel asks MES which queue runs
  under it (or keeps the VMID-to-queue map from the HQD scan), kills that VMID's waves,
  resets the queue through MES (per-queue reset), marks only that queue fd lost
  (`ERR_FAULT`, its owed completions EIO, its doorbell revoked) and leaves every other queue
  running. A hang is a fence or rptr behind wptr for hang_ms: the same, with `ERR_HANG`.
- **Priorities.** The queue's class maps onto MES gang priority and quantum; the power/posture
  federation sets the class ceiling per uid/jail (5c-2b: fixed NORMAL; the mapping later).
- **Test.** si-client-test grows queue tests: two queues in two VMs at the same VAs; a queue
  fd passed to a child over SCM_RIGHTS submits, and stops working after the parent's
  REMOVE (close by all holders); a faulting queue loses its fd while the other keeps running;
  user mode: ring + doorbell from userspace, then revoke (SIGBUS after close).
- **Order of work.** (1) QUEUE_CREATE/QUEUE_SUBMIT/close on MES user queues with IV routing
  by doorbell, kernel-mediated submit only; the old SUBMIT path on silicon goes to EOPNOTSUPP.
  (2) faults/hangs per queue with MES queue reset. (3) user mode: fo_mmap of ring, wptr and
  doorbell, revocation. (4) the free rule. Each step is one box run.

## 4.6 Stage 6 plan: real clients on silicon

After the security gate (§10.5 fuzz, closed 2026-11-15) the driver serves the
interface real clients use, but only tests have used it. Stage 6 puts the
first real workload on it and sizes the driver for the end goal: the whole
graphics stack (2D and 3D Vulkan, eventually AAA games) on this driver.

| Step | What |
|---|---|
| 6a | **Fresco renderer on silicon** (chosen by Shankar 2026-11-15). frescod's `gpu` renderer draws headless: `FRESCOD_GPU_CHECK=<prefix>` (`frescod/src/render_backend/gpu_check.rs`) draws fixed scenes (rects opaque/translucent/rounded, paths, pixel windows, windows off screen, damage after a frame, four windows at once, a moved stack, a full-screen window) with the gpu and the compute (Tier-2) renderer, copies the GPU's VRAM target to a System BO and compares bit for bit (`FRESCOD_GPU_CHECK_TOL`). Each window is its own VM and queue fd, as in frescod. Silicon has no gfx queue family: `atrium-gpu-rs` falls back to a compute queue on EINVAL. Box: runner stage `fc`. **Done on silicon 2026-11-15 (kmods caede735, frescod 89bae7ab, logs docs/r9700-runs/fc-89bae7ab/): all 8 scenes bit-identical to the compute renderer**, no re-init, si-client-test 99/0 after, card idle at detach. Four runs to get there: GFX12 RELEASE_MEM is 7 dwords (cb77db65) and needs a real EOP event, CACHE_FLUSH_AND_INV_TS (event 0 never retires; 70bb02c3); pixel-mode windows and a window-VM leak through the shared code BO (89bae7ab); the check's drop count (067f29b9). |
| 6b | **VMs and queues at scale.** Today a client VM takes one of the kernel's VMIDs 1-7 and a queue one of 8 user-queue slots, for the whole system: a desktop with a few windows (frescod uses a VM and a queue per window) or a game with several queues runs out. The hardware VMID is MES's to assign (8-15, per process, when it has work); the kernel's VMID per VM is only an identity (lost-VM masks, flushes, the retired kernel-queue path). Plan: VM identity by a generation and an index, not a VMID; hundreds of user-queue slots (doorbells, GART blocks, process ids), sized by MES's limits; tests with 64+ VMs and 128+ queues. **Step 1 PASSED on silicon 2026-11-15 (077e11b0; logs docs/r9700-runs/6b-077e11b0/): si-client-test 105/0 with test 18 (40 VMs, 52 queues, 3 rounds, fresh VM after), atrium-gpu-test ALL OK, isolation 1 FAIL only on the global scrub_failed counter (VRAM scrubs that time out or find the engine busy around the resets tests 16/14 force; seen before 6b too), card idle at detach.** Step 1: a VM gets an id 1..1023 (bitmaps; no kernel VMID, no `vm_bind`: MES gets the tables' base at ADD_QUEUE), PTE changes flush VMIDs 8-15 only while the VM has a queue, the free rule's masks are 64-bit (`SI_VM_BIT`: exact below id 64, shared above, which only preempts or waits more), 64 user-queue slots (UQ2 GART blocks at 0x200000; doorbells 0x20..0x9e, inside the MEC range). si-client-test 18 runs 40 VMs plus 12 extra queues (52 at once) for three rounds, then a fresh VM. Step 2: more than 64 slots (the IV batch's queue mask), measured against MES's own limits. |
| 6c | **W^X for real clients.** frescod's ring BO holds the IB and its EOP fence, so it cannot be bound EXEC (which needs READ_ONLY); split them, bind code and IBs `BIND_EXEC`, and run 6a with `isolation.gpu_wx` = 1. **Built 2026-11-15:** frescod's `Ring` = packets (`Vm::alloc_exec`, READONLY|EXEC) + fence BO (writable, no X); kernel code is CPU-written into a READONLY|EXEC System BO per VM (no upload job); `Scanout`'s ring likewise. Runner: `FRESCO_WX=<gpu_wx>` sets the sysctl around the fc check. **PASSED on silicon 2026-11-15 (6b kmods 077e11b0, frescod 2cffd4bd, gpu_wx=1; logs docs/r9700-runs/fc-2cffd4bd-wx/): 8/8 scenes bit-identical, no VM faults from frescod, si-client-test 105/0, card idle at detach.** Open: gpu_wx bit 2 (queue writeback/EOP pages without X) lost a queue in an earlier run; a default of gpu_wx=1 is the next decision. |
| 6d | **GPU W^X on by default** (Shankar 2026-11-15). `isolation.gpu_wx` starts at 1 (client BOs X only where bound EXEC); the loader tunable `hw.atrium_gpu.gpu_wx` overrides it (0 = old mapping, X everywhere). Bit 2 stays off: gfx12 loses a queue without X on its writeback/EOP pages (05fdaebf), so those ~2 kernel-owned pages per queue keep W+X. Every client binds code and IBs READONLY\|EXEC: si-client-test (`BIND_CODE`), atrium-gpu-test (`bo_alloc_x`), test-gpu-isolation (`bo_ring`), atrium-gpu-app's device backend and app_path_e2e (ring split from its fence). **PASSED on silicon 2026-11-15 (Mac-built kmods 2c68d145/1281740f from 8d66380f; logs docs/r9700-runs/6d-8d66380f/):** gpu_wx=1 by default with no kenv; 5f: si-client-test 105/0, atrium-gpu-test ALL OK, isolation 1 FAIL = the known global scrub_failed counter (as 6b); fc with frescod 2cffd4bd: 8/8 bit-identical, no VM faults from frescod; idle at detach. Left installed on the box (old set in /root/pre-6d/). |
| 6e | **VM unbind.** A binding holds its VM, and there was no way to drop one short of closing every fd of the BO, so a long-lived shared BO kept every VM it had been bound into alive. `VM_UNBIND` ('A',28, `struct atrium_gpu_vm_unbind`, ABI rev 5, `BIND_FEAT_UNBIND`; the implemented form of ABI v2 §5.4's `BIND_UNMAP`) clears the BO's PTEs in one VM (TLB flushed), frees its VA range and drops the binding's VM reference. Work still queued under that VM is handled by the free rule: the unbind snapshots the VM's busy queues and preempts its user queues once; what can't be shown done is kept on the BO (`stale`) and the BO's last close waits for it too (`BusyAt::then`). New sysctls `isolation.vms` / `isolation.bos`. atrium-gpu-rs: a BO from `Vm::share`/`Vm::import` keeps a dup of that VM's fd and unbinds on drop (frescod's shown surfaces). si-client-test 19 (refusals, shared BO in 4 VMs, control, unbind under work, fault on the unbound page, rebind at the same VA). **Box run 5a796cdc FAILED** (logs `docs/r9700-runs/6e-5a796cdc/`, b177f518): fc 8/8, si 134/17. In 19d the work stored to the page just unbound and faulted while MES was suspending its gang for the free rule; MES refused the SUSPEND, `amd_mes12_uq_preempt` returned without a RESUME, and from then on no fence on the card advanced (every later REMOVE_QUEUE ok, so nothing reset it; all of test 14's after-checks failed with it). **Fix (built):** RESUME after every SUSPEND, refused ones too; a refused SUSPEND marks MES suspect, and if a queue then hangs its eviction is followed by a GPU reset + re-init (any fence progress clears the mark); 19d closes a lost queue before it checks `deferred_now` (a BO that faulting work may still use rightly waits for that queue). Box rerun pending. |

## 4.7 Stage 7 plan: graphics and Vulkan on silicon

Shankar, 2026-11-15: carry on to Vulkan without a go per step; box runs and
resets are covered (power-off, reinstall and boot-device changes are not).
gpusim has no graphics pipeline, so every graphics step is proven on the
R9700 only. Each step lands as a box run with logs in `docs/r9700-runs/`.

| Step | What |
|---|---|
| 7a | **GFX user queues.** MES maps gfx queues as well as compute (`gfx_hqd_mask` 0xfe already). A v12 gfx MQD, `ADD_QUEUE` with queue type gfx, `QUEUE_CREATE` family GFX on silicon (today EINVAL). si-client-test: a gfx queue runs NOP + WRITE_DATA + the 7-dword RELEASE_MEM fence, kqueue completion, fault/hang lose only that queue. **Built:** `uq_gfx_mqd_build` (gfx_v12_0_gfx_mqd_init for a user queue: RB_NON_PRIV, no KMD_QUEUE), the CP register shadow (72 KiB) and CSA (one page) as kernel pages in the queue's VM (RW, no X) after ring/WB/EOP, per-slot VA stride 128 KiB; MES ADD/REMOVE/RESET carry the queue type; the MEC HQD reset paths skip gfx queues (MES removes them; else the re-init); ME pipe 0's CP_INT_CNTL_RING0 gets EOP + CP-error interrupts at MES start. Gated by `isolation.gfx_queues` (tunable `hw.atrium_gpu.gfx_queues`, default 0) so frescod (which asks for the GFX engine and falls back to compute on EINVAL) is unchanged until 7a passes. si-client-test 20. The ring's INDIRECT_BUFFER on a gfx queue sets INHERIT_VMID_MQD_GFX (bit 22, Mesa's user-queue submit): a gfx IB has no VALID bit and its VMID field would otherwise read 0. **PASS on silicon (2026-11-15, kmods 95448074, logs 480ce1b6):** two fixes were needed: kernel-mode gfx doorbells must sit in the ME's doorbell range ((0x8d + slot) << 1, d371a1c9; in the MEC range the ME never saw them), and the RLC clear-state buffer (RLC_CSIB_*, from Linux clearstate_gfx12.h) plus CP_MAX_CONTEXT/CP_DEVICE_ID must be programmed before PFP/ME start (72876a35; without them the CPF sat busy in the first IB). si-client-test 1-20 and frescod-gpu-check 8/8 pass. A CP WRITE_DATA to an unmapped VA goes to the default page and may fence before its fault IV is handled; the queue is lost either way. |
| 7b | **First triangle by hand.** Hand-assembled NGG primitive shader (vertex-only, positions from a buffer) and pixel shader (constant colour, then an interpolated varying), the GFX12 context/SH register state from the generated GC 12 headers (`atrium-rdna4-cmd`), a linear VRAM colour target, DRAW_INDEX_AUTO. Pixel-compare against a CPU reference rasteriser with the Vulkan rules (top-left fill, pixel centres). **Built (first cut, si-client-test 21):** the register state follows Mesa 25.2's GFX12 code (MIT; the source comes from the Ubuntu archive's orig tarball, GitHub/GitLab being unreachable here): ac_cmdbuf.c's graphics preamble, radv's queue preamble and attribute/position/primitive rings (GFX12 NGG needs GE_POS/PRIM rings: 10.5 MiB VRAM for 4 SEs), radv's NGG/PS registers and null depth state, radeonsi's user-queue CONTEXT_CONTROL. Offsets from `tests/gfx12_regs.h`, generated from Linux's gc_12_0_0 header and cross-checked against Mesa's gfx12.json (0 mismatches). The VS takes positions from its vertex id (no buffer yet) and sends GS_ALLOC_REQ itself; it also writes its s0..s7/v0..v4 per lane to a debug page so the first silicon run shows the merged-shader ABI it really got. Colour target linear 64x64 RGBA8 in system memory (CPU readback). Pixels within half a pixel of an edge are not judged in this cut. **PASS on silicon (2026-11-15, si-client-test 8a25809a, logs da8392be): the first triangle**, 0/600 inside and 0/3368 outside pixels wrong, 640 PS invocations, clipper 1 in/4 out. Silicon lessons: an NGG shader must set EXEC to all lanes itself (ACO does; hardware starts it partial) and must restore EXEC before every per-lane compare (a v_cmp writes VCC only for active lanes); test 21 prints pipeline statistics (SAMPLE_PIPELINESTAT) around its draws, which located the drop at the clipper. |
| 7c | **Compiler stages.** `atrium-rdna4-compiler` emits NGG vertex and pixel shaders from SPIR-V (GIR stage builtins, export/position/param, interpolation), `atrium-rdna4-cmd` grows a graphics pipeline builder (raster, viewport/scissor, blend, depth). 7b's triangle again from GLSL; then the `loader_graphics_*` scenes against Tier-2. |
| 7d | **Vulkan compute (`tier3_rdna4`).** The aqueduct-gpu-host `Backend` over `atrium-gpu-rs`: buffers as BOs, compute pipelines through the GIR compiler, descriptors, dispatch, fences. The ICD compute examples on silicon match Tier-2. |
| 7e | **Vulkan graphics.** 7c's pipeline builder behind `tier3_rdna4`: render passes, images (swizzle modes, no compression), samplers, depth, blending, present by fd. fresco-vulkan `HeadlessRenderer` and the ICD graphics examples match Tier-2; then vkcube-class apps on the display. |
| 7f | **Toward games.** Texture formats and mips, MSAA, descriptor indexing, indirect draws, timestamps, pipeline cache, multi-queue; performance against RADV on the same box. |

### 4.8 Native GPU development in a Vaahana guest on Hostkey

On 2026-11-28, Vaahana booted a sparse clone of `~vaahana/guest/atrium/root.raw` with CloudHvX64 UEFI and KVM. The amd64 guest reached a shell on `ttyu0`, mounted `/dev/gpt/rootfs` read/write and enumerated `vtnet0`. Its `ATRIUM-VAAHANA` kernel came from `atrium-os-456c30b0356c`, reported `kern.osreldate=1600031`, and matched the staged kernel SHA-256 `72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d`. The stock image included the GPU probe and firmware. It had no running jails or installed desktop services. The VMM held a KVM VM descriptor and two vCPU descriptors.

For PCI enumeration, run `sh scripts/r9700/gpu-stage-run.sh --identify` **inside the FreeBSD guest**. It prints the driver, guest PCI selector and BARs of the sole AMD `1002:7551` display function. It exits unsuccessfully if the device is absent or ambiguous. The stage runner uses the same selector for the register probe and driver hand-back. This matters when an emulated display gets `vgapci0` or the hypervisor assigns the real card a different slot than the host.

The first run on this clone exposed the host's `0000:03:00.0` as `vgapci0@pci0:0:5:0`, subsystem `1da2:e499`. FreeBSD reported enabled 32 GiB and 256 MiB prefetchable BARs at `0x800000000` and `0x1000000000`, a 256-byte I/O BAR at `0xc000`, and a 512 KiB register BAR at `0xc0000000`. The sibling HDMI-audio function stayed outside the guest. The host restored both original drivers and cleared overrides, verified four bridge bindings and zero open consumers, and released group 1 at 18:53 IST. The host boot ID and base disk were unchanged.

For a native run use modules from the guest kernel's build and check the guest kernel and module digests. The probe and client run from the guest's local disk. With the matched files staged at the paths in the script, `sh gpu-stage-run.sh <pci-ko-sha>,<gpu-ko-sha>,<client-sha> render` attaches the driver, runs `si-client-test --render-only`, and hands the function back to `vgapci`. Test 22 checks the solid GLSL triangle and test 23 checks the interpolated colour triangle against the CPU pixel reference. The render stage reports failure if loading, attach, render or final driver cleanup fails. Host driver binding and restoration are coordinated under the shared Hostkey reservation.

The first native guest run used the current PCI and GPU modules built against
the stock kernel revision and its effective configuration. All three modules
loaded and unloaded on a guest boot without passthrough. Under passthrough,
the driver attached and both draws completed with interrupt-driven fences.
The guest log is `/root/runs/20261128T133614Z.log` with the matching `.kern`
on the development clone.

| Native draw | Pixel result |
|---|---|
| 22, solid triangle | All 600 interior and 3,368 exterior samples matched. Centre pixel `0xff00ffff`. |
| 23, interpolated triangle | All 600 interior samples exceeded the 3/255 tolerance. All 3,368 exterior samples matched. At (32,24) the GPU returned `0xff365f6a` against `0xff365b6e`. |

Both draws lit 40 edge pixels. The stage exited 1, returned the function to
`vgapci`, and unloaded the modules. Vaahana powered off the guest and verified
the original host drivers, empty overrides, four bridge bindings and zero
open consumers before releasing the hardware at 19:07 IST.

The measured RGB values at (32,24) and (17,16) both match evaluation at
the centre of a horizontal 2×1 fragment. Setting `PA_SC_VRS_OVERRIDE_CNTL`
to force 1×1 shading added one register write to each draw. On the same
R9700, test 22 still passed. Test 23 went from 600 wrong interior samples
to 4 under the original tolerance. The centre matched exactly. At (19,20)
the remaining discrepancy was alpha: `0x801d06dc` versus `0xff1d06dc`.
All 3,368 exterior pixels still matched.

The remaining four interior pixels belonged to 2×2 quads whose top-left
lane lay outside the triangle. The fragment shader obtained its flat input
from that lane. The compiler now saves the exact execution mask, enables
whole-quad execution for fragment input interpolation, and restores exact
coverage before running the shader body. The regenerated varying shader
added three instructions. The client, oracle and tolerance otherwise used
the same 1×1 draw state.

On the same physical R9700, both draws and both pixel comparisons passed
(4/4). Each had zero wrong interior samples out of 600 and zero wrong
exterior samples out of 3,368. The solid centre was `0xff00ffff` and the
interpolated centre was `0xff365b6e`. The clone retains
`/root/runs/20261128T135408Z.log` and its matching `.kern`. Guest unload,
host driver restoration and release of group 1 completed at 19:25 IST.

The installed `/usr/local/bin/frescod` also rendered eight 640×480 scenes
on the passed-through R9700 using its `gfx1201` backend. Every pixel in
rects, damage, paths, pixels, pixels-damage, stack, moved and fullscreen
matched the compute reference at tolerance zero. To repeat just these
scenes, use `gpu-stage-run.sh <pci-ko-sha>,<gpu-ko-sha>,<installed-frescod-sha> fc-only`
with the installed kernel cache at `/usr/local/share/atrium/fresco-kernels`.
The clone retains `/root/runs/20261128T140158Z.log` and its kernel log.
Both host drivers were restored and group 1 was released at 19:33 IST.

## 5. Log

- **2026-11-12, stage 1 done.** First bare-metal boot: bundle `03715a5` booted via
  `boot-once` in about 80 s; `wan0` = igb1 with Ubuntu's address; root grew to 554 GB.
  The R9700 is `vgapci0` at pci0:3:0:0 (PCIe Gen5 x16, BAR5 512 KiB at 0x98100000,
  256 MiB BAR0, plain MSI only); the boot console is the BMC's ASPEED (efifb 800x600),
  not the R9700. The BMC (ASUS, fw 1.13) sits on Hostkey's management network and is not
  reachable from the box.
- **2026-11-12, stage 2 discovery.** `atrium-gpu-probe pci 3:0:0 --vram-top` under Atrium
  (vgapci does not own the registers) read RCC_CONFIG_MEMSIZE 0x7f70 (32624 MiB) and the
  discovery table: v1.3, IP table v3, one die, 46 IPs, checksums good. GC 12.0.1, PSP/SMU
  14.0.3, SDMA 7.0.1 (two instances, GC's bases), MMHUB/ATHUB 4.1.0, OSSSYS 7.0.0, HDP
  7.0.0, NBIF 6.3.1, VCN 5.0.0, DMU 4.1.0 (correct: the hardware reports 4.1.0 and amdgpu renames
  it to 4.0.1 for its DC code, hence the dcn_4_0_1 firmware name), 8 UMCs. It found two parser bugs that synthetic fixtures hid
  (table signature is "IPDS", VCN hw id is 12); the real table is now a golden test
  (`rs-host-tests/data/r9700-discovery.bin`).
- **2026-11-12, PSP/SMU state at power-on.** `atrium-gpu-probe pci 3:0:0 --status` (reads
  only, MP0/MP1 bases from discovery): PSP C2PMSG_35 = 0x80000000 (bootloader ready),
  C2PMSG_81 = 0 (no sOS), C2PMSG_64 = 0; SMU C2PMSG_90 = 1 (last message OK, from the
  VBIOS). So the driver must run the whole PSP bootloader sequence (KDB, SPL, SYS_DRV, SOS
  from `psp_14_0_3_sos.bin`) before anything else; nothing is loaded behind it.
- **2026-11-12, driver identifies silicon in-kernel.** `atrium_gpu_amd_pci.ko` (`639ddca`)
  loaded on the box and handed the R9700 with `devctl set driver -f vgapci0
  atrium_gpu_amd_pci`: it read the discovery table, printed GC 12.0.1, PSP/SMU 14.0.3, SDMA
  7.0.1, MMHUB 4.1.0, OSSSYS 7.0.0, HDP 7.0.0, NBIF 6.3.1, DCN 4.1.0, VCN 5.0.0, ISA gfx1201,
  and refused to attach (ENXIO, "silicon bring-up not implemented yet"). `devctl set driver
  -f pci0:3:0:0 vgapci` gave the device back; `kldunload` clean; no panic.
- **2026-11-12, stage 3 step 1: sOS up.** With `kenv hw.atrium_gpu.psp_bootload=1`, the base
  module (`fff21d6f`) loaded `psp_14_0_3_sos.bin` (linux-firmware, 435632 bytes, sha256
  28469a08…) into the PSP bootloader in 9 steps (KDB, SPL, SYS, SOC, INTF, HAD, RAS,
  IPKEYMGR, SOS), staging through VRAM+64 MiB = MC 0x8004000000. Afterwards C2PMSG_81 counts
  (sOS alive), C2PMSG_64 = 0x80c00000 (ring mailbox ready), C2PMSG_63 0xffffffff -> 2. No
  hang; device handed back to vgapci, module unloaded. The sOS keeps running until a cold
  boot, so later loads take the "already running" path. Next: KM ring, TMR, then IP
  microcode through the PSP.
- **2026-11-12, stage 3 step 2: PSP command ring.** `46affd4f` / `c9611fb9`: the KM ring
  is created (C2PMSG_64 0x80c20000) and destroyed cleanly, also a ring left by an earlier
  load. LOAD_TOC (2304 bytes) completes through the fence with status 0 and TMR size 0.
  With the response pre-filled with 0xdeadbeef, the PSP wrote status, session id and TMR
  size (all 0) and left the rest, so 0 is the PSP's answer: the TMR was set up at boot
  (`boot_time_tmr`), and no SETUP_TMR is sent. The sOS keeps running across loads.
- **2026-11-12, stage 3c run: PSP accepts all microcode, GC stays off.** `69d11bc0` with the
  box's linux-firmware files: all 20 LOAD_IP_FW and AUTOLOAD_RLC returned status 0. The RLC
  never reported bootload complete. The PSP firmware reservation is 50 MiB at VRAM
  0x7f3e00000 (top), plus 4 MiB at 0x7d6c00000; the VRAM allocator must keep clear of both.
  A read-only status probe then showed GC unpowered (§4.3).
- **2026-11-12, stage 3d first run.** `1e6fd692`: the SMU answers. TestMessage, GetSmuVersion
  (0x685000), GetDriverIfVersion (0x33), SetDriverDramAddr and RunDcBtc all returned OK.
  SetAllowedFeaturesMaskHigh returned 0xFD (bad prerequisite). Read that as SCPM: the PSP owns
  the feature mask, and amdgpu skips it when `scpm_enabled`. The next build carries on to
  EnableAllSmuFeatures. GC is still unpowered.
- **2026-11-12, stage 3 DONE: GC powered and booted.** With `3333d96c` the SMU listed no
  features running before the enable. It refused the allowed mask again (SCPM), and
  EnableAllSmuFeatures returned OK. Running features after the enable: 0x0488f19e38fffcfb.
  After DisallowGfxOff, the RLC reported bootload complete at once (0x8000003f), from the
  microcode the PSP had loaded earlier in the boot. Readings afterwards:
  - GB_ADDR_CONFIG is 0x08200545.
  - GRBM_STATUS is 0x382c.
  - RLC_CNTL is 1.
  - GFX_IMU_GFX_RESET_CTRL is 0x7f, so the resets are released.
  - CP ME, MEC and MES are halted, waiting for a driver.

  The working order on PSP 14.0.3 / SMU 14.0.3 / GC 12.0.1:
  1. sOS
  2. KM ring
  3. LOAD_TOC
  4. LOAD_IP_FW x20
  5. AUTOLOAD_RLC
  6. SMU features enable
  7. RLC boots

  Next is stage 4 (GMC, IH, MES, first dispatch). GFX stays powered, with GfxOff disallowed,
  until a power cycle.
- **2026-11-12, power P1 metrics read (55cb52b2): the card was at its limit while idle.** The
  first SMU metrics read decoded (0x2E offsets, which the 0x33 table matches; see
  [gpu-power-management.md](gpu-power-management.md) §B1) to:
  - 299 W socket and board power, against a 300 W limit;
  - hotspot 98 °C, edge 56 °C, memory 59 °C, VR 71 °C;
  - fan 3470–3649 rpm (73–76 %);
  - gfx 3191 MHz at 100 % busy;
  - throttlers active: 1 (hotspot) and 14 (PPT0).

  The CP was halted and CP_STAT was 0. The host PCH went from 28 to 42 °C with the CPU idle.
  AllowGfxOff was accepted, but nothing changed. The likely cause is that GC had been up
  since the 16:48 run with no gfx clock or power gating set up. The firmware's protections
  held it inside its limits. The box was powered off from FreeBSD at 17:02:52 to let it cool.

  The hex dump also printed 28 bytes past its buffer (fixed). Changes after this:
  - [gpu-power-management.md](gpu-power-management.md) rev. 2: a vendor-neutral contract with
    per-generation backends, rule A3.7 "the card must be able to idle", and the idle check;
  - `hw.atrium_gpu.gc_up_ok=1` is now required for any hook that powers GC up;
  - stage 4 also waits for power P2.
- **2026-11-12 17:25, power P2 step 1 box test (17d71224): mode 1 reset works.**
  - **Reset alone on a cold card:** PSP bootloader ready, no sOS, memsize 32624 MiB, GC off.
  - **Stage 3 from cold, then the reset** (`gc_up_ok=1`): all 20 IP images and the RLC
    autoload went as before. The features were 0x0488f19e38fffcfb after EnableAll. The
    telemetry showed:
    - right after the RLC booted: 13 W, gfx 0 MHz, edge 30 °C;
    - 1 s later: **262 W, gfx 3149 MHz, 100 % busy**, hotspot 59 °C, with the CP halted.

    GC powered up with no gfx init goes to full clock at once. The mode 1 reset then put the
    card back to post-POST: bootloader ready, sOS 0, GB_ADDR_CONFIG 0, RLC_CNTL 0. The PCH
    stayed at 28–30 °C for 5 minutes afterwards. Bring-up runs no longer need a power cycle.
  - **Open:** the first telemetry sample after the features are enabled read mem 3 °C and
    VR 6 °C, probably before the sensors settle.
  - **Next:** P2 step 2, the gfx init that lets GC idle while attached (CG/PG, CP).
- **2026-11-12 18:28, power P2 step 2 box test (efa15aa7): clock gating fixes the hot idle.**
  Stage 3 from cold, then gfx_v12_0's idle setup one step at a time:
  - **RLC up, no gfx init:** 246 W, gfx 3095 MHz, 100 % busy.
  - **SRM enabled:** 281–282 W, so SRM alone changes nothing.
  - **Clock gating on** (MGCG_OVERRIDE 0x7ff → 0x40, CGCG_CGLS 0x363f, CP idle interrupts on):
    283 W, then 1 s later **9 W, gfx 43 MHz, 3 % busy**, hotspot 73 → 37 °C.
  - **AllowGfxOff:** 7 W, gfx 0 MHz, 0 % busy. The gfx registers read 0 afterwards, so gfx
    was off.

  The mode 1 reset then returned the card to post-POST, and the PCH stayed at 29–30 °C for
  5 minutes. Clock gating plus GfxOff is now the default once GC is up (`gfx_cg=0` skips it).

  **Open:**
  - The first sample after the features are enabled reads mem 1 °C; the sensor isn't valid
    yet.
  - Throttler id 1 (hotspot) shows a small non-zero percentage at idle.
  - MetricsCounter jumps around (#1, #951, #905), so it is not a sequence number.
- **2026-11-12 18:44, idle proven by telemetry (0efb297d).** The family row "GC 12.0.0/1:
  SRM, clock gating" was picked. Idle check:
  - sample 1: 187 W, 87 % busy (gating hysteresis), not accepted;
  - sample 2: 7 W, 0 % busy, accepted ("card proven idle").

  The reset ended with "PSP bootloader ready, card cold" (sOS 0, GB_ADDR_CONFIG 0). The PCH
  stayed at 28–29 °C for 5 minutes.
- **2026-11-12 18:57, stage 4a passed (0e8eb372).** Layout: VRAM 32640 MiB at MC
  0x8000000000–0x87f7ffffff (FB offset 0); GART 512 MiB at MC 0; table at MC 0x8005800000.
  Both hubs (MMHUB 4.1, GFXHUB GC 12.0) went from CONTEXT0_CNTL 0x3fffc00 to 0x3fffc01, with
  PT base 0x5800001 (FB + 88 MiB, valid), L1_TLB 0x501 → 0x1859 and L2_CNTL 0x80602 → 0x80e01.
  Fault status was 0 before and after, and the TLB flush on engine 17 was acked on both hubs.
  After teardown the card was back at 7 W, 0 % busy, by sample 2. The gate passed, but the
  verdict was not logged; the check now logs it ("card proven idle after stage 4"). The reset ended with
  the card cold, and the PCH stayed at 28–30 °C for 5 minutes.
- **2026-11-12 19:11, stage 4a again plus 4b, IH self-test inconclusive (47128722).**
  4a repeated exactly. IH ring 0 was programmed (RB_CNTL 0x40610000 → 0x4013011d: enabled,
  64 KiB, wptr writeback, GPU VA space) and turned off cleanly. Writing the MP1 software
  interrupt produced no IV: WPTR and the writeback stayed 0, and IH_STATUS stayed 0xc0847
  (all idle bits, input included), so nothing reached the IH. Whether the host can raise that
  interrupt at all is unknown, and the GART write path is still unproven. **The card has no
  MSI-X capability, only MSI with 1 message** (pciconf). The driver now falls back to MSI, then
  to polling, and every IH client shares one vector (8f0c26c7). The IH is proven by the first
  CP EOP interrupt instead (4d/4e). Idle after stage 4 was accepted at 16 W, 15 % busy (below
  the 20 % and 25 %-of-limit thresholds). The reset left the card cold; PCH 28–30 °C.
- **2026-11-12 19:26, stages 4a–4c (362f9eef).** 4a and 4b as before. With MSI the vector
  was allocated (the card's one MSI message) but never fired, and the MP1 SW_INT register read
  0 after the host's write: the host cannot raise it, so that self-test is dropped as evidence.
  4c ran to "stage 4c: 0", but **the CP was not halted**. It came back from the GfxOff cycle
  with CP_ME_CNTL 0xa000 (no PFP/ME halt) and CP_MEC_RS64_CNTL 0x3c000000 (pipes active, no
  halt), whereas after the RLC autoload it was 0x1514a000 / 0x40030000. Nothing ran (CP_STAT 0,
  15 W), but 4c now halts the CP first, as amdgpu's cp_*_enable(false), verifies it and
  refuses otherwise. Other readings: RS64 start 0x7000000003000 in all three headers (checked
  per file); GB_ADDR_CONFIG 0x08200545, whose NUM_SHADER_ENGINES field decodes to 16, so it is
  an address-swizzle field, not the topology; the SA disable 0xff00 leaves 8 SAs (4 SE × 2);
  no RBs disabled; SH_MEM 0xc00c, bases 0x20001000 (VMID 1–7) and 0x10002 (VMID 8–15). Idle
  after stage 4: 15 W, accepted; reset left the card cold; PCH 28–30 °C.
- **2026-11-12 19:46, stage 4c with halt-first passed (8ab60114).** Before: CP_ME_CNTL 0xa000,
  CP_MEC_RS64_CNTL 0x3c000000. After the halt: 0x1400a000 / 0x40030000, the same as after the
  RLC autoload. After the RS64 start programming and pipe resets: 0x1400a000 / 0x40000000,
  still halted, and "stage 4c done; CP halted". 4a and 4b unchanged. Idle after stage 4:
  15 W, accepted. Reset left the card cold; PCH 28–29 °C. Stages 4a–4c are box-verified; the
  IH write path still waits for the first CP interrupt (4d/4e).
- **2026-11-12 20:05, stage 4d code ready (mes12.c), not yet run on the box.** Kenv
  `hw.atrium_gpu.mes=1`; needs 4c to pass. Order is now 4a, 4c, then 4b with 4d run inside it
  while the IH ring is live. Unified MES as amdgpu does it: KIQ = me 3 pipe 1; both pipes
  started at the uni_mes start address; pipe 1 HQD by register, SET_HW_RESOURCES(_1);
  pipe 0 mapped by ADD_QUEUE (map_legacy_kq) sent to pipe 1, then SET_HW_RESOURCES(_1),
  aggregated doorbells and QUERY_SCHEDULER_STATUS. Completion is polled in memory (fence +
  status), so 4d does not depend on interrupts. MES fence interrupts plus TIME_STAMP_INT on
  the MES pipes should give CP EOP IVs (client 0x14, source 181), which would be the IH write
  path's first proof. MES is halted again at the end; mode 1 reset as always.
- **2026-11-12 20:10, stage 4d on the box (6073c0fa): MES up, IH write path proven, idle refused.**
  Both MES pipes run firmware 0x1029097. SET_HW_RESOURCES, SET_HW_RESOURCES_1, ADD_QUEUE
  (scheduler, via pipe 1) and QUERY_SCHEDULER_STATUS all returned status 1 within 30–50 µs.
  12 CP EOP IVs arrived (client 0x14, src 181, rings 12/13, ctx 0xb1), the IH wptr went to
  0x180 with the writeback in step, and 1 MSI fired, so the IH write path is PASS. The MP1
  SW_INT miss is on the MP1 side. After stage 4 the card would not idle: 53–60 W, gfx
  3.4 GHz, busy 100 %. MES was halted but both MES HQDs were still active. The driver
  refused, the mode 1 reset left it cold, PCH 28–30 °C, no strays. Fix (next run): proper
  teardown as amdgpu's kiq_hw_fini does. That means REMOVE_QUEUE (unmap_legacy_queue) for
  the scheduler queue, dequeuing both MES HQDs by register, unmapped doorbells off and
  CPC_INT_CNTL restored, then halting. GRBM_STATUS, CP_STAT and RLC_STAT are logged at
  each step.
- **2026-11-12 20:23, stage 4d with teardown (84bd8b3f): teardown clean, still not idle.**
  REMOVE_QUEUE (scheduler) ok in 110 µs, both MES HQDs dequeued to inactive, MES halted.
  There were 14 CP EOP IVs. Power was still 13 → 52 → 60 W with gfx 3.4 GHz and 100 %
  busy, so the active HQDs were not the cause. RLC_STAT went 0x35 → 0x25 → 0 once MES
  started and answered, and stayed 0. GRBM_STATUS was 0xa800382c (GUI_ACTIVE, CP_BUSY,
  ANY_ACTIVE) after MES answered and after the halt. The driver refused and the reset
  left the card cold. Next run: RLC and clock-gating registers logged around MES, and the
  GC idle sequence (SRM + clock gating) re-run after the teardown.
- **2026-11-12 20:28, 7c536595: re-running the idle sequence after MES changed nothing.**
  Clock-gating state (MGCG_OVERRIDE 0x40, CGCG_CGLS(_3D) 0x363f, SRM 0x3, CP_INT_CNTL
  0x3c0000) was identical before MES, while it ran, after the teardown and after the
  re-run. RLC_STAT only bounces (live status). The sticky change is GRBM_STATUS 0x382c ->
  0xa800382c (GUI_ACTIVE, CP_BUSY, ANY_ACTIVE) as soon as MES answers, with CP_STAT 0, and
  it lasts past the halt. Power was 28 -> 60 W, gfx 3.4 GHz, busy 100 %; the driver
  refused and the reset left the card cold. Next: name the busy CP block (CP_CPC_STATUS,
  CPC/CPF busy, GRBM_STATUS2/3, RLC_GPM_STAT) and watch GRBM_STATUS for 500 ms with MES
  running, after the queues are gone, and after the halt.
- **2026-11-12 20:32, 6c90468a: the stuck block is the GFX command fetcher.** When MES
  answers, CP_CPF_STATUS goes 0 -> 0x84000001 (CPF_BUSY, CPF_GFX_BUSY,
  POST_WPTR_GFX_BUSY) and GRBM_STATUS2 shows CPF_BUSY. CPC stays 0. GRBM stays busy for
  500 ms at each point: MES running, queues removed, MES halted. Power 56 -> 60 W;
  refused; reset cold. Reading: given gfx_hqd_mask 0xfe (as amdgpu does), MES posts a GFX
  wptr, but PFP/ME are halted (4c), so it is never consumed. Next: gfx_hqd_mask 0 until
  the GFX ring stage; the CP stays halted.
- **2026-11-12 20:37, f4265f28 (gfx_hqd_mask 0): MES pipe 1 never started, so the
  question went untested.** 500 µs after the start, pipe 1 sat at instr 0x1 with GP3 0,
  while pipe 0 was normal. Its HQD was still activated, and the wptr post wedged CPF
  (0xad000001) and CPC (0xa0010000). SET_HW_RESOURCES got no answer, the dequeue timed
  out, and 32 IVs arrived from client 0xa (SOC21 GFX) src 0. Power was 62 W; the driver
  refused and the reset left the card cold. The mes12.c change between runs was only the
  mask, which is used after the start, so the start is intermittent. Fix (next run): wait
  up to 100 ms for each pipe's firmware version, and refuse before any queue is made
  active.
- **2026-11-12 20:41, 0e5974ad: the start gate worked; MES pipe 1 failed to start again.**
  Pipe 0 was up at once, but pipe 1 had no firmware version after 100 ms (instr 0x1 → 0).
  The driver refused before any queue was made active, nothing wedged, GRBM stayed idle,
  and the card was proven idle at 14 W on the first sample. So MES running with no active
  queues lets the card idle; the 60 W came from queue state. Both failing runs, and none
  of the good ones, logged 32 IVs from client 0xa (SOC21 GFX) src 0 ring 169, data
  0x3f0126..0x3f017f. The source change since the last good run (6c90468a) cannot touch
  the pipe start. Next: re-run 6c90468a unchanged as a control; if pipe 1 fails there too,
  try a cold power cycle.
- **2026-11-12 20:44, control: known-good 6c90468a now fails the same way.** MES pipe 1 does
  not start (instr 0x1, GP3 0), with the same client-0xa IV burst; the HQD wedges CPF/CPC;
  62 W, refused, reset cold. Nothing changed on the box (uptime since the 17:14 boot, no
  kenvs, firmware shas unchanged). Something that survives the mode 1 reset changed between
  20:31 and 20:36, after about 15 resets. Note: at "started", GRBM_STATUS2 reads 0x100000
  in the failing runs against 0x4100000 in the good one. Next: cold power cycle, then
  6c90468a as the first run.
- **2026-11-12 20:53, 6c90468a, first run after a panel reboot: neither MES pipe started**
  (instr 0, GP3 0). 112 client-0xa src-0 IVs arrived in pairs. Read as GFX UTCL2 faults
  (gmc_v12 SRCID 0; addr = data0 << 12 | (data1 & 0xf) << 44), they are at 0x3f01NN000 and
  0xfffff01NN000 for NN 0x10..0x7f. The second range sign-extends into the uni_mes data
  segment (data_start 0xfffffffff0100000). So the MES firmware seems to fault on its own
  data before running. Power was 66 W, refused, reset cold. Next (diagnostic, with the
  start gate): log each pipe's PSP-programmed IC_BASE, MDBASE, bounds and MSCRATCH, and
  both hubs' fault status, before the start and on failure.
- **2026-11-12 20:59, 45267702: both MES pipes started (same boot where 6c90468a failed),
  so the start is intermittent, not stuck card state.** The PSP placed MES sanely: IC_BASE
  0x7f461d000/0x7f469d000 and MDBASE 0x7f5500000/0x7f5580000, inside its 50 MiB
  reservation, with 512 KiB bounds and no hub faults before MES. There were no client-0xa
  IVs this time. With gfx_hqd_mask 0 the CPF still stuck busy (0x84000001, 60 W), so the
  mask was not the cause. Linux's gfx_v12_0_cp_resume (async gfx ring, the default) sets
  the doorbell ranges and un-halts MEC and PFP/ME, idle with no rings, before
  mes kiq_hw_init starts MES; we started MES with them halted. Next (a07d1fdd): do the same
  before MES, halt them again after, and set gfx_hqd_mask back to 0xfe.
- **2026-11-12 21:05, a07d1fdd: pipe 1 failed to start again; the fault is pinned down.**
  When it failed, the GFXHUB held a VMID 0 fault: status 0x40b53, addr page 0x3f017f.
  That ties the client-0xa src-0 IVs (pages 0x3f0110..0x3f017f) to UTCL2 faults from the
  non-starting pipe. 0x3f01NN000 is 0xfffffffff01NN000 truncated to 34 bits, i.e. the
  pipe's own data-segment addresses (MDBASE window 0xfffffffff0100000, bound 512 KiB) going
  through GPUVM, as if its local data aperture were not in effect yet. Before the start,
  IC/MD bases are sane and no hub faults are latched. After a start, LOCAL_BASE0 reads
  0xf0100000 on both pipes. CP running before MES (CP_ME_CNTL 0xa000, MEC 0x3c000000,
  CP_STAT 0) and halting it again afterwards both worked. With MES failed, the card was
  proven idle at 16 W. Next: retry the start up to 3 times (halt + pipe reset + icache
  invalidate between attempts), each attempt logged.
- **2026-11-12 21:11, 4286a4fc: stage 4d PASSED, and the card idles.** Both MES pipes were
  up on attempt 1, so the retry was not exercised. All APIs returned status 1, there were
  14 CP EOP IVs (IH write path PASS) and no GFXHUB faults. GRBM_STATUS stayed 0x382c and
  CP_CPF_STATUS 0 through MES running, queue removal and the halt. The card was proven
  idle after stage 4 on the first sample: 14 W, 241 MHz, 10 % busy. The reset left it
  cold. So the hot idle came from starting MES with MEC and PFP/ME halted; the fix is
  amdgpu's cp_resume order. Stages 4a–4d are box-verified. Still open: the intermittent
  MES pipe start (root cause unknown; the retry hides it), seen in 5 of 9 runs between
  20:36 and 21:05.
- **2026-11-12 21:15–21:17, 4286a4fc, three repeat runs: all PASSED 4d, card idle and cold
  after.** At 21:15:06 pipe 1 did not start on attempt 1 (instr 0x1, GP3 0, GFXHUB fault
  0x40b53 at page 0x3f017f, 32 client-0xa faults); attempt 2 brought both pipes up, so the
  retry path is now proven on silicon. 21:15:51 and 21:16:36 started first time. Tally for
  4286a4fc: 4 runs, 1 first-attempt failure, all recovered. Logs on the box in
  /root/runs/20261112T2115{06,51}Z.log and 20261112T211636Z.log.
- **Stage 4e built (kenv hw.atrium_gpu.dispatch, runner stage `4e`, needs 4d).** While MES
  is up: one kernel compute queue (MEC1 pipe 0 queue 0, VMID 0, doorbell 0x6) built as
  gfx_v12_0_compute_mqd_init and mapped by MES ADD_QUEUE (map_legacy_kq, compute, sent to
  pipe 0; pipe 0's MES compute mask becomes 0xe so MES leaves that queue alone). The ring
  holds INDIRECT_BUFFER to the oracle's write_42 IB (generated at GART 0x43000 / out
  0x45000 by atrium-rdna4-oracle/examples/kmod_write42.rs into write42_ib.h), then
  RELEASE_MEM with an interrupt. Pass = fence seen and all 64 words 42 (the golden),
  then REMOVE_QUEUE and a register dequeue; the block is leaked, not freed, if the queue
  will not go inactive.
- **2026-11-12 21:26, 2ce97c75: stage 4e PASSED, the first compute dispatch on silicon.**
  MES started both pipes on attempt 1. ADD_QUEUE (compute) on pipe 0 ok in 50 us; the
  queue went active with doorbell 0x60000018; the fence 0x4e000001 came back 30 us after
  the doorbell (rptr = wptr = 0xc); all 64 output words were 0x2a, matching the oracle
  golden write_42.r9700.txt. No hub faults. The IH saw 19 EOP IVs, one on ring 4 (me 1
  pipe 0 queue 0, the dispatch's RELEASE_MEM interrupt). REMOVE_QUEUE (compute) ok in
  140 us, HQD inactive. The card was then proven idle (13 W) and the reset left it cold.
  Log /root/runs/20261112T212618Z.log. Stages 3 and 4a–4e are box-verified; next is stage
  5 (atrium_gpu_test, test_gpu_isolation).
- **Stage 5a built (kenv hw.atrium_gpu.attach=1 with psp_bootload; runner stage `5a`).**
  Attach runs stages 3–4e as one bring-up (smu.c `amd_si_attach`, using the new up/down
  halves `amd_ih7_up/down` and `amd_mes12_up/selftest/down`), proves idle with MES up and
  GfxOff allowed, and stays attached (no gpu/display children yet). A telemetry watcher
  every 5 s takes the GPU down and resets it if the hotspot reaches 95 °C or the card is
  busy with nothing queued three samples running. Detach (and shutdown): GfxOff
  disallowed, the write_42 dispatch again (proves MES survived GfxOff cycles), MES/IH/GART
  down, idle proven, mode 1 reset. PrepareMp1ForUnload is not sent: the mode 1 reset after
  it returns the card to post-POST, which is stronger. Also in this build, from the
  public MES sources: each MES pipe gets a zeroed 256 KiB MSCRATCH area programmed before
  every start (mainline mes_v12_0_enable clears it because stale contents made the
  firmware fault at activation; kenv mes_mscratch=0 turns it off), GART page 0 is left
  unmapped (the IH ring moved to 0x1000), and the log says which start attempt worked.
- **2026-11-12 21:38, 44649060: stage 5a refused a healthy card.** SMU up, GC idle proven
  (7 W), then "attach failed (5)" before the GART: the new end-of-start check read
  GB_ADDR_CONFIG, which reads 0 once GfxOff has powered GC down. Reset left the card cold.
  Fix: that check removed (only a failed SMU link fails the start); every attach failure
  now names its step. Log /root/runs/20261112T213813Z.log.
- **2026-11-12 21:44, 24879d6c: stage 5a PASSED: the driver stayed attached on silicon.**
  attach rc 0; MES started on attempt 1 (MSCRATCH zeroed and programmed; the "before
  start" dump reads 0 because it precedes mes_enable); write_42 PASS at attach; the first
  idle sample after MES was 52 W / 83 % busy, the second 13 W / 0 %, so the gate waited.
  Attached 60 s: every 5 s sample 13 W, gfx 0 MHz, mem 193 MHz, busy 0 %, hotspot 35 to
  32 °C. Detach: write_42 PASS again after 55 s attached (MES survived GfxOff), queues
  removed, MES and CP halted, idle proven (13 W), mode 1 reset left it cold; give-back and
  kldunload rc 0, no hub faults, stray 0. Open: ~6 W more than unattached (7 W) because
  memory clock stays at 193 MHz while MES is resident (look at later). Log
  /root/runs/20261112T214441Z.log. Next: 5b.
- 2026-11-12 22:00, 5b built. gmc12.c now sets up contexts 1–15 on both hubs as
  gfxhub_v12_0_setup_vmid_config does (48-bit VA, depth 3, block size 0, faults to the
  default page, no retry, no base until bound) and builds per-client page tables in the
  gfx12 format: PDB2/PDB1/PDB0/PTB in a 256 KiB VRAM pool at 92 MiB, PDEs VALID with BFS 9
  in PDB1 entries, system-page PTEs VALID|SYSTEM|SNOOPED|R|W|X, MTYPE NC, invalid PTEs
  EXEC|IS_PTE; per-VMID bind and flush with ack; GFXHUB fault latch read and clear.
  Self-test at attach (kenv vm_test, runner stage 5b): VMID 1 with its own table runs the
  oracle's write_42 through the kernel compute queue (IB packet VMID 1), then (B) the same
  shader aimed at a VA only VMID 0 maps (a poisoned victim page; must stay poisoned and
  latch a VMID 1 fault there), then (C) the output page unmapped and flushed, same IB
  again (page must stay poisoned, fault latched). Interrupts for VM faults stay off for
  now (5c wires fault IVs to the owning queue). Faulting writes land in the shared dummy
  page; the test reports and re-zeroes it (5c: a per-client dummy or discard).
- 2026-11-12 22:00, 5b run c7dac886 FAILED (one run, card reset cold, no panic, stray 0;
  log /root/runs/20261112T215929Z.log). Everything through the VMID 0 dispatch passed; then
  the VMID 1 IB fetch at 0x1_0000_1000 hung with no fence in 1 s and GFXHUB latched a
  VMID 1 read fault there (status 0x1009ba: WALKER_ERROR 5, MAPPING_ERROR, CID 4; IV
  client 0xa vmid 1). Cause: I applied amdgpu's translate_further settings, but
  gmc_v12_0 sets translate_further only for GC 12.1. GC 12.0.x runs without it: no BFS
  in PDB1 entries, L2 bank select 9 / BigK fragment 6. The walker rejected the BFS 9
  PDE. Fix: translate_further is now a per-GC-version row field (false for 12.0), used
  for both the L2_CNTL3 values and the PDE format.
- 2026-11-12 22:10, 5b run a937a7a2 FAILED the same way (log /root/runs/20261112T220611Z.log):
  the same status 0x1009ba at the IB page, so translate_further was not the cause (the
  change stays: it is what amdgpu does on GC 12.0). Next kmod is diagnostic. It reads back
  the CONTEXT1 registers and L2_CNTL*, logs every level of the walk, decodes the fault by
  gc_12 field names, and tries four layouts in one run, each with a fresh queue: the
  amdgpu 4-level table in VRAM, a flat depth-0 table (the VMID 0 GART path, on VMID 1),
  the 4-level table in system memory, and the 4-level table with IS_PTE on the leaves.
  5b passes only on the amdgpu layout; the others show where the walker disagrees.
- 2026-11-12 22:15, 5b diagnostic run cb679b38 (log /root/runs/20261112T221309Z.log) found
  it. Same CONTEXT1 setup (read back: CNTL 0x3aaa807, depth 3, no retry, range 0..2^36-1),
  same PDEs; only bit 63 on the leaf PTE differs. Without IS_PTE on the leaf the walk
  faults (WALKER_ERROR 5 with tables in VRAM, 4 in system memory); with it, write_42 ran
  through VMID 1's own four-level table (64 x 42, fence in 20 µs, no fault), and the flat
  depth-0 table (GART-style PTEs, which carry IS_PTE) also passed. Valid leaves now always
  carry IS_PTE. Isolation held: the write to the VA only VMID 0 maps latched a VMID 1 TCP
  write fault at the victim page (status 0x141152) and the victim stayed poisoned. But
  the faulting wave then stays stuck (rptr = wptr, no fence, GRBM busy) instead of
  finishing on the dummy page. Next kmod: B and C pass on "fault latched for VMID 1 at
  the page, target untouched, queue recovers", where recovery kills VMID 1's waves with
  SQ_CMD (gfx_v11 soft recovery; gfx12 amdgpu has none) and waits for the fence. Only the
  four-level VRAM layout runs.
- 2026-11-13 01:20, **stage 5b PASSED** (e0bed369; log /root/runs/20261113T011936Z.log). VMID 1
  with its own four-level VRAM table (IS_PTE leaves): (A) write_42 64 x 42, fence 20 µs, no
  fault; (B) a write to a VA only VMID 0 maps latched a VMID 1 TCP write fault at the victim
  page (0x141156), the victim stayed poisoned, the stuck wave was killed with SQ_CMD and
  the queue fenced and went idle; (C) after unmap + VMID 1 flush, the revoked page latched
  a fault (0x141050) and stayed poisoned, recovered the same way. Then attached 30 s at
  13 W (gfx 0 MHz, mem 193 MHz, 0 % busy), VMID 0 dispatch PASS at detach, idle proven,
  mode 1 reset cold; give-back and kldunload rc 0, stray 0. Notes for 5c: no-retry faulting
  writes did not appear in the dummy page (dropped, so no cross-client channel there); two
  IVs from client 0xa with src 0xef (data 0x580000, 0x80 / 0x82) came with the B fault and
  are not yet decoded; the fault IV (client 0xa src 0, data = page, vmid) is the hook for
  "only the faulting queue's fd sees device-lost". Next: 5c.
- 2026-11-13 01:40, 5c split. Step 1 (5c-1) proves MES user queues on silicon from the
  kernel before the fd/kqueue interface (step 2) goes on top. Built: two processes, each
  with its own four-level VM and one compute user queue added with a plain ADD_QUEUE
  (mes_userq_map: process and gang context pages in the GART, quanta 10 ms / 1 ms, NORMAL,
  page-table base, VA 0..2^36-1 pages, vm_context_cntl from CONTEXT8_CNTL); the MQD is the
  user-queue form of compute_mqd_init (no PRIV/KMD, ring/EOP/rptr/wptr at VAs in the
  process's VM), wptr page aliased in the GART for MES; doorbells 0x20/0x22 (userqueue
  range). Both map write_42 at the same VAs onto their own pages. Pass: both fence, each
  out page all 42, different MES VMIDs (8-15, read from the HQDs), no HQD active after
  REMOVE_QUEUE. Runner stage 5c1 (5b's test runs first).
- 2026-11-13 01:35, 5c-1 run bdddc2dc (log /root/runs/20261113T013353Z.log): 5b PASS again;
  both MES user queues added, both fenced, both out pages all 42 from the same VAs onto
  their own (differently poisoned) pages, no faults, both removed cleanly. Failed only
  the VMID check: right after ADD_QUEUE only process 0 was resident (me1 pipe 1 queue 0,
  VMID 8); MES maps a user queue onto an HQD when its doorbell brings work. Fix: read the
  VMIDs again after both ran (queues stay mapped until REMOVE_QUEUE).
- 2026-11-13 01:38, **stage 5c-1 PASSED** (be750894; log /root/runs/20261113T013722Z.log).
  5b PASS again; two MES user queues in their own VMs at the same VAs both fenced with
  64 x 42 on their own pages; after both ran MES had them on two HQDs (me1 pipe 1 queue 0
  VMID 8, me1 pipe 0 queue 1 VMID 9); no faults in the user-queue phase; both removed,
  no HQD left. Attached 30 s at 13 W, dispatch PASS at detach, mode 1 reset cold, stray 0.
  Next: 5c-2, the queue fd / kqueue / doorbell-mapping interface on top.
- 2026-11-13 02:20, 5c-2 split. **5c-2a** puts the client node on silicon: the gpu module
  (atrium_gpu_amd.ko) attaches as the base's child when kenv `hw.atrium_gpu.client=1`, and the
  unchanged Rust front-end runs over a silicon backend (si_client.c): VM fds on kernel VMIDs 1–7
  with their own four-level tables (5b), System BOs (VRAM BOs wait for 5d), compute SUBMIT, and
  the IH ring's IVs routed to the front-end (ih7.c consumer in the interrupt thread). As an
  interim path SUBMIT runs on the kernel compute queue (4e/5b: VMID 0 ring, IB under the VM's
  VMID, fence in VMID 0, so a client cannot forge its completion); the front-end retires a
  signalled submit only when that fence passes. UTCL2 fault IVs fail the faulting submit (EIO)
  and the watchdog stops it: wave kill for the VMID, then the fence (5b), else the queue is
  mapped afresh. GfxOff stays off while any VM exists. Userspace test tests/si_client_test.c
  (static cross-build, scripts/r9700/build-si-client-test.sh; IB from the oracle,
  examples/si_client_w42.rs, patched for kernel-chosen VAs): dispatch with kqueue completion,
  two VMs at the same VAs, a cross-VM write that must fault with EIO and leave the other VM's
  page alone, recovery, refusals. Runner stage 5c2. **5c-2b** then moves SUBMIT onto MES user
  queues per the 2026-11-12 decision (queue fd = MES user queue, doorbell mapping, device-lost
  on the queue's fd), after which client work no longer runs on the kernel queue.
- 2026-11-13 02:00, 5c-2a run 4f9c4f21 (log /root/runs/20261113T020027Z.log): the client node
  came up on silicon (/dev/atrium-gpu0, amd-silicon backend, kernel queue at GART 0x70000).
  si-client-test 9 of 11: dispatch with kqueue completion in 0 ms; two VMs at the same VAs each
  64 x 42 on their own page; the cross-VM write faulted (TCP, VMID 4, write, VA 0x10002000),
  the fault IV failed the submit with EIO, the watchdog stopped the queue (wave kill, fence
  after 100 us) and the other VM's page kept its poison; the other VMs then ran clean.
  Failures were the test and an errno, not the hardware path: (1) the faulted VM's next job
  reused the syncobj that had failed, whose EIO is sticky by design (ABI §5.6), so its wait
  returned at once; the test now gives it a fresh syncobj. (2) a VRAM BO was refused with
  EDQUOT (0 % of no VRAM) instead of EOPNOTSUPP; the front-end now refuses VRAM BOs with
  EOPNOTSUPP when the device has no VRAM heap. Idle with the client node attached: 7 W
  (GfxOff allowed while no VM exists). Detach clean, mode 1 reset cold, stray 0.
- 2026-11-13 02:07, **stage 5c-2a PASSED** (c540be71; log /root/runs/20261113T020625Z.log).
  si-client-test 11 of 11: dispatch with kqueue completion; two VMs at the same VAs on their
  own pages; the cross-VM write faulted (TCP, VMID 4) and failed only that submit (EIO), the
  other VM's page untouched; the faulted VM (fresh syncobj) and the others then ran clean;
  graphics, VRAM BOs and user-mode queues EOPNOTSUPP. vm_faults counts fault IVs (2 for the one
  event). Idle with the client node attached 7 W; detach clean, dispatch PASS at detach, mode 1
  reset cold, stray 0. Next: 5c-2b, client work on MES user queues behind queue fds.
- **2026-11-13, 5c-2b step 1 first run: FAIL (13/21), box left busy.** `6e5aafbf`, log
  `20261113T022617Z`. Every user queue faulted as the CPF fetched its ring (client CPF,
  PERMISSION_FAULTS 0x8, RW 0): the ring PTE was read-only without EXECUTABLE, which a CP
  fetch needs (5c-1 mapped every page RWX). No user-queue job ran, so EOP routing by doorbell
  is untested (the EOPs seen, doorbells 0x2/0x3/0xb, were other queues'). The fault was
  misattributed (kernel-queue VMID logic), so jobs timed out. At close, wave kill did not
  help a CPF fault; MES refused REMOVE_QUEUE (status 0x8100030100000000) for the three
  mapped queues, the driver leaked them as designed, detach/unload got EBUSY and the card
  sat at 62 W, 3.4 GHz busy until a reboot. Fixes: ring/queue pages executable; a fault on
  a MES VMID fails that queue (EIO, later submits refused); close resets a wedged HQD
  (CP_HQD_DEQUEUE_REQUEST 2) before REMOVE_QUEUE and retries once after a refusal. Last rung
  (Shankar, 2026-11-13: reset first): if MES still keeps a queue, the card gets a mode 1
  reset and bus mastering goes off for good (`amd_si_lose`), every client queue fails with
  EIO, and the queue's memory is freed, so detach proceeds and the card never sits hot.
- **2026-11-13, stage 5c-2b step 1 PASSED (21/21).** `483b4baf`, log `20261113T023850Z`.
  Queue fds on MES user queues end to end: write_42 on a queue of its own (twice, out_seqno
  from 1), two VMs with a queue each at the same VAs, two queues in one VM, a queue fd passed
  over SCM_RIGHTS to a child that submits, a close in flight (cancelled; the VM then runs on a
  new queue), and all refusals. Every ADD_QUEUE and REMOVE_QUEUE returned ok (a close with
  work in flight: wave kill, fence, REMOVE ok); 0 VM faults; 12 BOs deferred behind user
  queues and all 12 reaped; attached idle 13 W; detach proven idle, card cold after reset.
  EOP routing by doorbell did not match: every user-queue EOP's src_data[0] named no queue
  ("routed 0"), and completions were retired by the check-all fallback (IV-driven, poll 0).
  Next: decode what a MES user-queue EOP carries (ring_id / me-pipe-queue) and key on it,
  then step 2.
- **2026-11-13, stage 5c-2b step 2 PASSED (29/29).** `22191091`, log `20261113T024533Z`.
  EOP routing by INT_CTXID works: each user queue's EOP carries src_data[0] =
  0x1000000 | doorbell (0x1000020..0x1000026) and retires only that queue. A faulting queue's
  work fails with EIO at once, the queue refuses more, is evicted (wave kill, fence, REMOVE
  ok) and other VMs run on; the VM runs clean on a new queue. A queue hung in WAIT_REG_MEM
  (65 W, 100 % busy while hung) fails with EIO after 5049 ms (hang_ms 5000); its HQD reset
  (DEQUEUE_REQUEST 2) went inactive in 10 us and REMOVE_QUEUE was ok; then 7 W idle. No
  REMOVE refused, no last-rung reset; vm_faults 1, hangs 1, 16 deferred / 16 reaped; detach
  clean, card cold. The remaining unrouted EOPs (src_data 0x20000002/3/b) are MES's own
  pipes; they should not count as misses. Next: step 3 (user mode: mmap of ring, wptr and
  doorbell from the queue fd, revocation), then step 4 (the free rule).
- **2026-11-13, stage 5c-2b step 3 built (box run pending).** User-mode queues
  (`USER_MODE`, root only for now): `QUEUE_MAP2` ('A',82, v2 layout plus a proposed
  `out_fence_gpu_va`) and `fo_mmap` on the queue fd map the ring, the writeback page and
  the queue's own doorbell page (BAR page 2 + slot; page 1 is MES's aggregated doorbells,
  registered fictitious at MES init) through one managed pager object. Ring and writeback
  are kpi `RamPages` (patch 0012: wired, managed, object-less pages a mgtdev pager may
  insert); the last close revokes every mapping first, then removes the queue. Writeback
  page: rptr report, wptr, fence, emitted; the CP's rptr is a fetch pointer (a faulted IB
  showed it past its RELEASE_MEM), so the user-mode hang clock is fence short of emitted,
  or rptr short of wptr, with neither moving for hang_ms. Lost queues: QUEUE_MAP2 EIO, no
  new pages mapped; mappings already made stay until close (the queue is off the GPU, its
  doorbell page belongs to no one else). Cleanups: MES's own EOPs (0x20xxxxxx) counted
  apart, not as unrouted; `vm_faults` counted once per fault (it was counted in both
  si_client.c and amd_fault_handler); the dummy-page line says whether a write landed.
  Test 9 in si-client-test (the step-1 user-mode refusal is gone).
- **2026-11-13, stage 5c-2b step 3 PASSED (42/42).** `bd51958f`, log `20261113T031144Z`.
  write_42 rung from user space twice on one ring (fence 1 then 2 in 1 ms, rptr/wptr 12 then
  24), so a doorbell on its own BAR page outside CP_MEC_DOORBELL_RANGE works under MES.
  All seven refusals held; after close the ring and the doorbell SIGBUS (pager read error).
  A user ring stuck in WAIT_REG_MEM (66 W, gfx busy 100 %) was lost after 5251 ms: waves
  killed, HQD reset inactive in 90 us, REMOVE ok; other VMs ran on and the VM ran clean on
  a kernel-mode queue. Steps 1/2 checks passed again (hang EIO after 5039 ms). vm_faults 1
  (counted once), hangs 2, grants 2 / live 0; unrouted EOPs 1 (src_data 0x18000000 once at
  attach, before any queue), MES own 54. Idle 7 W, detach clean, card cold. Next: step 4,
  the free rule (MES suspend/resume before freeing a BO of a VM with user queues).
- **2026-11-13, stage 5c-2b step 4 built (box run pending): the free rule.** A BO's last
  close clears its PTEs and flushes the VM's kernel VMID and every MES VMID (as before);
  then each user queue of those VMs is preempted once: MES SUSPEND of its gang with a fence
  in the kernel's MES block (never client memory), wait for it (2.1 s), RESUME. Proven VMs
  free the BO at once; VMs whose queues could not be suspended (lost, leaked, or SUSPEND
  without a fence) keep the old rule (the BO waits until they have no queues). Test 10.
  Also: `out_fence_gpu_va` adopted into ABI v2 as 2.2 (advisory, client-written; never a
  free or signal point; §5.9). RamPages follow-ups: a non-contiguous path for larger rings,
  a review of the managed-flag change against vm_page locking and invariants, a leak
  counter.
- **2026-11-13, stage 5c-2b step 4 PASSED (47/47); 5c-2b done.** `58c1881e`, log
  `20261113T032103Z`. BOs of VMs with live user queues are freed at their close: 21
  preemptions (SUSPEND 70-200 us, RESUME 100-140 us, suspend fence landed at once), 0
  failed, isolation `deferred 0 / reaped 0` (step 3: 19 / 19). A BO closed under a queue
  stuck in WAIT_REG_MEM was freed at once too (MES suspends a CP wait); the queue was still
  lost after hang_ms. Steps 1-3 passed again; SIGBUS children no longer dump core. Idle 7 W,
  detach clean, card cold. Open: the unrouted EOP count rises with the preemptions (1 to
  22) while only two are logged (rate limit); the SUSPEND/RESUME EOPs need identifying and
  counting as MES's own. Next: 5d (VRAM).
- **2026-11-13, stage 5d built (box run pending): VRAM.** The base starts the VRAM
  allocator (vram.c) on silicon after attach, over `[128 MiB, lowest PSP reservation)`
  rounded to 2 MiB: below is the driver's own fixed area (PSP 64, IP fw 68, SMU 84, GART
  88, page-table pool 92 MiB), above it the PSP's reservations (FB_FW_RESERV_ADDR[_EXT],
  now kept in the softc) and the top-of-VRAM areas amdgpu also reserves; with no
  reservation reported, the top 1 GiB stays out. Silicon need not wipe VRAM at a reset, so
  the whole range starts dirty (1 GiB pieces) and is handed out only as the scrub clears
  it. The scrub is CP DMA (DMA_DATA fill, SRC_SEL DATA, DST through the L2, CP_SYNC) on the
  kernel compute queue's own ring, so under VMID 0 at MC `fb_start + offset` (system
  aperture), 256 MiB per fence, only when the queue is idle between client submits, and
  checked against the queue's reset generation so a reset never passes a range unscrubbed.
  The engine registers only after a self-test (a BAR0 pattern on the range's first two
  pages: the fill must zero the first and leave the second). VRAM BOs map with VRAM PTEs
  (FB physical, no SYSTEM/SNOOPED), only inside the allocator's range; caps report the
  range as the device heap. Test 11 (VRAM BO reads zero, a fill reads back through a CP
  DMA copy, CPU read refused, freed BO scrubbed, the next BO reads zero); test 6's "VRAM
  refused" check is gone. Also: the first four distinct unrouted EOP `src_data[0]` values
  are counted and logged at queue close, to identify the SUSPEND/RESUME EOPs.
- **2026-11-13, stage 5d PASSED (53/53).** `a22a43de`, log `20261113T033700Z`. PSP
  reservations 50 MiB at 0x7f3e00000 and 4 MiB at 0x7d6c00000 (ext); gmc VRAM 32640 MiB at
  MC 0x8000000000, FB offset 0. Allocator range 0x8000000-0x7d6c00000 (31980 MiB); the
  ~400 MiB between the two reservations stays unused. Self-test at 0x8000000 (MC
  0x8008000000) PASS; the initial scrub of 31980 MiB took 410 ms (~78 GB/s, 128 fills, no
  idle waits, 0 failed). Test 11: a new VRAM BO reads zero, a fill reads back, CPU read
  refused, the freed BO scrubbed in 20 ms, the next BO reads zero. Steps 1-4 passed again.
  Unrouted EOPs identified: apart from 0x18000000 once at attach, they carry a bare user
  queue doorbell (0x20/0x22/0x26, no 0x1000000 tag) and track the free-rule preemptions:
  MES's SUSPEND/RESUME EOPs, to be counted as preemption EOPs. Idle 7 W, detach clean, card
  cold. Next: 5e (real-shader test variants).
- **2026-11-13, stage 5e step 1 built (box run pending): gpusim's compute ops as real
  shaders.** `atrium-rdna4-oracle/examples/si_ops.rs` builds COPY, INC and FILL (64
  threads, dst[i] = src[i], src[i] + 1, value; params in user SGPRs s[0:4]) and one shared
  IB with a derived patch table (`tests/si_ops.h`). si-client-test 12 runs each from a System
  and a VRAM source. The acceptance suites (`atrium_gpu_test`, `test_gpu_isolation`) still
  use the old ring SUBMIT, SIM kernels, draws, display and reset, none of which exist on
  silicon; how they run there is an open choice (dual-mode recommended). Also: bare
  user-queue doorbells in an EOP's `src_data[0]` are counted as MES preemption EOPs.
- **2026-11-13, stage 5e step 1 PASSED (60/60).** `1b62fe61`, log `20261113T035017Z`. COPY,
  INC and FILL as real shaders, each from a System and a VRAM source: 0/64 wrong every
  time. Preemption EOPs now counted as such (26 = the 26 free-rule preemptions); unrouted
  stays at 1 (0x18000000 at attach). Tests 1-11 passed again; idle 7 W, detach clean, card
  cold. Decided (Shankar): gpusim gets queue fds too, both acceptance suites move to queue
  fds and the old ring SUBMIT retires.
- **2026-11-13, stage 5f built (box run pending): queue fds everywhere, ring SUBMIT
  retired.** gpusim gets queue fds: a kernel-mode queue fd runs its blob on the shared
  engine queue in its VM (`rs/uqueue.rs`, `SIM_SLOT`), with a gfx family
  (`ATRIUM_GPU_QUEUE_FAMILY_GFX`, gpusim only; silicon EINVAL); USER_MODE stays silicon
  only. The v1 ring SUBMIT ('A',4) is gone from the ABI and the client node (ENOTTY;
  si-client-test 6 checks it). `atrium-gpu-rs` `Vm::submit`/`submit_deadline` keep their
  signatures and run the ring BO as a blob on a per-VM, per-engine queue fd (gfx falls
  back to compute where there is no gfx family), so frescod, atrium-gpu-app and the bins
  need no change. `atrium_gpu_test` and `test_gpu_isolation` use queue fds only and detect
  silicon (no GRAPHICS feature): there gfx work runs on compute, DMA_DATA uses the copy
  control word, the SIM INC kernel is the real INC shader, and the gpusim-only parts
  (draws, QUEUE_MAP, display, GPU_RESET, shared-queue deferral, watchdog and fault
  counters) print SKIP with their si-client-test counterpart. On silicon the isolation
  suite runs part A, breaks 1 (B is never blocked by A's parked work) and 5, F (VRAM
  scrub) and G (quotas). Also written into the ABI header: USER_MODE queues are only for a
  trusted renderer's own path, never an app or a per-client renderer (Shankar agreed).
- **2026-11-13, stage 5f on gpusim: suite ALL OK (28), isolation 82/82** (cloud amd64
  VM, TCG, queue-fd kmods). First run failed 9 + 11 checks: the suites' synchronous
  helper waited on a syncobj, but on gpusim the blob is the ring and a syncobj signals
  only from an interrupting EOP the ring itself carries, so plain rings never signalled
  (`EAGAIN` from SYNCOBJ_WAIT after the work had run). The helpers now submit without a
  syncobj on gpusim, as the old SUBMIT did; on silicon the kernel ends every blob with
  its own EOP, so they wait on one there. Runner: `gpu-stage-run.sh
  <pci>,<gpu>,<si test>,<suite>,<iso> 5f` runs si-client-test, then
  `/root/atrium-gpu-test` and `/root/test-gpu-isolation`.
- **2026-11-13, stage 5f on the box (a0597b2d): si-client-test 60/60; both suites
  FAILED.** `atrium_gpu_test`'s gfx test wrote gpusim's 6-dword RELEASE_MEM; gfx12's
  has 7 body dwords (the last is INT_CTXID). The short packet at the end of the IB
  wedged the CP (rptr 0, GPU busy), MES refused REMOVE_QUEUE, and the driver fell back
  to a mode 1 reset. Every later call failed ENXIO, so both suites cascaded into
  failures. Findings: (1) a client's malformed packet can force a whole-GPU reset
  (hostile-PM4 gap); (2) after the reset the device stays lost until reattach, and the
  reset path leaks bus resources at detach; (3) an unrouted EOP with context 0x4000020
  was logged.
- **2026-11-13, fixes for the next 5f run (gpusim: suite ALL OK, isolation ALL OK).**
  The suites emit the real gfx12 RELEASE_MEM on silicon (`emit_eop`); other
  silicon-path packets (WRITE_DATA, WAIT_REG_MEM, DMA_DATA, the si_ops shaders) were
  checked. Both suites stop at the first device loss (a fresh VM_CREATE fails ENXIO)
  instead of cascading. Also settled from the GPU security review: every ctl-node ioctl
  checks PRIV_DRIVER; a per-uid cap on live queues (`isolation.queue_limit`, 32,
  EDQUOT); GPU W^X: `BIND_EXEC` (needs `READONLY`) and `isolation.gpu_wx`. With it set,
  only EXEC-bound pages are executable on silicon, and a user queue's writeback and EOP
  pages lose X. The default stays 0 until the box shows which fetches need X.
  si-client-test 13 sets it, runs code and IB bound EXEC, checks that a jump into a
  read-write data BO faults (EIO), and probes an IB without X (informational).
- **2026-11-13 05:02, stage 5f on the box (05fdaebf): si-client-test 61/63; suites not
  run (device lost).** Tests 1-11 passed again. Test 13 set `gpu_wx`, which also took
  X off the user queue's writeback and EOP pages. The queue's first job was lost to a
  fault within 8 ms (counter only, no fault line logged; rptr report 0xc, no fence).
  Its HQD stayed active through the wave kill and HQD reset, MES refused REMOVE_QUEUE
  (status 0x8100030100000000), and the driver did a mode 1 reset. Both suites then
  stopped at their first VM_CREATE (ENXIO), as now intended. Detach was clean and the
  card cold, but the reset path again leaked 1 MSI vector and memory resources. The
  unrouted EOP tag was 0x4000026 with this queue's doorbell 0x26; the a0597b2d run
  had 0x4000020 with doorbell 0x20. So it is the failing queue's own EOP, tagged
  0x04000000 | doorbell. Conclusion: gfx12 needs X on a user queue's writeback/EOP
  pages, and a CP-side fault leaves a queue MES cannot remove (open, with the
  hostile-PM4 reset). Fix: `gpu_wx` is now bits: 1 = client BOs X only where bound EXEC;
  2 = no X on the queue's pages (diagnostic only). Test 13 uses bit 1 and no longer
  probes an IB without X.
- **2026-11-13 05:08, stage 5f on the box (955528b9): si-client-test 64/64; suite: all
  silicon tests pass but va_reuse; isolation stopped after Part A step 6 (GPU reset).**
  Test 13 (W^X, `gpu_wx` = 1) passed: code and IB bound EXEC run with data pages
  without X, and a jump into a read-write data BO faults (EIO). That queue came off
  cleanly (wave kill, fence landed, REMOVE_QUEUE ok) and the VM ran on. `va_reuse` ran
  out at bind 6656. Client VMs took their tables from the 5b test pool: 4 slices of 16
  tables, so 13 leaf tables, 6656 pages (26 MiB) per VM and only 4 client VMs at once.
  Isolation steps 4/5 have VM B DMA-copy from a VA it does not map. The CP-side fault
  lost B's queue, and at its close the HQD stayed active through the wave kill and HQD
  reset. MES refused REMOVE_QUEUE (status 0x8100030100000000) and the driver reset the
  GPU. This is the third wedge with this signature. All three were faults raised by the
  CP itself: a truncated packet, an EOP write without X, a DMA from an unmapped VA.
  Shader-side faults (stores, instruction fetch) recover cleanly. The fault lines were
  missing: the client-fault decode shared a 5/s log budget.
- **2026-11-13, fixes for the next run.**
  - Client VMs take each page table as a CPU-visible page from the VRAM allocator
    (`AMD_VM12_4L_HEAP`, up to 192 tables: the whole 256 MiB BO window plus queue
    pages, under a per-VM sx lock). The allocator's part inside BAR0 (128-256 MiB) is
    now marked visible for them; ordinary allocations go above it first.
  - Every VM fault batch logs a line (VMIDs, address) and the decoded fault status
    (client CPF/CPC/SQC...), on its own 10/s budget.
  - The HQD reset also writes SPI_COMPUTE_QUEUE_RESET, as amdgpu's
    `mes_v12_0_reset_queue_mmio` does. If REMOVE_QUEUE is still refused, the driver
    sends MES's own queue reset (MES_SCH_API_RESET, reset_queue_only, by doorbell) and
    tries REMOVE once more; only then does it reset the GPU. Isolation steps 4/5 are the
    reproducer.
- **2026-11-13 05:18, stage 5f on the box (a4073d89): si-client-test 64/64; suite ALL OK
  (va_reuse fixed); isolation again stopped after Part A step 6.** The new fault decode
  shows the difference:
  - test 7's store is client TCP and test 13's jump is client SQC (inst); both recover
    with a wave kill and REMOVE_QUEUE.
  - Isolation steps 4/5 (B's DMA_DATA from a VA its VM does not map) fault in client
    **CPG** (RW 0, PERMISSION_FAULTS 0x3) on VMID 8. That HQD stays active through
    the dequeue reset (now with SPI_COMPUTE_QUEUE_RESET), REMOVE_QUEUE (status
    0x8100030100000000) and MES's RESET (0x8100080000000000), so the driver reset the
    GPU.

  All four 5f wedges were CP-side faults from client packets, not a pipe problem.
  CP_DEBUG.CPG_UTCL1_ERROR_HALT_DISABLE was already set at gfx init. After the
  reset, 2 scrubs failed (40 KiB dirty). The allocator's visible part was 256 MiB.
  Fix for the next run: one more rung before the GPU reset, amdgpu's
  `mes_v12_0_reset_compute_pipe_mmio`. It holds the queue's MEC pipe in reset, forces
  every HQD on it inactive, releases the pipe, then retries REMOVE_QUEUE. Every queue on
  that pipe is lost (EIO), not the whole card.
- **2026-11-13 05:28, stage 5f on the box (a652163f): si-client-test 64/64; suite ALL OK;
  isolation again stopped after Part A step 6.** The CPG fault ladder ran in this order:
  dequeue reset (still active), REMOVE_QUEUE refused (…0301…), MES RESET refused
  (…0800…), REMOVE refused (…0303…), MEC pipe reset. The pipe reset **made the HQD
  inactive** ("not mapped"), but REMOVE_QUEUE was still refused (…0303…), so the driver
  did a mode 1 reset. After it, 4 scrubs failed with ENXIO and those pages were kept
  back. Next: reset the pipe first, as soon as the dequeue reset fails and before MES
  is asked anything, so MES never sees the refused REMOVE and RESET; MES RESET becomes
  the last rung.
- **2026-11-13 05:35, stage 5f on the box (647da1b1): si-client-test 64/64; suite ALL OK;
  isolation ran to the end with 5 FAILs (Break 1 and four Part F checks); no mode 1
  reset during the run.** With the pipe reset first, REMOVE_QUEUE succeeded for the
  CPG-faulted queue, but MEC pipe 1 stayed dead afterwards: CP_CPC_BUSY_STAT 0x840,
  and MES answered ADD_QUEUE ok for later queues on that pipe without ever mapping
  them, so their work never ran. GC sat busy at about 61 W until detach, whose
  designed mode 1 reset left the card cold.

  **Interrupts were not in use.** The card has one MSI message and no MSI-X. A detach
  through the reset path (04:35) never released the vector, so every later attach
  fell back to polling the IH ring every 10 ms, quietly; the suite's irq test skipped
  itself because it only knew MSI-X. Fixes for the next run:
  - every detach path, including the lost-GPU one, releases the IH vector;
  - a lost vector prints "ih: WARNING: ... polling the ring every 10 ms ... (reboot
    to recover)", and on silicon GET_IRQS reports the IH ring's vector and count;
  - atrium_gpu_test's irq test accepts MSI and fails on silicon in poll mode.
  The box was rebooted at 05:44 (user's go) to get the vector back.

  Pipe and CP-error fixes for the same run:
  - after a MEC pipe reset the driver enters RLC safe mode, re-arms the pipe's start
    PC (CP_MEC_ME1_PIPEn_PRGRM_START) and waits up to 100 ms for the PC to move,
    logging PC and CP_CPC_BUSY_STAT before and after;
  - CP error interrupts (bad opcode 0xb7, privileged register 0xb8, privileged
    instruction 0xb9) are enabled per user queue and lose that queue;
  - a stuck HQD logs its rptr/wptr and the CPC/CPF status registers;
  - unrouted IVs log client, source, ring, VMID and src_data[0] (still unexplained:
    EOP tags 0x04000000|doorbell from the faulting queue, and 0x18000000).
- **2026-11-13 05:52, stage 5f on the box (fdadff06): si-client-test 64/64; suite ALL OK;
  isolation 12 FAILs. Interrupts are back:** "ih: MSI, 1 vector", 300 interrupts,
  completions "after 0 ms", and detach released the vector. The MEC pipe reset made
  things worse:
  - step 7's CPG fault (VMID 8, pipe 1) got its pipe reset. The HQD went inactive, but
    CP_CPC_BUSY_STAT stayed 0x4 and the pipe's PC came back at 0x4198, not the start
    0xc00;
  - the next test's queue on pipe 0 (VMID 9, no fault of its own) never fetched, so
    pipe 0 was reset too. That killed the kernel queue (MEC1 pipe 0 queue 0), so every
    later VRAM scrub failed (scrub_failed 43, 33.5 GB dirty), and Parts F and G hit
    ENOMEM;
  - at detach, the kernel queue's self-test got no fence, GC was busy at about 69 W,
    and the mode 1 reset left the card cold.
  The CP error interrupts never fired. Only one unrouted EOP was seen, 0x18000000.
  Conclusion: across two runs a pipe reset never recovers the MEC. Proposed instead:
  drop the pipe reset; when a CP-faulted queue won't stop, do a mode 1 reset and
  re-initialise in the kernel (decision pending). Log: branch
  claude/project-thread-33aauq, docs/r9700-runs/20261113T055218Z-5f-fdadff06.log.
- **Fix for the next run: reset and re-initialise the GPU for a queue that will not
  stop** (Shankar's decision, 2026-11-13). The MEC pipe reset is gone. When a user
  queue's HQD stays active after its dequeue reset (a CP-side fault), MES is not asked
  to remove it; the driver resets and re-initialises the card instead:
  - the client side fails every queue's work (EIO) and lets go of its kernel queue,
    the IH consumer and the VRAM scrub engine;
  - `amd_si_reinit` does the mode 1 reset with bus mastering off, then frees the old
    MES, IH and kernel-queue memory without touching the hardware;
  - it turns bus mastering back on and runs the attach sequence again: PSP firmware
    load, SMU start and idle proof, GART, GFX, IH (a fresh MSI vector), MES, the
    dispatch self-test and the idle proof;
  - the client side opens a new kernel queue and re-registers the scrub engine (the
    failed scrubs are retried).
  Queues and VMs that existed at the reset stay lost until their fds close: their slots
  and VMIDs stay taken, so nothing new shares them, and their calls fail with EIO.
  New VMs and queues run on the new card. The doorbell BAR, with its fictitious user
  doorbell pages, carries over to the new MES, because old fds may still map them. At
  most 3 re-inits in 10 minutes; after that the GPU stays lost until the driver is
  reloaded. A failed re-init also leaves it lost, as before. gpusim does not run this
  path (both suites ALL OK there as a regression check).
- **2026-11-13 06:31, stage 5f on the box (ce098609): the box hung about 3 minutes into
  the run**, near isolation's step-7 CPG fault, where the first GPU re-init would run.
  ssh stopped answering and the box did not reboot. Before the run:
  - the 06:04 reboot into Ubuntu was Atrium's own fallback (/etc/rc.d/atrium_fallback),
    which re-arms on every boot; atrium-stay was run again at 06:31;
  - the box was booted once into Atrium (BootNext 0005) at 06:30.
  The log on Atrium's disk (read from Ubuntu, read-only) shows what happened. The re-init
  ran: mode 1 reset, sOS, TOC, 19 IP firmware loads and AUTOLOAD_RLC all went fine.
  It then gave up on "RLC autoload NOT complete" (ETIMEDOUT). That message also
  appears at every healthy attach, where it is ignored: the autoload completes once
  the SMU enables its features. So the re-init failed on a healthy card, did a second
  mode 1 reset and left the GPU lost. The last line on disk is 06:32:28; ssh died about
  06:34. Most likely cause of the hang: the detach after the suites. Client detach
  called `amd_ih7_set_consumer` on the IH pointer that the failed re-init had set to
  NULL, which panics, and with no dump device the box just stops. Fixes:
  - 54939f76: the NULL IH at client detach, and the scrub engine stopped before the
    kernel queue is taken;
  - next commit: the re-init treats the PSP load's result as attach does, and lets the
    SMU start and si_up decide.
  No crash dump: dumpdev="AUTO" has no swap partition to write to.
- **2026-11-13 07:19, stage 5f on the box (26fffb0b): the GPU re-init works on silicon.**
  si-client-test 64/64; suite ALL OK; isolation 2 FAILs, both in the test's accounting.
  - Step 7's CPG fault left a stuck HQD. The driver did a mode 1 reset and brought the
    whole card back in about 4 s: PSP, SMU (which completes the RLC autoload), GART,
    GFX, IH (MSI again), MES, dispatch PASS and the idle proof. Then "GPU re-init 1 of
    3: PASS" and a new kernel queue. Every later test ran on the new card; Break 1 and
    Part G pass.
  - Scrubs never failed. The card returned to idle (GRBM 0x382c) and was proven idle
    at detach (7 W). The vector was released.
  - Only 0x18000000 is still unrouted (one per IH instance).
  The 2 FAILs: Part F expected "VRAM in use" to grow by exactly the 64 KiB BO. On
  silicon a VM's page tables come from VRAM too, so A's grew by 88 KiB. Its last check
  also ran while B's VM was still open. The test now allows up to 1 MiB of page tables
  and closes B's VM before the final check (gpusim ALL OK).
- **2026-11-13 07:30, stage 5f on the box (26fffb0b kmods, 71259704 isolation test):
  STAGE 5f PASSED.** si-client-test 64/64; atrium_gpu_test ALL OK; test_gpu_isolation
  ALL OK, on queue fds only, with interrupts on MSI.
  - Step 7's CPG fault was handled by a full GPU re-init mid-run ("re-init 1 of 3:
    PASS"); the later parts ran on the new card.
  - Part F: +88 KiB for the 64 KiB BO with its page tables, scrubbed, B reads zero, a
    full-device alloc and free with no ENOMEM, and in-use back to its start.
  - Sysctls: scrub_failed 0, enomem 0, ih_overflows 0.
  - Power: 7 W idle while attached and at detach, where the card was proven idle; the
    vector was released.
  Logs: branch claude/project-thread-33aauq, commit 16d37a66.
  Open: the unrouted 0x18000000 EOP (one per IH instance); hostile-PM4 policy;
  reset-path leaks; crash dumps need a dump device on Atrium's disk.
- **2026-11-13 08:00, security gate step 1: the hostile-PM4 test is ready (4efb65df).**
  si-client-test 14 (silicon only) aims client packets at registers only the kernel
  may touch. It takes them from `dev.atrium_gpu_amd_pci.0.si_protected_regs`, which
  the kernel builds from its per-IP tables:
  - VM context 0's page-table base on the GC hub and on the MMHUB;
  - IH ring 0's base;
  - CP_MES_CNTL;
  - the SMU argument mailbox, read only (a write could race a live SMU message).
  Writes (WRITE_DATA and COPY_DATA immediate) use the value already in the register,
  so a write that lands changes nothing. Contexts 8-15 are left out because MES can
  point one at a new VM between the read and the write. Each packet runs on a fresh VM
  and passes only if it is refused: its work fails, the marker after it never lands
  and the register is unchanged. A read passes if it is refused or does not return
  the real value. A bystander VM must run clean after each. New counter:
  `isolation.cp_errors`. Risk on the box: if a refused packet leaves a stuck HQD, each
  refusal costs a whole-GPU re-init. The test stops after 2 (the cap is 3 per 10 min),
  and its last check reports whether any were needed.
  On gpusim with these kmods, atrium_gpu_test and test_gpu_isolation are ALL OK, and
  test 14 skips (no silicon). Box artifacts: atrium_gpu_amd.ko 43c9d76a…,
  atrium_gpu_amd_pci.ko 5849b6c7…, si-client-test 7e0c21dc….
- **2026-11-13 08:22, hostile-PM4 run on the box (4efb65df kmods, stage 5c2): isolation
  holds, recovery does not.** si-client-test 69/70. Tests 1-13 pass.
  - Test 14: the WRITE_DATA writes to VM context 0's page-table base on the GC hub and
    on the MMHUB were both refused. Each raised a CP error IV (privileged register), the
    register stayed unchanged, the marker never landed, and a bystander VM ran clean.
  - The cost: the CP halts mid-packet on the error (rptr 0x4 of 0xc, CPC_STATUS
    0xa0000051, CPF_STATUS 0xb8008001). That HQD will not dequeue even after its
    reset, so each refusal became a mode 1 reset plus re-init. Both re-inits passed.
  - The test stopped at 2 re-inits. ih_rb_base, cp_mes_cntl and the SMU read were not
    run. The final check ("costs its queue, not a whole-GPU re-init") FAILs.
  - Finding: any client can reset the whole GPU with one packet, and with 3 packets in
    10 minutes it leaves the GPU lost until the driver is reloaded. That is a
    denial-of-service hole.
  - The card was proven idle at detach (9 W) and the vector was released.
  Logs: branch claude/project-thread-33aauq, commit 03bb7450.
- **2026-11-13 08:45, reset blame (9e337339), chosen by Shankar on the card.** The GPU
  reset is blamed on the uid that created the queue which forced it. That uid's
  QUEUE_CREATE returns EPERM for `isolation.reset_lockout_s` (600 s). Root is exempt,
  and 0 turns the rule off. New counters: `resets_blamed` and `lockout_refused`. The
  global cap of 3 re-inits per 10 min stays. si-client-test 14 now runs each hostile
  job in a child under its own uid and checks that uid's next queue. The targets the
  last run missed go first. On gpusim, atrium_gpu_test and test_gpu_isolation are ALL
  OK. Box artifacts: pci 80cd52f5…, gpu f6aae609…, si-client-test 5801b269…, staged
  in xfer b40b243d. Still owed: recovering a halted CP queue on its own, without a
  full reset.
- **2026-11-13 08:36, reset blame on the box (9e337339 kmods, stage 5c2): si-client-test
  71/71 PASS.** Test 14, with the targets the 08:22 run missed going first:
  - WRITE_DATA to ih_rb_base (uid 61081) and to cp_mes_cntl (uid 61082) were both
    refused: CP error +1, register unchanged, marker not written.
  - Each still cost a GPU re-init. Both re-inits passed, and the kernel logged "uid N's
    queue forced a GPU reset: no new queues for it for 600 s". Each uid's next
    QUEUE_CREATE got EPERM, while root's bystander VM and a new VM ran clean.
  - The run stopped at 2 re-inits (reported as KNOWN). The VM context bases (done at
    08:22) and the SMU read were not run this time.
  - The card was proven idle at detach (8 W) and the vector was released.
  - Oddity to check: the child's completion error printed as EPERM where root's job at
    08:22 got EIO. Every other sign shows the refusal.
  Logs: claude/project-thread-33aauq 6658138c. Still owed: per-queue recovery of a CP
  queue halted on an error, and the SMU-mailbox read probe.
- **2026-11-13 09:40, per-queue recovery attempt staged (e88fd84e).** When a user
  queue's HQD will not stop after the dequeue reset, the driver now tries amdgpu's
  recovery order for a hung MES user queue (amdgpu_gfx_reset_mes_compute,
  mes_userq_reset) before falling back to mode 1:
  1. SUSPEND all gangs.
  2. If that does not complete, MESAPI__RESET with hang_detect_then_reset; the
     hung-queue list goes to MES block 0x4400.
  3. MES's reset of the queue, by doorbell.
  4. REMOVE_QUEUE. If that is refused, again with remove_queue_after_reset (box MES
     0x97 is at least 0x5a).
  5. RESUME all.
  Earlier runs sent RESET and REMOVE without suspending first. CP and MES state is
  dumped before and after. If any step fails, the existing mode 1 reset, re-init and
  reset blame run as before. On gpusim both suites are ALL OK. Box artifacts: pci
  c7db56c6…, gpu 67a565a0…, si-client-test unchanged (5801b269…), xfer 74f342a3.
- **2026-11-13 09:26, per-queue recovery on the box (e88fd84e): it does not work.**
  si-client-test 71/71. The ih_rb_base and cp_mes_cntl writes were refused, each
  register was unchanged, and each uid was locked out. But both refusals still needed
  a re-init, and both re-inits passed.
  - With the CP halted (CPF_STATUS 0xb8008001), MES refuses SUSPEND (all gangs) with
    status 0x8100060200000000.
  - The hang-detect RESET times out or is refused. Its list holds every mapped queue
    (the kernel queue's 0x6 too), not just the faulted one.
  - The queue RESET is refused (0x81000800…), and so is REMOVE, with and without
    remove_queue_after_reset (0x81000301…/0x81000303…). RESUME works.
  - The CP state is unchanged before and after.
  Conclusion: on this firmware a queue halted on a CP error blocks MES itself, and
  nothing at MES level recovers it. Earlier runs showed that a MEC pipe reset wedges
  the pipe. Options: stop privileged register writes before they reach the CP (submit-
  time PM4 allowlist on kernel-mediated queues; user-mode queues are root only), or
  accept the reset plus lockout. Logs: claude/project-thread-33aauq 363127f4.
- **2026-11-13 09:55, amdgpu-exact MEC pipe reset staged (4e443a80).** Shankar chose
  one more try. amdgpu does not filter packets either; on gfx12 it resets a compute
  pipe over MMIO (mes_v12_0_reset_compute_pipe_mmio, mec.use_mmio_for_reset). The
  driver now copies it step for step: RLC safe mode; set MEC_PIPEn_RESET; clear
  CP_HQD_ACTIVE and CP_HQD_DEQUEUE_REQUEST on all 8 queues of the pipe; release. Unlike
  fdadff06 it does not rewrite the pipe's PRGRM_START. Then REMOVE_QUEUE (plain, else
  after reset). It runs only when the guilty queue is alone on a pipe other than 0
  (the kernel queue's pipe), because a pipe reset loses every queue on the pipe and
  MES would not know. PC, start, CPC busy/status and CPF status are logged before and
  after. Success means the HQD is gone and REMOVE worked. Otherwise the earlier
  MES-level attempt, then mode 1 + blame as before. In the 08:36 and 09:26 runs the
  first stuck queue sat on pipe 1 (tried) and the second on pipe 0 (skipped, mode 1).
  On gpusim both suites are ALL OK. Box artifacts: pci 4ed2ead4…, gpu d3d29df1…,
  display 3d9cea12…, si-client-test unchanged (5801b269…), xfer b542f672.
- **2026-11-13 10:24, amdgpu-exact pipe reset on the box (4e443a80): it never ran.**
  si-client-test 71/71. The ih_rb_base and cp_mes_cntl writes were refused, each
  register was unchanged, and each uid was locked out. Both refusals forced a re-init,
  and both re-inits passed.
  - The first stuck queue (me1 pipe 1 queue 2) shared its pipe with another active
    HQD, so the pipe reset was skipped. The second was on pipe 0 with the kernel queue,
    skipped again.
  - The MES-level attempt failed as at 09:26.
  - The card idled at detach (8 W).
  Host-key note: Atrium's ssh host key (ED25519 SHA256:govgi7…) is now saved on the
  Mac as alias r9700-atrium. Ubuntu keeps lCcTAANW… under r9700.
  Conclusion: MES places user queues on pipe 0 and on shared pipes, so even a working
  pipe reset would cover only some refusals. Reset + per-uid lockout stays the
  defence. Logs: claude/project-thread-33aauq 5fd4e4ac.
- **2026-11-13 10:45, hostile-ISA test (F6 G5) staged (5fb4238d).** Shankar accepted
  reset + lockout for hostile PM4, so the gate moves to G5. si-client-test test 15,
  which runs before 14, has four hostile cases:
  1. A shader that runs `s_branch -1` forever.
  2. write_42 aimed at VA 0.
  3. write_42 aimed at a high VA (0x7ffffff00000).
  4. write_42 aimed just past the app's own buffer.
  Each must be lost with EIO and leave a bystander VM's page untouched (poisoned before,
  read after). Its queue must then refuse new work, and the bystander must run clean.
  The test prints the time to fail and checks that no GPU re-init was needed. On
  gpusim the EIO and untouched-memory checks pass (spin lost at 5006 ms = hang_ms).
  The rest fail there, as tests 1-8 do, because si-client-test is silicon only.
  test_gpu_isolation already passed on silicon in stage 5f (07:30). Box artifacts:
  si-client-test e7073da3…, kmods 4e443a80 unchanged, xfer 1b71cafd.
- **2026-11-13 10:35, hostile ISA on the box (si-client-test e7073da3, kmods
  4e443a80): the hostile shaders are contained, but afterwards the GPU stays busy.**
  74 passed, 3 failed.
  - The endless shader was lost with EIO at 5049 ms (hang_ms). Its waves were killed
    and its fence landed. The bystander's page was untouched and it ran clean. No
    re-init was needed.
  - The store to VA 0 was lost at once with a TCP fault: WALKER_ERROR 0x6,
    MAPPING_ERROR 1. Earlier faults at mapped-range VAs show WALKER_ERROR 0. The
    bystander was untouched and clean.
  - From then on the SMU reported gfx busy at 100% with no work queued. Every
    context flush (VMID unbind) timed out (60), and new VMs could not be set up, so
    the last two test 15 cases and test 14 failed at setup. The card was NOT idle at
    detach, and the mode 1 reset at detach cleaned it.
  - Left running, the busy watchdog would have reset the card and marked it lost: a
    client could take the GPU down.
  Diagnostics a8840b9a:
  - Test 15 now runs one case at a time (high VA, past its buffer, endless, VA 0
    last), each followed by a fresh VM. It stops at the first case that breaks.
  - A flush timeout logs the hub's INV_REQ/ACK, semaphore and fault state.
  - The CP/GRBM state is logged right after every wave kill.
  gpusim suites ALL OK. Box artifacts: pci f8adbc34…, gpu c167c776…, display
  3d9cea12…, si-client-test d59eb2d8…. Logs: claude/project-thread-33aauq 2a4171dd.
- **2026-11-13 10:59, hostile-ISA diagnostic (a8840b9a): cause found, fixed in
  664e9f08.** 70 passed, 2 failed. The first case, a store at 0x7ffffff00000, was lost
  with EIO and the bystander was untouched and clean. The TCP fault showed
  WALKER_ERROR 0x6 and MAPPING_ERROR 1, exactly as for VA 0. From then on, every
  GFXHUB context flush got INV_ACK 0, and so no new VM could be set up. MMHUB was fine.
  The SMU showed gfx busy at 100% until the mode 1 reset at detach. The endless-shader
  case never ran this time; at 10:35 it was killed cleanly.
  Cause: a store through an *empty directory entry*. Stores past a buffer hit an
  invalid PTE in a populated PTB (WALKER_ERROR 0) and are fine. Our directories
  filled unused entries with 0. amdgpu_vm_pt_clear writes them as invalid leaf PDEs,
  value 0 with AMDGPU_PDE_PTE_GFX12 (bit 63), "handle leaf PDEs as PTEs". 664e9f08
  does the same, so the walker stops at that level with an ordinary fault.
  gpusim suites ALL OK. Box artifacts: pci b472c51e…, gpu 75a2d04a…, display
  3d9cea12…, si-client-test unchanged (d59eb2d8…). Logs: claude/project-thread-33aauq
  54635188.
- **2026-11-13 11:12, the IS_PTE fill on the box (664e9f08): the fault is clean, the
  wedge stays.** 70 passed, 2 failed, the same as at 10:59. The store at
  0x7ffffff00000 now faults with WALKER_ERROR 0 and MAPPING_ERROR 0, but the GFXHUB
  still acks no invalidation. After the wave kill, GRBM_STATUS2 is 0x34118000: UTCL2,
  EA and CPC/CPF busy. A store past a buffer, which faults at a 4 KiB PTE, never wedges.
  The working theory: a fault at a large (directory-level) leaf, redirected to the
  4 KiB default page, sends the access far past that page and hangs in the fabric.
  fc54eb53 gives client VMs a chain of empty tables (PTB, PDB0, PDB1), so every empty
  entry points down to a 4 KiB-level fault. gpusim suites ALL OK. Box artifacts: pci
  2877ac32…, gpu 60da822b…, display 1a282bc0…, si-client-test unchanged (d59eb2d8…).
  Logs: claude/project-thread-33aauq 96f0b6aa.
- **2026-11-13 11:47, the empty-table chain on the box (fc54eb53): no change.** 70
  passed, 2 failed, the same as at 11:12. The fault status is identical to test 7's
  store past an unbound page (0xc41050 vs 0xb41050; only the VMID differs). Yet test 7
  leaves the GPU clean, and 0x7ffffff00000 wedges the GFXHUB (189 flush timeouts, gfx
  busy 100%).
  After the kill, only the wedge shows GRBM_STATUS2 bit 15 (0x34118000 vs 0x34110000
  after a hang kill) and RLC_GPM_STAT 0x160037. So the page-table level is not the
  cause. Both fixes stay: they match amdgpu and are harmless.
  Next: bisect by VA with si-client-test 48dad7ab. SI15_VA=<hex> runs one store, and
  SI15_SPIN=1 runs the endless shader alone. Logs: claude/project-thread-33aauq
  34b15e3b.
- **2026-11-13 11:54, VA bisection (si-client-test d19906bf, kmods fc54eb53): the
  address does not matter.** Two runs, each 70 passed and 2 failed:
  - SI15_VA=0x10200000: WEDGED.
  - SI15_VA=0x10003000 (the control, just past the buffer): WEDGED.
  The fault status (0xc41050), the after-kill state (GRBM_STATUS2 0x34118000, CPC
  0x80110400, CPF 0xb0000001) and the 189 flush timeouts are identical to the
  0x7ffffff00000 run.
  Test 7's identical store fault (0xb41050), earlier in the run, leaves everything
  clean. The difference is what came before: every wedging run had test 13's SQC
  instruction fault (W^X) just before its store fault.
  Next: 48dad7ab+1 adds SI_SKIP13=1. Logs: claude/project-thread-33aauq 4446d344,
  412231c3.
- **2026-11-13 12:05, skip-13 probe (si-client-test 45556b14, kmods fc54eb53,
  SI_SKIP13=1 SI15_VA=0x10003000): still WEDGED, so test 13 is not the trigger.**
  The new pattern: every wedging store fault so far was on VMID 12 (uq slot 4, its
  first use in the run, with the bystander on uq slot 3 / VMID 11). Every clean
  fault (test 7's store, test 13's SQC) was on VMID 11. Test 7 also had a second
  VM live (queue a), so two live VMs alone do not wedge it. The per-VMID setup is
  identical for 8-15 (SH_MEM, SPI_GDBG trap, CONTEXTn_CNTL, MES vm_cntx_cntl), so
  the open question is VMID 12 (uq slot 4) versus something else in test 15.
  Shankar (12:11) chose to keep root-causing over shipping reset + lockout.
  Next: SI15_BYLATE=1 opens the hostile queue before the bystander, so the
  hostile faults on VMID 11 in test 15 itself. Logs:
  claude/project-thread-33aauq 07740286.
- **2026-11-13 12:17, BYLATE probe (si-client-test 19deaa3c, kmods fc54eb53,
  SI_SKIP13=1 SI15_BYLATE=1 SI15_VA=0x10003000): still WEDGED, so the VMID is not
  it.** 66 passed, 2 failed. The hostile queue was uq3 on VMID 11, the same slot,
  VMID, doorbell and fault status (0xb41050) as test 7's clean fault. Yet the
  after-kill state is again the wedge one (CPC 0x80110400, CPC_BUSY 0/0x4480, CPF
  0xb0000001), followed by 185 flush timeouts, a busy GPU at 100% and no idle at
  detach. No reboot was needed.
  What does differ: test 7 faults before any hung queue. Test 15 faults after
  three hung-queue recoveries (8, 9's user ring, 10's stuck queue), each ending
  "waves killed; fence still behind" and an MMIO HQD reset of me1 pipe 0 queue 2.
  The last of them was 1 s before test 15.
  Next: SI_SKIPHANG=1 (19deaa3c+1) leaves those three out. Logs:
  claude/project-thread-33aauq 6eed21f1.
- **2026-11-13 12:27, SKIPHANG probe (si-client-test c087b183, kmods fc54eb53,
  SI_SKIP13=1 SI_SKIPHANG=1 SI15_BYLATE=1 SI15_VA=0x10003000): still WEDGED, so
  the hang recoveries are not it.** 57 passed, 2 failed. The GPU was idle at
  12:27:36, and test 7's clean fault and test 15's wedging fault both fell in
  12:27:37, on uq3 / VMID 11 with status 0xb41050.
  Where it breaks: right after test 15's REMOVE_QUEUE, uq2_unmap_vm's flushes of
  the kernel VMID and of 8, 9, 10 succeed and the flush of 11, the faulted VMID,
  is the first to time out. Every flush after it times out too.
  What still differs from test 7: test 7 frees a BO of its VM just before its
  store, so MES suspends and resumes the queue ("preempted for a free") before
  the fault. Test 15's queue faults on its first run after ADD_QUEUE. A wave
  kill earlier in the run (test 5) left the same CPC 0x80110400 / BUSY 0x4480
  state without harm, so that state alone is not the wedge.
  Next: SI15_PREFREE=1 (c087b183+1) binds and frees a page in the hostile VM
  before the submit, with the store at 0x10200000 (never mapped, wedged before).
  Logs: claude/project-thread-33aauq 9267a45b.
- **2026-11-13 12:35, PREFREE probe (si-client-test 4e332912, kmods fc54eb53,
  SI_SKIP13=1 SI_SKIPHANG=1 SI15_BYLATE=1 SI15_PREFREE=1 SI15_VA=0x10200000): still
  WEDGED, so the suspend/resume is not it.** 57 passed, 2 failed. The hostile uq3
  was "preempted for a free" (suspend fence landed, resume ok) before its fault;
  the after-kill state was again CPC 0x80110400 / BUSY 0/0x4480 / CPF 0xb0000001,
  then 183 flush timeouts. This time the first to time out was context 13 (8-12
  passed), so it is not the faulted VMID's flush in particular: the hub stops
  acking at some point during uq2_unmap_vm's flushes. gfx busy 0% just before,
  95-100% after.
  Left: test 15 has a bystander VM and queue added just before the fault (its
  "first EOP IV" arrives with the fault); test 7's other VM had long been
  running. Next: SI15_NOBY=1 (4e332912+1) runs test 15 with no bystander.
  Logs: claude/project-thread-33aauq be7f9fa2.
- **2026-11-13 12:40, NOBY probe (si-client-test 14a57259, kmods fc54eb53,
  SI_SKIP13=1 SI_SKIPHANG=1 SI15_NOBY=1 SI15_VA=0x10003000): still WEDGED with no
  bystander VM at all.** 55 passed, 2 failed. Only the hostile uq3 / VMID 11 (and
  test 1's idle uq0) was live; it faulted, was removed cleanly, and the very first
  flush after REMOVE (context 8) timed out; 151 timeouts in all. Test 7's after-kill
  snapshot was fully idle this time (CPC 0, BUSY 0/0) and it recovered; test 15's
  was the usual CPC 0x80110400 / BUSY 0/0x4480 / CPF 0xb0000001.
  Ruled out so far: the address region, test 13, the VMID, the hang tests, a
  suspend/resume before the fault, a second fresh VM. Left: test 7 stores to a page
  that was mapped and then unmapped (its out BO is closed first); every wedging
  store hit a page that was never mapped (the page tables hold the same invalid
  pattern either way). Next: SI15_CLOSEOUT=1 (14a57259+1) does exactly test 7's
  fault inside test 15. Logs: claude/project-thread-33aauq d8436096.
- **2026-11-13 12:54, CLOSEOUT probe (si-client-test 78e2a466, kmods fc54eb53,
  SI_SKIP13=1 SI_SKIPHANG=1 SI15_NOBY=1 SI15_CLOSEOUT=1): WEDGED, doing exactly
  test 7's fault.** 55 passed, 2 failed. Test 15 repeated test 7's sequence step
  for step (uq3 / VMID 11, preempt for a free, store to the closed out BO at
  0x10002000). Test 7 recovered at 12:54:04 (after-kill snapshot fully idle);
  test 15 wedged at 12:54:05 (CPC 0x80110400 / BUSY 0/0x4480 / CPF 0xb0000001,
  first flush after REMOVE timed out, 142 in all).
  So nothing about test 15 itself matters: the same fault recovers the first time
  and wedges the second. Every run fits "the first data (TCP) fault of a load
  recovers, the next one wedges"; test 13's SQC (instruction) fault in between
  was clean. Odd extra: test 7's latched status this time decoded as CPC / VMID 0,
  0x40b53 (MORE_FAULTS, WALKER_ERROR 1, MAPPING_ERROR), though its IV said VMID 11.
  Suspect: what the first fault leaves behind. amd_gmc12_fault_take sets and then
  clears FAULT_CNTL bit 0 (CLEAR_PROTECTION_FAULT_STATUS_ADDR); amdgpu sets it and
  leaves it set.
  Next: SI_SKIP7=1 (78e2a466+1) leaves test 7 out, so test 15's fault is the
  first. Logs: claude/project-thread-33aauq 772891ad.
- **2026-11-13 13:10, SKIP7 probe (si-client-test 1ff063ff, kmods fc54eb53,
  SI_SKIP7=1 SI_SKIP13=1 SI_SKIPHANG=1 SI15_NOBY=1 SI15_VA=0x10003000): WEDGED with
  test 15's fault the first and only VM fault of the load.** 51 passed, 2 failed
  (test 8 also fell out: it needs test 7's VM). Same signature, 151 flush
  timeouts. So "the second fault wedges" is wrong too: the same fault recovers in
  test 7's place and wedges in test 15's place. Between them run tests 9 (user-mode
  queue, minus its hang), 10 (free rule), 11 (VRAM BOs) and 12 (real-shader ops,
  some with VRAM sources).
  Next: SI_SKIP=9,10,11,12 (1ff063ff+1) leaves all four out. If clean, bisect
  them. Logs: claude/project-thread-33aauq 0f855443.
- **2026-11-13 13:18, SKIP 9-12 probe (si-client-test ebce4d4e, kmods fc54eb53,
  SI_SKIP=9,10,11,12 SI_SKIP7=1 SI_SKIP13=1 SI_SKIPHANG=1 SI15_NOBY=1
  SI15_VA=0x10003000): WEDGED with only tests 1-6 before it.** 23 passed, 2
  failed. The after-kill snapshot this time was test 7's "recovering" one (CP_STAT
  0x88400000, CPC 0x80000001, BUSY 0x500/0), so that snapshot does not predict
  the wedge. The initial 32 GB VRAM scrub overlaps the first fault in every run
  (recovering or not), so it is not the trigger either.
  New reading of the logs: the timed-out flushes come in rounds of (kernel VMID,
  8-15), and the first rounds come before "uq3 closed", i.e. from freeing test 15's
  BOs (job_close frees out/IB/shader before it closes the queue) while the lost
  queue's fd is still open. Test 7 closes its lost queue first (job_renew) and
  only frees BOs much later. Next: SI15_QFIRST=1 (ebce4d4e+1) closes the lost
  queue first. Logs: claude/project-thread-33aauq 6849e284.
- **2026-11-13 13:36, QFIRST probe (si-client-test 553d5a34, kmods fc54eb53, the
  SKIP 9-12 set plus SI15_QFIRST=1): test 15 CLEAN. Root cause found.** 30 passed,
  0 failed, proven idle at detach. Same fault, same state after the wave kill; the
  only change was closing the lost queue before freeing its VM's BOs. Its close
  (unmap its pages, flush the kernel VMID and 8-15) passed, the BO frees after it
  flushed only the kernel VMID, and the health VM ran clean. (Test 14 then ran in
  full and passed; its 16 flush timeouts sit inside its own refused-PM4 cases,
  before their mode 1 resets.)
  So the wedge: after a client store fault, a PTE change in the VM followed by a
  flush of the MES VMIDs (8-15), while the lost queue is still open, leaves
  GFXHUB's invalidation engine never acking again. Test 7 never hit it only
  because job_renew closes its lost queue first.
  Fix (kmods c8561e42): si_uq_evict_task, once a lost queue is off MES, unmaps its
  pages and flushes as its close would (amd_mes12_uq_unmap), and marks the slot
  off MES, so the VM drops out of the MES-VMID flush and free-rule masks. Logs:
  claude/project-thread-33aauq 1d72542a.
- **2026-11-13 13:53, full suite with the c8561e42 fix (si-client-test 553d5a34,
  no SI_ switches): still WEDGED, and the log shows why.** 70 passed, 2 failed
  (15's health VM, 14's bystander). The new eviction unmap ran for every lost
  queue; for test 15's (uq4, VMID 12, high VA) its first flush (kernel VMID 5)
  timed out right after REMOVE_QUEUE, and "evicted (lost) and unmapped" only
  printed 2 s later. Interleaved in that first burst are 8 lines naming one
  context with the NEXT context's INV_REQ ("context 5 ... 0xf80100", 8/0xf80200,
  ...): two threads flushing on GFXHUB engine 17 at once (the eviction task and
  the client's BO frees). amd_gmc12_vm_flush and amd_gmc12_flush had no lock;
  GFXHUB has no semaphore; amdgpu holds gmc.invalidate_lock there. This also fits
  QFIRST: a queue's close takes uq_sx, so it waited for the eviction task, while
  BO frees do not.
  Fix (kmods de56be23): one mutex across the HDP flush and both hubs' engine-17
  invalidation. c8561e42's eviction unmap stays. Logs: claude/project-thread-33aauq
  aea5d54a.
- **2026-11-13 14:00, full suite with de56be23 (serialised invalidation): still
  WEDGED, same picture.** 70 passed, 2 failed, 173 timeouts, none with a mismatched
  mask any more. The first timeout is still the first flush after REMOVE_QUEUE.
  **Correction to the QFIRST reading.** Going back over all 13 runs of the day, one
  register predicts the wedge every time: CP_CPF_STATUS in the snapshot right
  after the wave kill. Bit 28 was set (0xb0000001, once 0xb8008001) before every
  wedge, and clear (0xa8008001, 0xa0000001, 0) after every recovery, QFIRST's
  included. QFIRST and SKIP 9-12 differ only after the fault and got 0xa8008001
  and 0xb8008001. So the teardown order did not matter: whether the CP front end
  is left in that state at the kill decides it, and the next invalidation then
  never acks. c8561e42 is reverted (041ce9b9); the mutex stays.
  Next: a diagnostic kmod that, after the wave kill, decodes CPF_STATUS and the
  CPF/CPC stall registers and polls whether bit 28 clears by itself, to find
  what the CP front end is waiting on. Logs: claude/project-thread-33aauq 0a5dd03c.
- **2026-11-13 14:14, full suite with 8f3d4517 (CP stall decode): WEDGED, and the
  decode narrows it.** 70 passed, 2 failed, 189 timeouts. Every recovering kill
  (tests 5, 7, 8, 9, 10, 13) had bit 28 clear within 0 ms. Test 15's stayed set
  for the full 500 ms: CP_CPF_STATUS 0xb0000001 then 0x90000001 (CPF_BUSY,
  GRBM_CPF_STAT_BUSY, nothing else), every CPF/CPC busy and stall bit 0,
  GRBM_STATUS2 0x14008000 (CPF_BUSY, RLC_BUSY, UTCL2_BUSY), RLC_GPM_STAT 0x160037.
  MES pipe 0 sat at PC 0xd1cb (its idle loop is 0x7ec4) with MES_TC_BUSY at the
  first read. The first flush timeouts (contexts 5, 8, 9, 10) came inside the
  500 ms wait, before REMOVE_QUEUE: the hub is wedged by the time of the kill,
  not by anything teardown does. Test 7's fault is the same kind (TCP write,
  PERMISSION_FAULTS 0x5, WALKER_ERROR 0) and recovers.
  Next (kmods 8e13d8ce): snapshot MES pipe 0's PC, CPF/CPC status, GRBM_STATUS2,
  RLC_GPM_STAT and GCVM_L2_STATUS before the kill, right after it and at the end
  of the watch, to tell whether the kill causes the state or only finds it.
  Logs: claude/project-thread-33aauq 8845a1e3.
- **2026-11-13 14:23, full suite with 8e13d8ce (snapshots before and after the
  kill): WEDGED, and the kill is innocent.** 70 passed, 2 failed, 189 timeouts.
  Test 15's state was already there before the kill: CP_CPF_STATUS 0xb0000001
  and GCVM_L2_STATUS 0x1 (L2_BUSY) before it, right after it and 500 ms later.
  Every recovering kill had bit 28 clear and L2_STATUS 0 before the kill (test 8
  read 0x201 and cleared at once). So the GFXHUB L2 goes busy for good at or
  just after test 15's fault, and the kill and teardown only meet it. Test 7's
  fault is the same kind on a fresh VM and does not.
  Next (kmods 880c3ce7, built with and without the audit's F1/F2 locks): at the
  fault, print GCVM_L2_STATUS, whether L2_BUSY clears within 1 ms, and when the
  last TLB invalidation (and for which context) started and ended, to see
  whether an invalidation overlaps the fault. Logs: claude/project-thread-33aauq
  b5d8c2d4.
- **2026-11-13 14:36, full suite with 880c3ce7 (L2 state at the fault): WEDGED,
  and the L2 is idle when the fault is taken.** 70 passed, 2 failed, 189
  timeouts. At test 15's fault GCVM_L2_STATUS was 0 (and stayed 0 for the check),
  and the last invalidation (context 5) had ended 476 us earlier, so no
  invalidation overlapped the fault. By the "before the wave kill" snapshot, a
  few steps later, L2_STATUS was 0x1 and CPF bit 28 set, for good. Tests 7 and
  13 also read 0 at the fault and recovered. Between the two: the IH marks the
  queue lost (scanning HQDs through GRBM selects), the eviction task reports
  the queue and looks up its HQD (more selects), while the bystander's EOP IV
  arrives. That is the window of audit F1.
  Next (kmods fc80fbea): F1/F2 in, plus the L2/CPF state and time since the
  fault at each of those steps. Logs: claude/project-thread-33aauq 8cd0e5be.
- **2026-11-13 14:47, full suite with fc80fbea (F1/F2 locks + step readings):
  WEDGED; no lock warnings; the window is the eviction's HQD lookup.** 70 passed,
  2 failed, 189 timeouts. Test 15: L2_STATUS 0 and CPF 0xa0000001 at the fault,
  when the IH marks the queue lost (101 us), when the eviction starts (114 us)
  and after the queue report (153 us); L2_STATUS 0x1 and CPF 0xb0000001 after the
  HQD lookup (210 us), for good. The lookup is a GRBM-selected scan of the 32
  compute HQDs; the bystander's EOP IV arrived just before it and MES pipe 0 was
  busy right after (PC 0x1882, MES_TC_BUSY). Tests 7 and 13 ran the same steps
  with MES idle (PC 0x7ec4) and stayed clean. F1's lock serialises the driver's
  own threads, not the driver against MES, so it did not help.
  Hypothesis: driver HQD register scans while MES is scheduling corrupt MES's
  own HQD accesses (amdgpu does not touch MES-owned HQDs by MMIO while MES runs).
  Probe (kmods b4d6e8f9): the eviction kills the waves on the VMID the IH found
  at the fault, with no second scan. Logs: claude/project-thread-33aauq 71bced9e.
- **2026-11-13 14:56, full suite with b4d6e8f9 (no HQD scan in the eviction):
  75 passed, 2 failed; the high-VA case recovers for the first time in the
  full suite, the next case wedges.** "Stores past its own buffer" (VMID 12,
  0x10003000) went L2 0x1 / CPF 0xb0000001 between the eviction's start (281 us,
  clean) and the end of its queue report (455 us). The queue report scans the
  HQDs too (amd_mes12_uq_report -> uq2_hqd_find), so this fits the hypothesis
  rather than breaking it: every wedge so far starts during a GRBM-selected
  scan of the MES-owned HQDs while CP/MES is busy. The watcher now caught the
  busy-with-no-work card itself and mode-1 reset it (A3.7).
  Fix (kmods 3b6c6dfc): on a VM fault the IH finds the queue's VMID by the
  hub's context page-table base, not an HQD scan (scan only as a logged
  fallback); the eviction reports a faulted queue without scanning and kills
  on the VMID from the fault. Still scanning: the uq_poll hang check, CP-error
  IVs, the HQD reset of a queue that will not stop. Logs:
  claude/project-thread-33aauq 2bcbeacc.
- **2026-11-13 15:08, full suite with 3b6c6dfc (no HQD scans on the fault
  path): WEDGED, high-VA case again (70 passed, 2 failed, 183 timeouts).** So
  b4d6e8f9's high-VA pass was timing. No HQD scan ran ("not looked up",
  "VMID 12 from the fault"). Every checkpoint through 157 us was clean; the
  L2 read 0x1 at the "before the wave kill" snapshot, whose first access is
  MES pipe 0's PC through a GRBM select (me 3); CPF bit 28 set just after the
  kill. Refined hypothesis: any GRBM_GFX_CNTL select made while MES/CP is busy
  (the HQD scans before, now the diagnostics' own MES-pipe selects).
  Next (kmods f4af2b81, includes b648c939): no GRBM select anywhere on the
  fault and eviction path, diagnostics included. Logs: claude/project-thread-33aauq
  0419a9f3.
- **2026-11-13 15:16, full suite with f4af2b81 (no GRBM selects on the fault
  and eviction path): CLEAN, 92 passed, 0 failed.** First clean full suite with
  G5 included. All four test 15 cases (high VA, past its buffer, endless
  shader, VA 0) recover, every "a new VM can be set up" check passes, 0 flush
  timeouts, test 14 runs in full (its two expected mode 1 resets and re-inits
  pass), card proven idle at detach, no lock warnings, no "found only by an
  HQD scan". GCVM_L2_STATUS still reads 0x1 at one snapshot in 15a-c but clears
  within 1 ms. Root cause (pending a confirming run): a driver write to
  GRBM_GFX_CNTL (HQD scans, MES-pipe selects) while MES/CP is busy right after
  a fault leaves CPF's GRBM path and the GFXHUB L2 stuck, so no invalidation
  is acked again. amdgpu does not GRBM-select MES-owned queues while MES runs.
  Still selecting at run time: CPC interrupt enables at the first queue create
  and the last destroy (amd_mes12_uq_ints), CP-error IVs (si_uq_cperr), the HQD
  reset of a queue that will not stop. Logs: claude/project-thread-33aauq 438a2af9.
- **2026-11-13 15:23, confirming rerun of f4af2b81: CLEAN again, 92 passed, 0
  failed (2 of 2).** 0 flush timeouts, CPF bit 28 clear within 1 ms after all 12
  kills, L2 idle at every end of watch, test 14's two re-inits pass, card proven
  idle at detach. G5 wedge fixed. Follow-up d9391a26: the MEC1 interrupt enables
  are set once at MES start instead of by GRBM selects at the first queue
  create and last destroy. Logs: claude/project-thread-33aauq a5a8b3f9.
- **2026-11-13 15:29, full suite with a9288de6 (MEC1 interrupt enables set once
  at MES start): CLEAN, 92 passed, 0 failed (3rd clean run in a row).** 0 flush
  timeouts, bit 28 clear within 1 ms after all 12 kills, L2 idle at every end of
  watch. EOP IVs (23) and test 14's CP-error IVs still arrive, also after a
  mode 1 reset and re-init. Card proven idle at detach. G5 done; next on the
  security gate: the §10.5 24 h fuzz gate. Logs: claude/project-thread-33aauq
  13f24c23.
- **2026-11-13 16:40, §10.5 fuzz gate, first 24 h attempt (si-fuzz 78169ef0,
  kmods 78169ef0): STOPPED after 14 min, not a valid gate run.** Before it, a
  30 min KASAN run on the cloud amd64 gpusim VM was clean (2.6 M calls, no
  KASAN or WITNESS reports). On the box, si-client-test passed 92/0 first (test
  14's two re-inits included). One second after re-init 2, si-fuzz opened 7
  queues, two preempt-for-free cycles and two REMOVE_QUEUEs of queues that
  never ran, then the first flush after REMOVE_QUEUE uq4 timed out on GFXHUB
  context 4 (INV_REQ 0xf80010, INV_ACK 0), and every flush after it did (7376,
  contexts 1-15). No fault, hang or wave kill in that window. The canary VM made
  before it kept running; every new job setup failed (ETIMEDOUT, then ENOSPC).
  Stopped by SIGTERM; detach, mode 1 reset and unload clean; the timeouts ended
  with the unload. The trigger is not yet known. Next: kmods log every GRBM
  select made while MES runs (with its caller) and, at a flush timeout, the L2
  and CPF state and whether engine 16 still acks; si-fuzz ends the run after 10
  timed-out job setups and prints its end block on SIGTERM. Logs:
  claude/project-thread-33aauq 691516f0, 5ab6bf66.
- **2026-11-13 17:07, 1 h fuzz diagnostic (ff5cb48e): FAIL, the wedge again,
  one second after re-init 2.** si-fuzz ended itself after 10 timed-out job
  setups (2 findings). At the first timeout: GCVM_L2_STATUS 0x1, CP_CPF_STATUS
  bit 28 set, and engine 16 got no ack either: the hub is stuck, not engine
  17. The select log (budget 32, spent by 17:07:11) named uq2_hqd_at 24 times:
  the 32-HQD scan after every successful REMOVE_QUEUE (also mes_report,
  kcq_report, kq_int, the self-test). So queue teardown GRBM-selected MES's
  HQDs on every close, against the rule; the burst of closes right after a
  re-init hit MES busy. Fix (next commit): uq2_hqd_at answers "not found"
  while MES runs, so teardown relies on MES alone (REMOVE_QUEUE, MES RESET,
  then the whole-GPU reset); a CP error's queue is taken by the hang check;
  mes_report and kcq_report skip their selects; kq_int is a no-op once MES
  set the interrupt enables. The select log now counts per calling site.
  Logs: claude/project-thread-33aauq 8cddd2ca.
- **2026-11-13 17:23, 1 h fuzz check with 7a1464ba: the flush wedge is gone (0
  timeouts; si-client-test 92/0 first, tests 8, 10, 14 included), but the run
  ended after 16 s.** Two si-fuzz faults and one driver one. si-fuzz read the
  "lost" state every re-init passes through as the cap and stopped; and it
  started with only one re-init of the window left (test 14 spends 2). Then
  re-init 3, taken while six ioctl threads were creating VMs and queues, left
  a card on which every new queue's CPC faulted on VMID 0 at address 0 and
  hung, even the root canary's; REMOVE_QUEUE and MES RESET were refused, and
  the 4th reset hit the cap. Fixes (next commit): si-fuzz waits out the
  re-init window before it starts and after each re-init (SI_FUZZ_PACE 610),
  treats "lost" as final only after 90 s; si_vm_setup takes uq_sx shared, so
  a VM is never bound across si_recover (one bound on the old card after its
  VMIDs were marked lost came out on the new card neither lost nor bound).
  Whether that race explains the VMID 0 faults is not proven. Logs:
  claude/project-thread-33aauq 929ba7c6.
- **2026-11-13 17:59, 1 h fuzz diagnostic (64f44616): the first full 3600 s,
  no GPU loss, no flush wedge during the fuzz, but RESULT: FAIL (3
  findings).** si-client-test 92/0 before; 11 re-inits during the fuzz,
  always in pairs about 17 s apart, each followed by the 610 s pause; the
  end health check passed (a new VM runs write_42 clean). Findings: one blob
  "VM did not run clean on a new queue after a contained failure (EIO)" and
  two slow-canary EIOs. si-client-test after the fuzz 89/2: both in test 14,
  which hit the re-init cap because the runner starts it with no wait after
  the fuzz. Select log: 3 selects while MES ran, all in re-init 1 bring-up;
  0 HQD scans skipped. 8 flush timeouts, all inside the 18:11 mode 1 reset
  with every register 0: invalidations sent while the card was cold, not the
  old wedge. The second re-init of each pair: a queue made on the fresh card
  (doorbell 0x22) gets an EOP IV with src_data 0x4000022 (type 0x04, not
  0x01) that matches no queue, MES SUSPEND is refused, the queue hangs and
  REMOVE_QUEUE is refused, then a CPC fault on VMID 0. Next: the runner waits
  out the re-init window before the last si-client-test; no TLB flushes while
  the card is lost or in reset; find what the type 0x04 EOP IV is. Logs:
  claude/project-thread-33aauq 1c503465.
- **2026-11-13 19:44, 1 h fuzz diagnostic (2963f5db): PASS.** si-fuzz
  RESULT: PASS (0 findings), health check clean; si-client-test 92/0 before
  and 92/0 after (the runner waited 610 s after 9 fuzz-time re-inits); 0
  flush timeouts; card proven idle at detach, both modules unloaded, no
  reboot. Re-inits: 3 single and 3 pairs ~17 s apart, so stopping the
  workers at "lost" did not remove every pair; each reset follows SUSPEND
  refused, REMOVE_QUEUE refused ("still mapped ... leaked", freed after the
  reset), a VMID 0 fault. Type 0x04 EOP IVs (doorbells 0x20, 0x28, 0x2c)
  still unexplained. Depth caveat: the 610 s pauses after each re-init left
  only 267085 ioctl calls and 14 blob jobs in the hour. Logs:
  claude/project-thread-33aauq acb4634d.
- **2026-11-13 21:13 to 2026-11-14 21:37, 24 h fuzz gate (2963f5db): PASS.
  The GPU ABI §10.5 fuzz gate is met on silicon.** si-fuzz RESULT: PASS (0
  findings): 2147410 ioctl calls, 288 blob jobs, 16818 canary runs, 243
  re-inits during the fuzz with the cap never hit; si-client-test 92/0
  before and after; 0 flush timeouts, 0 panics; card proven idle at detach,
  modules unloaded. Open, not findings: (1) five fault storms (up to ~8 M
  IVs each, ih_overflows 12125), the big ones GCR faults on VMID 8 starting
  the moment a re-init finished, so a leftover from before the reset, not
  live fuzzing; the driver should also mute a VMID's repeat faults until
  its queue is gone. (2) SDMA0 faults from a user blob (05:21, 06:03) and
  CPF faults: find the path. (3) Type 0x04 EOP IVs (doorbells 0x20, 0x28,
  0x2c) unexplained. (4) ~280 W for a few seconds after every re-init
  (likely the VRAM scrub). Kernel log for 21:13-22:00 and 08:00-10:00 lost
  to newsyslog rotation (keep 5): long runs should keep more. Logs:
  claude/project-thread-33aauq b6ce1c32 (docs/r9700-runs/fz24h-2963f5db/).
  Correction (2026-11-15): the storms were not reset leftovers. Each was a
  fuzzed ACQUIRE_MEM (w0 0xc0065802) whose GL2 range op covers the whole
  VA; client page tables are empty by design, so every 4 KiB page raises
  one fault IV. They looked post-reset only because the si-fuzz supervisor,
  blocked in its canary run, missed "lost" and the blob kept going.
- **2026-11-15 05:4x, 1 h fuzz diagnostic (5eff3373): per-VMID mute does not
  work.** New si-client-test test 16 (that ACQUIRE_MEM) reproduces the
  storm on demand: 3.8 M fault IVs, ~1865 IH overflows. Clearing the
  CONTEXTn_CNTL fault-interrupt bits of the faulting VMID did not slow it.
  5eff3373 also let a new queue inherit a muted CONTEXTn_CNTL through the
  MES ADD_QUEUE template (fixed in 0069dc1f).
- **2026-11-15 07:01 to 08:25, 1 h fuzz diagnostic (0069dc1f): PASS, storm
  contained.** si-client-test 95/0 before and after, test 16 PASS both times
  (+6161 fault IVs, +3 IH overflows, then one re-init, bystander VM clean).
  si-fuzz RESULT: PASS (0 findings; 245790 calls, 13 re-inits, cap never
  hit, 0 flush timeouts, 0 panics, card proven idle at detach). Findings
  for the root fix: all 15 mute readbacks are CONTEXTn_CNTL 0x3aaa807, so
  the seven interrupt-enable bits stay cleared (MES does not rewrite them),
  yet GCR (client 0xf) no-retry faults keep raising IVs; every fault batch
  of the run had 0 retry IVs. CONTEXTn_CNTL does not gate this source. The
  containment is detection: >4096 IVs within 3 ms of the mute, then an
  immediate mode 1 reset. Next candidate for a source-level stop:
  GCVM_L2_PROTECTION_FAULT_CNTL.CLIENT_ID_NO_RETRY_FAULT_INTERRUPT for the
  GCR client (global, not per VMID). The box's billing suspension during
  the run cut only its network. Logs: claude/project-thread-33aauq ef569f1c
  (docs/r9700-runs/fzdiag-0069dc1f/).
- **2026-11-15 09:24 to 10:48, confirming 1 h run (0069dc1f): PASS, same
  as 07:01.** si-client-test 95/0 before and after, test 16 PASS both times
  (+6161 fault IVs, +3 IH overflows each); si-fuzz 0 findings (249066
  calls); 16 re-inits, cap never hit; 12348 fault IVs, 0 retry; 13 mute
  readbacks all 0x3aaa807; 2 "still faulting after the mute" (+4114 IVs in
  3 ms), each followed at once by mode 1 reset. Logs:
  claude/project-thread-33aauq f54f655c (docs/r9700-runs/fzdiag2-0069dc1f/).
  Decision (Shankar, 2026-11-15): 0069dc1f's detect-and-reset is the storm
  fix; no global GCR fault-interrupt mask.
- **2026-11-15 11:23 to 12:46, 1 h fuzz diagnostic (5e11d762): PASS.**
  si-client-test 97/0 before and after; test 16 as 0069dc1f (+6161 IVs,
  +3 overflows, one re-init); si-fuzz 0 findings (249374 calls, 13
  re-inits, cap never hit), 0 flush timeouts, 0 panics, card proven idle
  at detach. EOP IVs from the MES pipe now decoded as MES host interrupts
  (src_data[0] bits 31:26 = type): at the end type 1 x30 (a queue MES could
  not preempt; doorbells 0x20-0x2c), type 6 x23 (once per (re-)init), type
  8 x2320 (API fences); no unrouted EOPs left. New test 17 (fault default
  page shared by all VMs) passed both times but is weak: the reader's
  shader wave never got past its faulting load before the driver killed
  it (~150 us), so its out page kept the poison and no data could cross
  either way; a reader whose faulting read completes (CP DMA) is still to
  test. First run with the runner's own kernel log (.kern, 9445 lines, no
  gaps). Logs: claude/project-thread-33aauq d5089858
  (docs/r9700-runs/fzdiag-5e11d762/).
- **2026-11-15 13:01 to 14:25, 1 h fuzz diagnostic (caede735, zero_va on):
  si-fuzz PASS, si-client-test 97/2 both times, both FAILs test
  expectations.** Empty client VA now maps a read-only zero page:
  vm_faults over the fuzz fell from 6184 (5e11d762) to 18, IH overflows 0,
  isolation.dummy_dirty 0. Test 17's reader now completes and reads 64/64
  zeros (no pattern); the writer's store is a write-permission fault
  (status 0xc41040) that never reaches the fault default page, so the
  positive control (+0 dirty scrubs) expected the wrong thing. Test 16's
  ACQUIRE_MEM raises no fault at all: its queue hangs, and the hang path
  (REMOVE and MES RESET refused) resets the GPU ~9 s in; the bystander was
  submitted into that reset (EIO). Both checks fixed after the run. 15
  re-inits, cap never hit, 0 flush timeouts, 0 panics, card proven idle at
  detach. Logs: claude/project-thread-33aauq cb502ed6
  (docs/r9700-runs/fzdiag-caede735/).
- **2026-11-15 14:48 to 16:13, 1 h fuzz diagnostic (si-fuzz 4933be80,
  kmods caede735): PASS.** si-client-test 99/0 before and after, tests 16
  and 17 pass with the fixed expectations: 16's range ACQUIRE_MEM hangs (+1
  fault IV, 0 overflows), one re-init, bystander clean; 17's store to empty
  VA never reaches the fault page (+0 dirty scrubs), the reader gets 64/64
  zeros. si-fuzz 0 findings (266221 calls, 14 re-inits, cap never hit),
  ih_overflows 0, dummy_dirty 0, vm_faults 29 at the end, 0 flush timeouts,
  0 panics, card proven idle at detach. Logs: claude/project-thread-33aauq
  0315da7d (docs/r9700-runs/fzdiag-4933be80/).
