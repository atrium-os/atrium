# Solum: a thin hypervisor for Atrium

**Status: dropped 2026-12-01** (previously accepted 2026-11-27; nothing beyond P0 nested-bhyve prototyping was built). Shankar asked: "thin hypervisor
over bare metal for Atrium without affecting performance. Can bhyve be this hypervisor?
Should we build one with Rust instead to tailor it for Atrium with jails?" The goals, in
his words: "crash protection, security, abstracting devices with standardised interfaces,
passthrough when required for performance with necessary safeguards", and "performance
should be near native, hence the 'thin' part".
**Related:** [gpu-security-model.md](gpu-security-model.md),
[fresco-f4-split.md](fresco-f4-split.md) §F4e, [fresco-recovery.md](fresco-recovery.md),
[tpm-boot.md](tpm-boot.md), [arca.md](arca.md),
[tessera-encryption.md](tessera-encryption.md), [kernel-hardening.md](kernel-hardening.md),
[jail-sysfil.md](jail-sysfil.md), [device-assignment.md](device-assignment.md),
[wifi.md](wifi.md), [bluetooth.md](bluetooth.md), [hospes.md](hospes.md),
[x86_64-port.md](x86_64-port.md), [r9700-bare-metal.md](r9700-bare-metal.md),
`docs/reviews/2026-11-07-linux-compat-scoping.md`,
`docs/reviews/2026-11-07-freebsd-kernel-security-rust.md`.

## 0. Why Solum was dropped (2026-12-01)

Following an architecture audit on 2026-12-01, Atrium officially retired Solum before any S0 hypervisor code was written (the obsolete P0 nested-`bhyve` Mac scripts `scripts/solum-p0*` were removed alongside this update):

- **Zero cross-subsystem dependency:** Nothing in product code and no other spec in `docs/spec/` depended on Solum.
- **Native isolation already covers most of the driver threat surface:** Bluetooth (`Vinculum`), HID input (`Tactus`), and untrusted filesystems (`Capsa`) run in jailed/Capsicum user-space Rust; Wi-Fi (`Aura`) uses custom Rust kmods plus jailed `aura-mlme`/`aura-keys` with no `net80211`/`wpa_supplicant`; GPU isolation uses per-client VMIDs, MES queue resets, VRAM scrubbing, and `frescod` epoch replay; and app-to-kernel isolation relies on `jail-sysfil` plus the stripped `ATRIUM` kernel (which Solum would not protect anyway since all jails remain in one main kernel).
- **Disproportionate TCB, hardware constraints, and dual-path tax:** Delivering a multi-arch Type-1 hypervisor (VMX/SVM/EL2, VT-d/AMD-Vi/SMMUv3 with interrupt remapping, PCIe/ACS/FLR quirks, ACPI S3 resume/AML quirks, sealed shared-memory links, and a KVM-shaped guest-domain API to replace nested `bhyve`), plus maintaining a permanent non-Solum fallback path and a 25-feature Vaahana emulation backlog (`docs/reviews/2026-11-27-solum-vaahana-requests.md`), collides with consumer `arm64` (almost none have EL2 + UEFI + TPM 2.0 + GICv3/ITS + SMMUv3) and `x86_64` desktop hardware realities.
- **Replacement direction:** Focus on universal, single-architecture FreeBSD security foundations — [tpm-boot.md](tpm-boot.md) (TPM 2.0 sealing, measured/secure boot in jailed `arcad`), in-kernel `dmar(4)`/`smmu` enabled by default, `jail-sysfil` enforcement (`mode = 2`), `atrium-gpu-amd` silicon isolation/fuzz gates, and (if needed later) per-process IOMMU domains (`devassign`) directly on FreeBSD's `dmar`/`smmu`.

The remainder of this document is kept as a historical design record so future threads understand the constraints evaluated before dropping it.

## 1. Short answer

- **bhyve cannot be the shipped hypervisor.** It is type-2: `vmm.ko` lives inside a
  FreeBSD host kernel and the device models are a C process on it. Under Atrium it would
  put a whole second FreeBSD kernel at the bottom (bigger, not thinner), it has no PCI
  passthrough on arm64 (15.0 added arm64 bhyve without it), and it cannot protect a guest
  from its host. It is still useful twice: as the **prototype** of this architecture on
  amd64 before any Solum code exists (§8, P0), and for Linux guests on machines without
  Solum.
- **Build Solum: a small Rust type-1 hypervisor tailored to Atrium.** Atrium (FreeBSD +
  our kmods + every jail) runs as the **main domain** at near-native speed. Solum owns only
  what it must: CPU virtualisation, memory ownership, the IOMMU, interrupt routing, and a
  tiny scheduler. It has no device emulation of its own.
- **"Thin" decides every device.** Each device class gets one of two modes (§5):
  - **Passthrough** to the domain that uses it, for the hot paths: the GPU and display, the
    NVMe disk, wired NICs. Atrium's native drivers run on the real hardware with IOMMU
    confinement, so the cost is the second stage of address translation and nothing else:
    no exits on I/O, interrupts delivered straight to the guest.
  - **A driver domain or driver process behind a standard interface**, for devices that
    are slow but crash-prone and parse hostile input: Wi-Fi (Aura and its firmware), USB
    host controllers, Bluetooth radios, audio codecs, card readers. The interface is not
    an emulated device: it is the protocol Atrium's own service for that class already
    speaks (Lyra rings, Tactus events, HCI, file operations, Ethernet frames), carried on a
    Solum **link** (§5.2). At these data rates the hop is not measurable; a crash restarts
    the domain and Atrium carries on. virtio stays for guests we don't write (the Linux
    lane). Study: `docs/reviews/2026-11-27-solum-device-interfaces.md`.
- **Graphics gets an Atrium-specific option:** the standard interface for the GPU is
  Fresco itself. A later **graphics domain** (frescod plus `atrium-gpu-amd` with the GPU
  passed through) keeps rendering native, and a GPU driver crash becomes a Fresco server
  restart that apps already survive by replay (fresco-recovery.md). No virtual GPU.
- **Security** comes from four things: drivers that parse hostile input leave the main
  kernel; the main kernel can drop most hardware drivers (it needs the link driver plus
  the passthrough drivers); a protected **vault** domain holds Arca's root keys and locked
  personas' keys out of the main kernel's reach; and Solum freezes kernel text and signs
  module loads.
- **Crash protection** at three levels (§6): a driver domain restarts alone; a graphics
  domain restarts and clients replay; a main-kernel panic is dumped by Solum and the main
  domain warm-restarts without firmware, with storage and display domains still up.
- **Jails, jaild, portcullisd, Tessera, Laminar and Fresco's protocol do not change.**
  Apps stay jails inside the main domain; nothing about the app model moves into VMs.
- **Recommendation:** accept the architecture, prototype its topology on bhyve on the
  R9700 box (P0, no new code), then build Solum on amd64 first (S0, a hypervisor that does
  nothing, with a stop rule if it misses the near-native gates in §9), then arm64.

## 2. Goals and non-goals

| goal (Shankar) | what it means here | how (section) |
|---|---|---|
| near-native performance | main-domain CPU, memory, GPU, disk and wired network within the §9 gates of bare metal | identity-like stage-2 with large blocks, passthrough for hot devices, no exits in steady state (§4, §5) |
| crash protection | a crashing driver does not take the desktop down; a main-kernel panic does not lose the machine's state silently | driver domains, graphics domain, Solum crash dump and warm restart (§6) |
| security | a compromised driver or main kernel reaches less | domains, smaller main kernel, vault, kernel text freeze (§7) |
| standardised device interfaces | the main kernel sees the same few interfaces on any hardware | Atrium class protocols on Solum links for every abstracted class, the same on machines without Solum; Fresco for graphics; virtio only for foreign guests (§5) |
| passthrough with safeguards | hot devices go direct, and cannot DMA, interrupt or reset their way out | IOMMU with interrupt remapping required, whole-group assignment, config-space filter, reset policy (§5.3) |

Non-goals: running several general-purpose OSes side by side as equals (a Qubes-style
desktop), live migration, overcommitting memory, and moving apps out of jails into VMs.

## 3. Options considered

### 3.1 bhyve

- **What it is.** `vmm.ko` (VT-x/EPT, AMD-V/NPT; on arm64 an EL2 world switch with stage-2
  and GICv3 emulation) plus `bhyve(8)`, a Capsicum-sandboxed C process holding every device
  model (virtio net/blk/9p/rnd/input/console, NVMe, AHCI, xHCI, HDA, framebuffer, TPM).
  PCI passthrough (`ppt`) on amd64 only. Jail support via `allow.vmm` (and
  `allow.vmm_ppt`, which must never reach an untrusted jail). arm64 and RISC-V arrived in
  [FreeBSD 15.0](https://www.freebsd.org/releases/15.0R/relnotes/), without passthrough.
  BSD-2.
- **As the bottom layer** the topology would be: a stripped FreeBSD host, Atrium as a
  guest with the GPU passed through, driver domains as further guests. Its limits for
  Shankar's goals:
  - *thin*: the host kernel is a full FreeBSD kernel, and every exit to a device model
    goes through it to a user process.
  - *crash protection*: any device the host keeps a driver for takes everything down when
    it crashes; avoiding that means passing every device to some guest.
  - *security*: the host can read every guest; nothing protects the vault from it.
  - *passthrough*: amd64 only; AMD GPU passthrough is fragile (reset), and arm64, our first
    architecture, has none.
  - *two schedulers*: the host's and Atrium's, with Atrium's vCPUs as host threads.
- **Verdict:** a good prototype vehicle on amd64 (P0) and the VM engine for Linux guests
  where Solum is not running. Not the product.

### 3.2 Other existing hypervisors

| candidate | licence | why not |
|---|---|---|
| Xen | GPL-2 | licence; dom0 model puts a full kernel in the TCB |
| pKVM, KVM | GPL-2 | licence; read for design only |
| seL4 (+ CAmkES VMM) | kernel GPL-2 | licence |
| Jailhouse, NOVA | GPL-2 | licence |
| Hafnium | BSD-3 | Arm only, built as an FF-A secure-partition manager next to TF-A; C |
| Bao, ACRN | Apache-2.0, BSD-3 | static partitioning for embedded / automotive; no dynamic memory or device moves; C |
| Cloud Hypervisor, Firecracker, crosvm, OpenVMM | Apache-2.0/BSD-3, Apache-2.0, BSD-3, MIT | VMMs: user processes on KVM, MSHV, WHP or HVF, not a bottom layer. Their virtio crates serve the Linux lane, and the virtio-net code the net link (§5.2) |

### 3.3 Why a tailored Rust hypervisor

- Atrium needs exactly one big domain at full speed and a few small ones; a general
  hypervisor carries scheduling, emulation and management we would switch off.
- The interfaces are ours already: the class protocols of Atrium's own services, Fresco for graphics, Aqueduct-style
  rings for the vault, jaild-style signed policy for which domain owns what.
- Rust by default for new kernel-level code (LANGUAGE-POLICY, D2); permissive licence.
- Both architectures from one design: EL2 on arm64, VMX root (then SVM) on amd64.
- Expected size: on the order of 15 to 20 thousand lines of Rust for the core, with the
  driver back ends living in domains, not in Solum.

## 4. Solum's shape

### 4.1 Layers

```
 main domain (Atrium)           driver domains            vault        graphics domain (later)
 FreeBSD + kmods + jails        net-wifi, usb, audio ...  (no_std)     frescod + atrium-gpu-amd
 link driver, passthrough       real driver + link back end
 drivers for GPU/NVMe/NIC
 ------------------------------------------------------------------------------------------
 Solum (EL2 / VMX root): stage-2 tables, IOMMU, interrupt routing, scheduler, hypercalls,
                         boot measurement, crash capture
 ------------------------------------------------------------------------------------------
 hardware
```

### 4.2 Memory

- Every physical page has one owner: Solum, a domain, or "shared between two named
  domains". Solum's own tables track it.
- The main domain's stage-2 is fixed at boot: its memory is a few large contiguous ranges
  mapped with 1 GiB (or 2 MiB) blocks, so the second-stage walk costs almost nothing on a
  TLB miss and Solum never takes a stage-2 fault in steady state. No ballooning, no
  overcommit, no demand paging by Solum.
- Small domains get fixed reservations at boot from a signed domain manifest (§4.6).
- A link's arena is pages shared by exactly two sides, named in the manifest; neither side
  can map anything else of the other (§5.2).

### 4.3 CPU and scheduling

- The main domain gets one vCPU per physical CPU, each pinned, so Laminar sees the real
  topology and keeps all its scheduling decisions. Solum never preempts it for timeslicing
  on its own account.
- Driver domains and the vault have one vCPU each and run only on the **service CPUs**
  (§4.4), a small set (one core, or one SMT pair) named in the manifest. They run when
  there is work: an interrupt for their device or a link kick from the main domain. Solum
  runs them on a service CPU, for as long as they have work, at higher priority than the
  main domain's vCPU there, then returns. This is the only scheduling Solum does: a
  per-CPU priority run queue with a budget per domain so a looping driver domain cannot
  starve the main one (it is stopped and restarted, §6.1).
- amd64: Solum takes the CPU back for driver domains and watchdogs with the **VMX
  preemption timer** (armed only while a driver domain has pending work or a watchdog is
  due) and with **NMIs** it sends itself (NMI exiting on). These, and external-interrupt
  exiting, are on only on the service CPUs (§4.4). MSR and I/O bitmaps pass everything
  except virtualisation control, IOMMU and a few MSRs; VMX hidden in CPUID. **Main's x2APIC
  ICR is passed through** (no exit per IPI, no need for IPIv): an IPI, NMI or INIT that main
  sends to a service CPU causes a VM exit there (external-interrupt and NMI exiting are on,
  and INIT always exits in VMX non-root), so it reaches Solum, never the vault or a driver
  domain. The worst main can do with it is a storm of exits on the service CPUs, a denial
  of service, which §11 accepts. An IPI with SMI delivery mode raises an SMI on any CPU,
  which is one more reason the SMI port filter is best effort and SMM isolation is what
  bounds SMM (§5.6 item 4).
  Passing the ICR through is safe only with these rules:
  - **Every physical CPU is under VMX before main runs, always.** Solum starts every CPU in
    the machine, including those the MADT marks disabled or online-capable and SMT
    siblings left unused, before main's first instruction. It never executes VMXOFF.
    Offline CPUs are parked in a VMX-root HLT loop (INIT is latched there and SIPI
    ignored). On resume from S3, Solum brings every AP back under VMX before main runs.
    A SIPI to a CPU outside VMX would start main's code in host mode, with full control
    of the machine; these rules make that impossible.
  - **The service CPUs' own LAPIC is virtual to main.** On open CPUs the x2APIC MSRs
    (0x800–0x8FF) are passed through. On service CPUs main gets a different MSR bitmap: its
    writes to TPR, SVR, EOI, the LVT entries (LINT0/1, timer, error), TSC_DEADLINE and
    SELF_IPI go to a virtual APIC (APICv's virtual-APIC page where the CPU has it, trapped
    and emulated otherwise). Otherwise main could raise TPR or clear the SVR enable bit and
    stop every interrupt reaching Solum or a driver domain there, or EOI a vector a driver
    domain is handling. This is the only amd64 place where main's APIC accesses exit, and
    only for main's threads on the service CPUs.
- arm64: nVHE, the main domain at EL1 with direct access to its own GIC redistributors and
  CPU interface. The **distributor (GICD) and the ITS are trapped and emulated** by Solum for
  the routing and enable state of interrupts that belong to other domains, so main cannot
  reroute or mask a driver domain's SPIs or LPIs; main's own interrupts go straight through
  the emulation's fast path. SGIs (`ICC_SGI1R_EL1`, main's IPI path) are **not** trapped:
  service CPUs run with `HCR_EL2.IMO` set, so an SGI that main sends to one is taken at EL2
  by Solum, and main's EL1 `ICC_*` accesses there go to the virtual `ICV_*` interface, so
  main can't touch the service CPUs' physical CPU interface. **Redistributors:** every CPU's
  `RD_base` frame is trapped (stage-2), on open CPUs too, because it holds `PROPBASER` and
  `PENDBASER`, and on many GICs one LPI property table is shared by all redistributors
  (`CommonLPIAff`). Solum programs every redistributor's `PROPBASER` and `PENDBASER` with
  tables in Solum's memory before main runs, so main can neither disable nor reprioritise a
  driver domain's LPIs nor point the tables at memory it controls. Without an ITS,
  `GICR_SETLPIR`/`CLRLPIR` also sit in `RD_base` and are covered by the same trap. `RD_base`
  is touched at boot and power transitions, not in the I/O path. Open CPUs' `SGI_base`
  frames stay direct; the service CPUs' `SGI_base` frames are trapped too, so main can't
  disable the PPIs and SGIs Solum relies on there (its EL2 timer). Stage-2 faults on those pages, HVC, and SMC (checked against a
  PSCI allowlist and forwarded) are the traps.
- So "no device emulation" holds, but Solum does emulate parts of the **interrupt
  controller** (GICD and ITS on arm64, and the service CPUs' redistributor frames). Those emulations
  are small, fixed register sets and are part of Solum's fuzzed surface (§7.4).

### 4.4 Interrupts

Every interrupt source belongs to the domain that owns the device. Solum refuses to pass
a device through on a machine without interrupt remapping.

**Service CPUs.** The manifest names a small set of CPUs (default one core, or one SMT
pair so the vault never shares a core with main) as service CPUs. Driver domains and the
vault run only there. Main still runs on every CPU, service CPUs included, so Laminar
sees the whole machine. The two kinds differ in one thing:

- **Open CPUs** (all but the service ones): main runs with external-interrupt exiting off
  on amd64 (`HCR_EL2.IMO` clear on arm64). Every interrupt that arrives goes straight to
  main's own handlers, with no exit, and no other domain ever runs there.
- **Service CPUs:** external-interrupt and NMI exiting on (`IMO` set on arm64). Every
  interrupt there exits to Solum, which runs the owning driver domain or re-injects the
  interrupt into main.
- Solum owns the interrupt-remapping tables (and the GIC distributor and ITS on arm64),
  so it routes **every interrupt of a driver domain's device to a service CPU**, never to an
  open one. Main's device interrupts go to open CPUs. If main asks for one of its
  interrupts on a service CPU, it gets it, at the price of an exit each time.

The result is near-native interrupt delivery for main on hardware **without** posted
interrupts or GICv4.1 (the i9-9900K, and very likely the R9700 box's Xeon E-2288G): main's
NVMe, NIC and GPU interrupts land on open CPUs and never exit. The cost is confined to
the service CPUs, where main's threads see an exit per interrupt; Laminar can be told to
keep interrupt-heavy and latency-critical threads off them. The same mechanism gives the
safety profile its reserved cores (safety study §3.2).

Rules on the service CPUs:

- **Vault calls run to completion.** A vault call is bounded in length and runs with
  external interrupts held; main's IPIs to that CPU stay pending until it returns. So main
  cannot single-step the vault with a stream of IPIs and probe the caches and predictors
  in between (the SGX-Step pattern).
- **Core scheduling.** "One SMT pair" means that while the vault or a driver domain runs on
  one sibling, Solum pulls the other sibling out of main (an IPI and an exit per vault
  call) and keeps it idle until the call returns. Solum flushes on entry **and** on exit
  (IBPB, L1D flush, VERW on MDS-affected CPUs such as the i9-9900K). Neither the i9-9900K
  nor the E-2288G has cache allocation (CAT), so the last-level cache stays shared with
  main, and the vault's crypto has to be constant-time. All of it is counted in §9.
- **Vectors are doorbells, not messages.** An IPI from main can carry a driver domain's
  vector or Solum's own, and look exactly like the real one. So every cross-CPU request
  inside Solum carries its meaning in a Solum-owned mailbox, and the vector only says
  "look". Driver domains tolerate spurious interrupts. An NMI is checked the same way: a
  mailbox entry means it's Solum's, otherwise it's re-injected into main.
- **NMIs into Solum** use their own IST stack, are safe when nested, and are rate-limited,
  so an NMI storm from main is a slowdown on that CPU and nothing more.
- **arm64 Group 0:** service CPUs set `HCR_EL2.FMO` along with `IMO`, and `ICC_SGI0R_EL1`
  and `ICC_ASGI1R_EL1` are trapped (`ICH_HCR_EL2`), so a Group-0 SGI from main can't arrive
  as an FIQ in the vault's EL1.
- **Steal time:** Solum reports the time a service CPU spent on other domains to main as
  steal time, so Laminar's accounting stays right.

Where the hardware has them, posted interrupts (APICv with VT-d posted interrupts, AVIC)
and GICv4.1 direct injection remove even the service CPUs' exits for main's interrupts,
and would let driver domains run on any CPU. They are an improvement, not a requirement.

How the variants compare:

- **amd64 with posted interrupts** (APICv plus VT-d posted interrupts; AVIC on AMD):
  interrupt remapping posts each device interrupt to its owning vCPU's descriptor. Main's
  device interrupts arrive with no exit. External-interrupt exiting is on, but only Solum's
  own vectors and posted-interrupt notifications for vCPUs that aren't running reach it.
- **amd64 without posted interrupts** (for example the i9-9900K, and very likely the R9700
  box's Xeon E-2288G, also Coffee Lake: to be confirmed from its VMX capability MSRs): with external-interrupt exiting off, every
  physical interrupt on a CPU running main would go straight to main's IDT, including the
  ones that belong to a driver domain, so it has to be on. **Every device interrupt then
  exits** and Solum re-injects it into its owner. That costs roughly an exit and an entry
  per interrupt. Interrupt moderation in the NIC and NVMe drivers keeps the rate down,
  and §9's interrupt-latency and NVMe gates are measured on such a machine as well as on
  one with posted interrupts. A machine without posted interrupts and without driver
  domains (everything in main) can keep external-interrupt exiting off.
- **arm64 with GICv4.1**: LPIs (MSIs) go straight to the owning vPE, with no exit.
- **arm64 without GICv4.1**: Solum takes physical IRQs at EL2 (`HCR_EL2.IMO`) and injects
  them through list registers, with an exit per interrupt, as on amd64 without posted
  interrupts. On a machine where only main owns devices, `IMO` can stay clear while main
  runs.

With service CPUs, the "exit per interrupt" cases above apply only on the service CPUs;
open CPUs never exit on interrupts in any variant. So current hardware without posted
interrupts runs main near native too, and §9 checks it on such a machine.

### 4.5 Hypercalls

The main domain's whole attack surface on Solum. A fixed, small set: share/unshare pages
with a named domain, kick a domain, query domain state, restart a driver domain the
manifest lets it restart, load a kernel module region (§7.3), read Solum's version and
measurement. Arguments are frame numbers and small integers, bounds-checked; Solum parses
no variable-length data at all. Driver domains get an even smaller set: kick, interrupt
ack, and DMA-map requests limited to their own pages.

### 4.6 The domain manifest

Which domains exist, their memory, which PCI functions each owns, which links join
them, and who may restart whom: one TOML file, signed with the Opifex base key role (which depends on the deferred key
ceremony: until then, development builds sign with a development key and say so),
measured by the loader with Solum (tpm-boot.md §5). It is rendered from validated tokens
like other Atrium policy files. The main domain cannot change it at run time; it can only
ask for the moves the manifest allows (for example "this USB device may go to the Linux
VM").

### 4.7 Boot

UEFI → Atrium loader → Solum (a separate image, measured into a PCR, verified under secure
boot) → Solum starts the vault and driver domains from images in the boot set → the main
domain kernel starts with stage-2 already on; it never runs unconfined. With
`solum.disable=1` on a dev boot, or a CPU without the extensions, the loader starts the
kernel directly as today: same kernel, with native drivers for everything.

### 4.8 Hardware virtualisation: what Solum uses

Solum is built on the CPUs' own virtualisation support; there is no other way to be thin.
Without it, the options are binary translation or a paravirtualised kernel, each slower
and far larger. Solum needs the base features, uses the rest when present, and the
machine runs without Solum when the base features are missing (§4.7).

| need | Intel | AMD | Arm | use in Solum |
|---|---|---|---|---|
| base (required) | VT-x, EPT, unrestricted guest | AMD-V (SVM), NPT | EL2, stage-2 translation, VMID | trap-free main domain on its own stage-2 |
| large stage-2 blocks (required for near native) | EPT 2 MiB / 1 GiB | NPT 2 MiB / 1 GiB | stage-2 block descriptors | main domain's memory mapped in a few huge blocks (§4.2) |
| IOMMU with interrupt remapping (required for passthrough) | VT-d with IR | AMD-Vi with IR | SMMUv3 (stage 2, or nested stages) | §5.3 safeguards |
| interrupt delivery without exits | APICv, posted interrupts | AVIC, x2AVIC | GICv4.1 direct vLPI and vSGI injection | optional: removes the remaining exits on the service CPUs and lets driver domains run anywhere (§4.4); not required, since open CPUs never exit on interrupts |
| tagged TLBs | VPID | ASID | VMID | no TLB flush on a domain switch |
| execute-only and per-mode execute for kernel text | MBEC | GMET | stage-2 XN per EL (FEAT_XNX) | §7.3 kernel text freeze |
| page-table protection | HLAT, paging-write | — | — | later: protect the main kernel's page tables (§7.3 left this out) |
| fast domain switch without an exit | VMFUNC EPTP switching | — | — | candidate for vault calls and link kicks; measure in S1 before relying on it (it has known side-channel caveats) |
| cache and memory-bandwidth partitioning | RDT (CAT, MBA) | QoS (L3 CAT) | MPAM | keep the vault and the driver domains from evicting the main domain's cache; also blunts cache side channels (§11) |
| confidential computing | TDX (Xeon) | SEV-SNP (EPYC) | CCA / RME (few parts yet) | optional: where present, the vault could run so that even Solum cannot read it. Not on client CPUs today, so not required |

What Solum deliberately does **not** use: nested virtualisation for the main domain (the
Linux lane's guests are Solum domains, not guests of guests), and the CPU's VM-exit-heavy
emulation paths (no emulated devices).

## 5. Devices

### 5.1 Per class

| class | mode | interface the main domain sees | why |
|---|---|---|---|
| GPU + display (R9700) | passthrough to main (S-phase); graphics domain later (§5.4) | the real device / Fresco | bandwidth, MES user queues and doorbells must be direct; near native is non-negotiable here |
| NVMe | passthrough to main | the real device | Tessera's I/O path; an extra hop would cost latency at NVMe rates |
| wired NIC | passthrough to main | the real device | throughput and latency; option: net domain if the NIC's driver is untrusted |
| Wi-Fi (Aura) | net driver domain | Ethernet-frame link (virtio-net header) | firmware and 802.11 frame parsing are hostile input; crash-prone; Wi-Fi rates are far below the link's ceiling |
| USB host controllers | usb driver domain | Tactus events for HID, Lyra rings for USB audio, file operations for sticks (FAT/exFAT parsed in the domain), HCI for Bluetooth, per-device USB transfers for jailed user-space drivers (CCID) | descriptor and file-system parsing from any plugged device; hot-plug faults |
| Bluetooth radio | with USB (it is USB) | as above | firmware loader and HCI parsing |
| HD audio / codecs | audio driver domain (or driver process) | Lyra stream rings and clock | crash-prone codec drivers; audio rates are tiny |
| cameras (USB UVC, MIPI on arm64 boards) | usb domain or a driver process | a **frame stream**: Lyra-style rings of sealed frame buffers (format, size, stride, timestamp on the shared clock), with control records for mode, exposure and focus | UVC descriptor and payload-header parsing, MJPEG left undecoded for the consumer's jailed decoder; a camera is a privacy device, so the stream opens only through a grant (an app capability plus an indicator drawn by frescod's trusted chrome lane, not by Forum, so no app or shell bug can hide it), never by default |
| SD / card readers, serial, sensors | driver domains or processes | file operations, byte streams | low rate, rare drivers |
| TPM | vault | none (main domain asks the vault) | keys (§7.2) |
| platform (timers, interrupt controller, power) | Solum / main direct | real hardware | performance and simplicity |

A "driver domain" is a minimal FreeBSD kernel from our fork (a new `ATRIUM-DD` config with
only that domain's drivers, no network stack unless it is the net domain, no jails, no
user accounts) plus one Rust back-end process serving the class protocol over a link. It
is for the C drivers we keep. A driver rewritten in Rust instead becomes a **driver
process**: a jailed user-space process in the main domain with the device's BARs mapped,
an IOMMU domain of its own that Solum programs, and interrupts as events. It restarts at
process cost and needs no guest kernel (study §6.1). Both kinds serve the same protocols,
so main's services need no code for either. Their protection differs: a driver process
confines its device's DMA and crashes cheaply, but sits on the main kernel's syscall
surface and in memory the main kernel controls, so it is not a boundary for hostile
input that a domain should parse (study §6.1).

### 5.2 Links, not virtio

Study: `docs/reviews/2026-11-27-solum-device-interfaces.md`. In short, virtio assumes a
trusted device side that can see all of the driver's memory, an emulated transport, and
rare resets. A driver domain is untrusted, Solum emulates nothing, and restarts are
routine. So:

- A **link** joins two sides named in the manifest. Its **arena** is a fixed set of pages
  shared by those two only: rings of fixed-size records (packed-ring layout and event-index
  suppression borrowed from virtio), and a data area addressed by **offset and length**,
  bounds-checked on every use. No physical addresses ever cross.
- **Bulk data** moves by copy (small records, network frames), by **seal** (the producer
  writes in place, then Solum makes the pages read-only to both sides until released, so
  nothing can change after it has been checked), or by **donation** (pages change owner).
  The thresholds are measured in S1.
- **Kick:** a doorbell hypercall that injects a virtual interrupt into the peer, suppressed
  while the peer is already busy.
- **Epoch:** Solum increments it when either side restarts. Everything in flight fails, and
  each class protocol says what it replays (as Fresco clients replay after a frescod
  restart).
- The **protocols** are Atrium's (study §5.3), registered as Aqueduct classes. On a machine
  without Solum the same driver service runs as a jailed process and serves the same
  protocol over a socket, so lyrad, tactusd, Vinculum and Capsa see one interface either
  way.
- **virtio** stays for guests we don't write (the Linux lane, §8), with back ends jailed in
  the main domain, where Atrium is the trusted side.

### 5.3 Passthrough safeguards

A device passes through only if all of these hold, checked by Solum at boot and on every
move:

1. An IOMMU with interrupt remapping is present and on (VT-d with IR, AMD-Vi, SMMUv3).
2. The whole IOMMU group goes to one domain (the R9700's group is its switch ports, the
   GPU and its HDMI audio function, x86_64-port §6), and ACS isolates the group, or the
   manifest pins the whole bridge.
3. DMA is mapped only to the owning domain's own pages; peer-to-peer and ATS are off
   unless the manifest names the pair.
4. Config space is filtered: BAR sizing and placement, the MSI/MSI-X capability and table,
   the expansion ROM, and the power-management and reset capabilities go through Solum;
   vendor capabilities pass.
5. Reset on every move and every domain restart (FLR, then secondary bus reset, then a
   per-device quirk); a device that cannot be reset is pinned to one domain for the boot,
   never moved.
6. Firmware the device loads comes from the signed boot set or the owning domain's own
   verified files (tpm-boot.md, gpu-security-model §6), never from another domain.
7. **No persistence through device firmware.** A domain that owns a device could rewrite
   its flash (NVMe Firmware Download/Commit, a NIC's EEPROM, a GPU's VBIOS or option ROM),
   and an option ROM runs in UEFI before Solum on the next boot. So: Solum filters NVMe
   admin commands on passthrough controllers only where it can (it cannot see a
   passed-through controller's queues), so the real controls are firmware ones. The loader
   requires signed option ROMs or turns option ROMs off (Atrium needs none: the console
   is efifb or the native driver); NVMe firmware slots are locked with the controller's
   own write-protect where it has one; and the vault's seal includes PCR 2 and 3 (option
   ROM code and configuration), so a changed option ROM opens nothing. A legitimate VBIOS
   or option-ROM update therefore needs the recovery key once (§7.2). **Left over:** a
   device whose flash can be rewritten from its own driver and that runs that firmware
   without UEFI measuring it (NVMe or NIC firmware) can keep a foothold *in the device*,
   with DMA confined by the IOMMU. That is in the threat model, not solved.
8. **IOMMU mappings for the main domain are static.** Main's passthrough devices get one
   IOMMU domain that maps all of main's memory, built at boot with superpages (1 GiB or
   2 MiB), mirroring main's stage-2 **permissions as well as its layout**: frozen kernel
   text, read-only data and module text slots (§7.3) are read-only or unmapped for main's
   devices, so a main kernel with a write bug cannot have a disk or NIC DMA over its own
   frozen code. Solum updates this domain at freeze time and on every module load, in the
   same step as the stage-2 change. Main's `busdma` then does no hypercall per map, which is
   what makes the §9 NVMe and NIC gates possible. Solum changes that table only when pages
   leave main or change protection (donation, a link arena, a **seal**: a sealed page leaves
   main's static domain as well as the producer's device domains) and invalidates the IOTLB,
   waiting for completion, before reporting the change done. Where the hardware has nested translation (VT-d scalable mode
   second stage, SMMUv3 stage 1 + stage 2), main may keep its own first-stage tables for
   in-guest isolation between its devices without exits. Driver domains and driver
   processes get their own small IOMMU domains.

### 5.4 The graphics domain (later)

frescod and `atrium-gpu-amd` move into their own domain with the GPU passed through.
Apps in the main domain still speak Fresco; the transport becomes shared pages plus a
kick instead of a Unix socket (Fenestra already proves the scene stream crosses a
boundary well). Rendering stays native, because the driver runs on the real GPU. What it
buys: a GPU driver fault or a GPU hang takes down the graphics domain only, and clients
replay their scenes (fresco-recovery.md §3). What it costs: one hop per scene update, not
per pixel. Gate it on the §9 frame-time numbers; until then the GPU stays in the main
domain.

### 5.5 The driver model in the main domain

FreeBSD's driver model (newbus probe and attach, `bus_space` for registers, `busdma` for
DMA, the interrupt framework, `PNP_INFO` and devmatch) stays as it is. device-assignment.md
§3.2 rates it strong, and Atrium's kmods already use it. Routing every driver through
Solum hypercalls would turn passthrough into exits and break the near-native goal, and
it would give nothing a domain or a driver process doesn't already give. Solum fits into
the model as one more bus and one more `busdma` mode, and a non-Solum boot uses the model
untouched.

What changes, all of it additive:

1. **Main sees only what it owns.** Solum gives main an ACPI (or device tree) and PCI view
   with the devices of other domains removed: their functions read as absent in config
   space, and their DMAR/IVRS/IORT and MCFG entries are trimmed. newbus never probes a PCI
   function main doesn't own, so no driver needs to know about Solum. The DSDT cannot be
   trimmed without rewriting AML, so main's ACPI namespace still shows other domains'
   device objects; their methods fault where they touch those devices (§5.6 item 4).
2. **`solumbus`:** a newbus bus driver that enumerates main's links from the manifest
   (one child per link, with the protocol class as its PNP id). Link class drivers attach
   with ordinary probe and attach. The frame link becomes an `ifnet`; the others hand an
   fd to the user-space service (lyrad, tactusd, Vinculum, Capsa) through dispensatord, as
   device nodes are handed today.
3. **`busdma` on Solum:** passthrough devices keep using `busdma` unchanged. Under Solum the
   IOMMU backend runs in static-domain mode (§5.3 item 8): a load is an identity mapping
   that is already there, with no hypercall. Only donation, sealing and module freezing
   change mappings, and those are Solum's calls, not drivers'.
4. **User-space PCI drivers** (driver processes, study §6.1): FreeBSD has none today
   (device-assignment.md §3.2). Add one small kernel interface, `devassign`, used only by
   dispensatord. It detaches a device's kernel driver (`devctl detach`), maps the BARs into
   one jailed process (without config-space mirrors or the MSI-X table), asks Solum for an
   IOMMU domain over that process's pinned pages, and delivers interrupts as kevents. It
   is the PCI counterpart of `ugen` and `hidraw`. The rules:
   - **Whole groups only:** the whole IOMMU group goes to the process, with ACS or no
     peer-to-peer (§5.3 item 2).
   - **Handover:** take the device out of main's static IOMMU domain and reset it (FLR or
     bus reset) before the process's domain is attached, so DMA the kernel driver left
     running cannot land in the process's pages.
   - **Interrupts are MSI or MSI-X only.** A device that can only do shared INTx is
     refused (or, by quirk, its line stays masked until the process acknowledges each
     interrupt), so a stalled process cannot storm the kernel.
   - **Config access** the driver needs (bus master enable, PM state, reading its
     capabilities) goes through filtered `devassign` calls, never an ECAM mapping.
   - **Teardown** when the process exits or crashes, in this order: clear bus mastering or
     reset the device; switch its IOMMU domain to blocking; invalidate the IOTLB and wait
     for completion; only then unpin and free the pages. Any other order lets the device
     DMA into pages that already belong to someone else.
   - **Without Solum:** `devassign` refuses unless the machine has an IOMMU with interrupt
     remapping on (user-space DMA without them amounts to root). FreeBSD's `dmar` and
     `smmu` have no per-process domain API today, so this is new kernel work in the fork,
     not a fallback that already exists.
5. **Moving a device** between main and a domain is detach in main (`devctl detach`, then
   Solum's move with the §5.3 reset), then attach in the domain. Main's newbus sees a
   removal, as for a hot-unplug.
6. **Driver domains** (`ATRIUM-DD`) run the same FreeBSD drivers with the same model,
   plus a link back end. No driver code is written twice.

### 5.6 Weak spots in the driver model, and what Solum changes about them

device-assignment.md §3.2 rated two parts of FreeBSD's model weak, and Solum adds two
more places where the model meets the hypervisor. Each one, and what to do:

1. **Late binding** (only unattached devices are re-probed; no "better driver takes
   over"). Already handled for the desktop by dispensatord's claim step
   (device-assignment.md §4.3: `rebind` for the GPU, `detach` and `devmatch_blocklist`
   for user-space owners). Solum makes it matter more, because devices now leave and come
   back at run time. So moves are an explicit dispensatord sequence, not a hot-plug
   emulation: to give a device away, `devctl detach`, then `devctl delete`, then Solum's
   move; to take it back, Solum's move, then `devctl rescan` of the parent bus, then the
   claim rules run again as for a fresh device. No virtual hot-plug slot is emulated.
   **Do:** add the move sequence to dispensatord with S3 (first driver domain).
2. **Unit numbers are reused** (`hidraw0` after an unplug can be another device). Already
   handled by dispensatord's stable id (location, serial or BDF, and a generation bumped
   on every detach; device-assignment.md §4.2 item 4). Under Solum: a move bumps the
   generation as a detach does, so a device that went to a domain and came back is a new
   device to every owner and starts hidden; `solumbus` children are named by the
   manifest's link name, which is stable across boots, never by unit number. **Do:**
   nothing new beyond that rule.
3. **PCI config space** is how a driver could break isolation even on a device it owns:
   reprogramming a BAR or a bridge window to overlap another domain's MMIO, rewriting MSI
   addresses, or enabling SR-IOV functions Solum does not know about. Solum therefore
   traps main's config space too: the ECAM pages of functions main does not own are
   unmapped from its stage-2 (reads return all-ones, the "absent" answer); the ECAM pages
   of functions it owns are **read-only** in stage-2, so every config write exits. Writes
   to BARs, bridge windows, the MSI and MSI-X capabilities, SR-IOV control and
   resizable-BAR control are checked against the manifest's address map, and other writes
   are replayed as they are. On amd64 the legacy **CF8/CFC** ports are trapped too, with the
   same rules. Devices whose BARs mirror config space need a quirk entry, for main's own
   devices as for passthrough ones. Config writes happen at boot and when interrupts are set up,
   not in the I/O path, so this costs nothing in §9. **Do:** part of S2.
4. **ACPI, power and sleep.** The main kernel runs the ACPI interpreter, and AML
   firmware code can touch any I/O port or MMIO address, including the resources of
   devices in other domains. Sleep (S3, s2idle) hands the CPU to firmware and back, and the
   resume vector would bring the main kernel back up without Solum underneath. The plan:
   - **main keeps the platform role** (AML, embedded controller, GPIO, power button, lid,
     battery, sleep requests), like dom0 in Xen. That gives main control over the
     other domains' power, which is only a denial-of-service risk, and §11 already accepts
     that main can deny service.
   - AML accesses to resources the manifest gives another domain **fault and are logged**
     rather than reaching the device; firmware that needs them goes into a per-machine
     quirk list in the manifest.
   - **Solum owns the resume path, and main cannot go around it.** Sleep is entered by a
     write of SLP_TYP and SLP_EN to the PM1a/PM1b control registers (or the hardware-reduced
     sleep control register), and the waking vector lives in the FACS. So Solum **traps
     those registers** (I/O bitmap on amd64, stage-2 on MMIO-mapped ones), maps the **FACS
     read-only** to main, and treats a trapped sleep write as the sleep request itself: it
     stops the driver domains and the vault, saves its own state, writes its own waking
     vector, and performs the sleep write. On wake Solum restores itself, re-checks the
     IOMMU and stage-2 tables, resumes the domains, then resumes main. Main never gets the
     CPU after wake without Solum underneath.
   - **The S3 boot script** (the firmware's record of chipset state to replay on resume)
     must live where main cannot write it: firmware that keeps it in SMRAM or a LockBox.
     Firmware that keeps it in ACPI NVS that main can write is not supported for sleep
     under Solum (s2idle only, which never leaves the OS); the machine list in the
     manifest says which.
   - **SMIs** run in SMM, which sits below Solum. AML and main can raise them (the APMC
     port 0xB2 and others), and SMI handlers that take a buffer address from the caller
     are a known way out of any hypervisor. Solum traps SMI-raising ports for main and
     passes only a per-machine allow-list from the manifest's quirk list (WMI, backlight
     and some EC methods will need entries). Where the CPU and firmware offer **SMM
     isolation** (Intel PPAM / STM, AMD SMM Supervisor), Solum requires it on, and the
     allow-list can be wider. The allow-list is best effort: on Intel, writes to PCH
     registers main owns (BIOS_CNTL, TCO, GPIO and GPE routing) can also raise SMIs, so
     SMM isolation is what actually bounds this. Either way SMM firmware is in the TCB
     (§11).
   - Power transitions of a domain's device are the owning domain's to request, over a
     small **platform link** to main's ACPI service. They are split: **Solum** performs the
     device's own part (the PMCSR D-state write in the PCI PM capability, which it already
     filters, §5.3 item 4), and **main** runs only the platform part (power-resource
     methods, `_ON`/`_OFF`, GPIO and EC). A `_PS0`/`_PS3` method that touches the device's
     own config space or MMIO cannot run in main and needs a quirk entry saying which part
     Solum does.
   - **Reset and power-off go through Solum.** The FADT `RESET_REG`, port 0xCF9, the
     keyboard-controller reset and the S5 sleep write are trapped; Solum stops the driver
     domains, has the vault wipe its keys, and only then resets or powers off. The vault
     also sets the **TCG Memory Overwrite Request (MOR)** bit while it holds keys, so the
     firmware wipes RAM after any reset Solum didn't perform (a crash, a reset button).
   **Do:** a new build step for sleep and ACPI (S2a, after S2), with a gate: 100 sleep
   and wake cycles, each followed by an isolation recheck (a main read of a vault page
   still faults).

Not changed, after a look: **devd** stays as the reader of `/dev/devctl`. It is a root
C++ daemon with string-typed events, but dispensatord already parses its output with a
bounded, fuzzed parser, and replacing it would not be Solum work. **Hardware coverage**
(new Wi-Fi chips, laptop sensors) is the real weakness of FreeBSD's drivers, and Solum
does not change it: a Linux driver domain would bring GPL code into the shipped system,
which the licensing policy rules out.

### 5.7 Access, debugging, traps and power

**Who can reach Solum.** Solum has no users, no shell, no login and no network. People
reach it only through Atrium:

- **`solumd`**, a small jailed Rust service in main with its own uid, is the only holder
  of `/dev/solum` (devfs ruleset pinned to its jail, binary and uid, as for other device
  grants). The kernel side of `/dev/solum` turns a few ioctls into hypercalls.
- **Curia** gets a "Hypervisor" page and the CLI gets **`solumctl`** (Shankar's rule: a
  CLI for everything the GUI does). Both talk to `solumd`.
- **Reading:** anyone in the session can see Solum's version and measurement, each
  domain's state and its restarts. Exit counters, seal timeouts, vault call counts and
  crash records reveal the activity of the vault and other domains, so they are
  admin-only, and the session view shows them only as coarse totals. These come from a fixed-size ring of fixed-size event records that Solum
  writes read-only to `solumd`; there is no free text.
- **Acting:** restarting a domain or moving a device, only where the manifest allows it,
  needs the administrator role (Curia's admin authentication, as for other system
  settings). That role is policy inside main, not a boundary against a compromised main
  kernel; the boundary is that the manifest allows only these moves.
- **Never from Atrium:** changing the manifest, reading another domain's memory, changing
  IOMMU or stage-2 tables. A new manifest arrives as a signed Opifex base update and takes
  effect at the next (measured) boot.

**Debugging Solum.** Most of it happens with no hardware at all: Solum under Vaahana
(or, until Vaahana has the feature, QEMU) is debugged with the emulator's own gdbstub, which can break into Solum, single-step it and read every domain's memory.
On real hardware:

- A **debug build** of Solum (a different image, so a different measurement: the vault's
  seal does not open and the recovery path applies, §7.2) carries a **GDB remote stub**
  (the `gdbstub` crate, MIT/Apache-2.0) on a **physical UART** Solum owns. A BMC's
  serial-over-LAN (as on the R9700 box) is allowed only when the BMC sits on an isolated
  management network, since the stub can read all memory, vault included. While a debug
  build runs, Curia and Forum show a permanent "debug hypervisor" banner.
- **Debug images can't be swapped in.** Debug Solum is signed only with a development key
  that release machines' secure boot does not accept. Release Solum ignores
  `solum.freeze=0`, and `solum.disable=1` boots the kernel without Solum (so without the
  vault, §7.2), never a debuggable Solum. When the recovery key is asked for, the prompt
  says why (no Solum, a changed PCR 2 or 3, a debug image, a changed manifest), so a
  person is not tricked into typing it into a debuggable boot.
- **Break-in:** a break sequence on that serial port, or the BMC's NMI button, makes
  Solum stop every CPU (NMI or SGI) and enter the stub. From there it can debug Solum
  itself and also any domain from below: the main kernel's vCPUs, registers and memory,
  without ddb or kgdb in the kernel. That replaces today's "dump the guest with QEMU
  before resetting" on hardware (AGENTS.md).
- **Release builds have no stub, no break-in and no trace,** only the crash record
  (§6.3) and the counters. The platform's external debug ports (Intel DCI, Arm JTAG and
  CoreSight) must be locked by firmware on a release machine, since they reach below
  Solum; Solum reports their lock state where the platform exposes it.
- **Performance counters:** main keeps the PMU on its own CPUs for `hwpmc`/`perf`, and
  Solum saves and restores the PMU around every switch to another domain, so the
  counters neither leak nor count other domains' work. Solum's own exit trace (a debug
  ring of exit reason, address and time) exists only in debug builds.

**What traps, in one place.** Everything else runs natively.

| traps (exits to Solum) | when it happens | in the I/O path? |
|---|---|---|
| hypercalls (links, seals, status) | link kicks, seals, `solumd` | kicks only, batched |
| stage-2 faults | only bugs or attacks | no |
| config-space writes (ECAM read-only pages, CF8/CFC) | boot, interrupt setup, device moves | no |
| interrupt-controller parts: GICD and ITS routing, the service CPUs' redistributors (arm64) | interrupt setup | no |
| every interrupt, IPI and NMI that arrives **on a service CPU** (§4.4) | driver-domain interrupts, and main's threads there | only on the service CPUs |
| sleep, reset and power-off registers, FACS writes | sleep, reset, shutdown | no |
| SMI-raising ports | AML methods that use SMM | no |
| a few MSRs (virtualisation control, IOMMU, debug) and, on Intel, `CPUID`, `XSETBV` and `GETSEC` (VMX always exits on these) | boot and rare calls | no |
| trace and profiling hardware: Intel PT (`IA32_RTIT_*` MSRs, allowed only with the VMX "PT uses guest-physical addresses" control, Ice Lake and later, otherwise off); arm64 SPE and TRBE kept under EL2 with `MDCR_EL2` (E2PB, E2TB) | when a tool turns tracing on | no |
| INIT and SIPI on amd64 (they always exit on the target CPU in VMX non-root; offline CPUs are parked by Solum as main vCPUs waiting for SIPI) | CPU hotplug and boot | no |
| the preemption timer (amd64) or EL2 timer (arm64) | only while a driver domain has work or a watchdog is due | no |

Not trapped for main: `HLT`, `MWAIT` and `WFI` (idle runs natively), page faults,
system calls, timer interrupts (TSC-deadline through APICv, the Arm generic timer
directly), and device I/O on passthrough devices.

**Sleep and energy: Solum's role.** Main stays the owner of energy policy (Laminar, the
power posture, energy-policy.md); Solum keeps only what isolation needs and adds no
wake-ups of its own.

| state | who decides | what Solum does |
|---|---|---|
| CPU idle (C-states) | main (Laminar) | nothing: `HLT`/`MWAIT`/`WFI` run natively. A driver domain or the vault going idle returns the CPU to main |
| CPU frequency (P-states: HWP, CPPC, SCMI) | main | passes the controls through; a domain can't change another's frequency except through main, which is only a denial-of-service risk |
| CPU on and off (hotplug; PSCI `CPU_ON` and `CPU_OFF` on arm64, INIT/SIPI on amd64) | main | intercepts, so every CPU comes up in Solum first and then enters main; a CPU running another domain is not taken offline under it |
| device D-states | the owning domain | Solum does the PMCSR write; main runs the platform AML (§5.6 item 4) |
| s2idle (modern standby) | main | waits until every domain is idle, then lets main idle the package |
| S3 (suspend to RAM) | main asks | Solum traps the sleep write, quiesces the domains and the vault, owns the waking vector, and re-checks its tables on wake (§5.6 item 4) |
| S4 (hibernate) | not offered under Solum | a hibernation image holds unlocked personas' keys and data outside their key group (at-rest rule) and can't include the vault; off on Solum machines |
| S5 (power off) and reset | main asks | Solum stops the domains, the vault wipes its keys, then Solum powers off or resets (§5.6 item 4) |

Energy gate, added to §9: idle package power and wake-ups per second under Solum within
run-to-run noise of bare metal, and S3 entry and exit times within 10 % of bare metal.

## 6. Crash protection

### 6.1 Driver domains

Solum notices a crash (the domain's kernel panics and calls Solum, a watchdog on its
budget, or a vCPU stuck in a fault loop), captures its memory to a buffer, resets its
devices (§5.3 step 5), and restarts it from its boot image. Every link to it moves to a
new epoch; each record carries the epoch it was written under, and a record from an old
epoch is refused. A link's arena is not reused for the new epoch until the device that
could DMA into it has been reset, so stale DMA from the dead domain cannot land in new
buffers. The main domain's protocol clients see "epoch changed" and replay. Effects: Wi-Fi
drops and rejoins, a USB stick remounts, audio glitches; nothing else stops. Three crashes
in a minute and the domain stays down, and Curia says which device is gone (as for a
missing daemon today).

### 6.2 Graphics domain

As 6.1, then frescod's epoch increases and clients replay (fresco-recovery.md §2–§3). The
screen goes dark for the restart time.

### 6.3 Main domain

On a main-kernel panic or a hard hang (watchdog), Solum freezes the main domain's vCPUs,
resets the passthrough devices, and restarts the main kernel from the boot set without
going through firmware. The vault keeps running, so each persona's unlock still needs the
passcode after the restart, as at boot.

**Dumps are off by default.** A main-domain dump holds the keys and data of every unlocked
persona, so writing one anywhere would break the at-rest rule (AGENTS.md). Two modes:

- **Default:** no memory dump. Solum keeps a small fixed-size crash record (panic string,
  registers, backtrace frames, Solum's exit log), with no main-domain data pages, in its
  own memory, and hands it to the restarted kernel.
- **Debug policy** (set in the signed manifest, for development machines): the dump is
  encrypted to a **debug key** whose public half is in the manifest and whose private half
  is never on the machine, then written to a reserved dump partition by a **minimal NVMe
  write path inside Solum** (one admin queue and one I/O queue on the passthrough
  controller, after the controller reset, polled, writes only to the dump partition's LBA
  range). This is the one device driver Solum carries, and it exists only in builds with
  debug policy. It replaces today's "capture with QEMU's `dump-guest-memory` before
  resetting" (AGENTS.md) on real hardware.

If the GPU does not reset cleanly (x86_64-port §6), the restarted main domain comes up on
efifb, not the R9700, until the next full reboot; Curia says so.

## 7. Security

### 7.1 What moves out of the main kernel

The Wi-Fi stack and firmware loader, USB host controllers and every device's descriptor
parsing, audio codecs and card readers. The main domain kernel config can drop those
drivers on Solum machines, which matters: the 2026-11-07 review counted 44 advisories
reachable from app jails, and the driver share of them goes away or into a domain that
holds no secrets and can be restarted.

What does not change: jails still share the main kernel. The per-jail syscall and ioctl
filter (jail-sysfil.md) stays the defence there. Solum does not make apps into VMs.

### 7.2 The vault

A no_std Rust domain of a few thousand lines: key derivation, AEAD unwrap, signing, and
the TPM client, with the TPM's MMIO assigned to it. It holds Arca's user root key and
machine store key after unlock, the signing keys Arca uses but never releases, and each
persona's key-group wrapping key. arcad keeps policy, the courier and the IPC with apps
and talks to the vault over one shared ring of fixed-size records. The rule "apps use
secrets, never read them" extends to "arcad uses keys, never reads them".

- **Tessera:** when a persona unlocks, the vault unwraps its volume key for the main
  kernel (Tessera's crypto runs there). When it locks, the kernel wipes the key; only the
  vault can unwrap it again. A main-kernel compromise while a persona is locked gets
  nothing of that persona.
- **TPM:** on Solum machines the vault is the sole TPM owner (amends tpm-boot.md
  decision 1). Sealing binds PCRs that include Solum's measurement, so a boot without Solum
  cannot open the vault's keys.
- **Anti-hammering in the vault:** passcode checks happen in the vault, rate-limited by
  the TPM's dictionary-attack counter (tpm-boot.md §4.2), so a main kernel that holds the
  vault's ring still cannot guess passcodes faster than the lockout allows.
- **Booting without Solum** (`solum.disable=1`, a CPU swap, Solum removed) cannot open
  keys sealed to Solum's PCRs. Every persona key is therefore wrapped twice: once by the
  vault's sealed key, and once by the recovery key that tpm-boot.md §4.2 already requires.
  **Every** non-Solum boot asks for the recovery key; no arcad-owned seal for a
  `solum.disable=1` boot is kept on disk (one would let anyone who picks that boot entry
  open the keys without the vault), and the next Solum boot checks and deletes any such
  seal it finds. The same recovery path covers a changed PCR 2 or 3 after a GPU VBIOS or
  other option-ROM update (§5.3 item 7) and a manifest whose debug policy was turned on
  (§6.3): the manifest is measured, so changing it changes the PCRs. Setup and Curia say
  which mode the machine is in.
- **Honest limits.** An attacker who owns the main kernel:
  - can ask the vault to sign or unwrap while they hold the machine, as with a TPM;
  - sees the passcode the next time the person unlocks a persona, because input, Forum
    and Vestibulum run in the main domain, and can then have the vault unwrap that persona.
    "Locked personas stay locked" holds only until the next unlock on the compromised
    boot;
  - cannot copy the keys off, guess passcodes past the TPM lockout, or keep using the keys
    after a clean, measured reboot (with item 7 of §5.3's firmware residue as the
    exception). A trusted input path (a vault-owned keyboard and a secure display region)
    would close the passcode gap; it is out of scope here.

### 7.3 Kernel code integrity

After boot the main kernel asks Solum to freeze its text and read-only data in stage-2
(read-only and executable; everything else non-executable at EL1/ring 0). A kernel write
bug can then no longer patch code.

Signed module loads must not make Solum a parser of variable-length data (§4.5), and the
signature must cover what actually runs, after relocation. So modules are **linked at a
fixed address** at build time: Opifex's signing step relocates each `.ko` for its slot in a
reserved module region and signs the final image and its slot. At load time the kernel
copies the image into the slot's pages and makes one hypercall with the slot number and
the frame list. Solum hashes those pages (fixed size, page-aligned, no parsing), checks
the hash against a **signed module table** loaded and measured with Solum at boot (a
fixed-size array of slot, text length, rodata length, data length and hash records;
the hash covers the whole image). Then it freezes the module's text and read-only data
(read-only, executable for text) and leaves its `.data` and `.bss` pages writable and
non-executable. Modules not in the table never become executable. The costs: a module set
is fixed per base release, which already matches Opifex's signed base updates; and each
module image is tied to one exact kernel build and one load address, so the module region sits
at a fixed address per build and module addresses are not randomised on Solum machines
(no KASLR for modules; the same holds for the kernel image if its base is fixed for the
signed table).

Not compatible with the freeze, and off on Solum machines: DTrace `fbt` and `kinst`
probes (they patch kernel text), kernel live patching, and anything else that writes
code. DTrace `sdt` probes and other providers that do not patch text keep working. Debug
boots (`solum.freeze=0`, honoured only by debug Solum images) allow `fbt` for development. Kernel data and page tables stay
unprotected; HLAT-style protection (§4.8) is later work.

### 7.4 Solum's own surface

The hypercall ABI (§4.5) is fuzzed with cargo-fuzz on the handlers built for the host. So are the other inputs Solum reads: the firmware tables it parses at boot (ACPI DMAR, IVRS, IORT, MADT, and the device tree on arm64), PCI capability lists, and the interrupt-controller register emulations (§4.3). Each is variable-length firmware or device input, so each parser bounds every count and length before use and refuses rather than guesses.
Solum has no network, no file system and no parser of variable-length input. A debug
build logs to a serial port Solum owns; a release build exposes only its version and
measurement.

## 8. Interaction with the rest of Atrium

- **Jails, jaild, portcullisd:** unchanged inside the main domain. jaild gains
  `allow.vmm`-style grants only for the Linux lane's VM host, which on Solum machines asks
  Solum for a guest domain instead of loading FreeBSD's `vmm`.
- **dispensatord** (device-assignment.md) stays the policy point for which jail gets which
  device. On Solum machines it sees devices through their links (a stick is a file
  link the usb domain offers) and asks Solum only for moves the manifest allows.
- **Fresco / frescod / F4e:** unchanged in the S-phases. F4e's per-window VMs are GPU
  address spaces, unrelated to Solum domains.
- **Tessera:** unchanged on disk and in the kernel; its keys come from the vault (§7.2).
- **Arca:** splits into arcad (policy) and the vault (keys), §7.2.
- **Laminar:** unchanged; it schedules pinned vCPUs that map 1:1 onto CPUs.
- **Linux lane** (linux-compat-scoping §6): on Solum machines, Linux guests are Solum
  domains whose virtio back ends run in a jailed process in the main domain (bhyve's
  model, on Solum instead of `vmm.ko`); elsewhere, bhyve.
- **Kernel hardening:** `vmm` stays out of ATRIUM kernels (kernel-hardening.md); Solum
  machines do not need it.

### 8.1 Emulators and VMMs inside Atrium

Asked by Shankar: can Atrium run an emulator while Solum is running? Yes, in three cases:

1. **Pure software emulators** (an emulator interpreting or translating another CPU:
   Vaahana in full-emulation mode, console and retro emulators, QEMU TCG). These are
   ordinary user-space programs in an app jail and need nothing from Solum. They run at
   the same speed as on bare metal, since they never touch virtualisation hardware. A JIT
   needs the same writable-then-executable memory grant it needs today (W^X policy).
2. **Accelerated emulators and VMMs** (Vaahana or QEMU with hardware acceleration,
   bhyve, the Linux lane). Under Solum, main does not see VT-x or EL2 (§4.8 hides them), so
   these can't use `vmm.ko` or a KVM-style device directly. Solum instead offers a
   **guest-domain API**, shaped like KVM's: create a guest domain, give it memory from the
   emulator process's own pages (donated, so the process and the guest can't both write
   them unless shared), run a vCPU, and get each exit back to the process. The guest is a
   **sibling domain of main**, not a guest of a guest, so there is only one level of
   virtualisation and CPU-bound guest code runs at near-native speed. The emulator
   process stays the device model, jailed as bhyve is (§3.3), and `jaild` grants the guest
   API only to bundles whose manifest asks for it. Vaahana, bhyve's user space or any other
   VMM needs a small **Solum backend**, the way Cloud Hypervisor and OpenVMM have one per
   platform. Vaahana's wishes for the API, to be designed in S1: memory regions mapped
   from the VMM's own pages, with 4 KiB write-protect and dirty tracking; a run call that
   returns a KVM-style exit record (MMIO and port I/O with data, system-register or MSR
   access, HLT/WFI, shutdown); batched register get and set; MSI injection and an
   interrupt-window exit; an eventfd-like doorbell for queue kicks; guest debug
   (single-step, hardware breakpoints); and a blocking wait for the next exit.
   The cost: an exit that needs the device model goes guest, then Solum, then
   main's kernel, then the process, so two world switches more than under KVM on bare
   metal. I/O-heavy guests should use virtio with event suppression; CPU-bound guests
   don't notice.
3. **Emulating a machine that itself runs a hypervisor** (developing Solum inside an
   Atrium that runs on Solum, or any guest that needs VMX or EL2). That needs nested
   virtualisation, which Solum does not offer (§4.8). Either the emulator implements VMX
   or EL2 in software (slow, functional only), or that work runs on a machine booted
   without Solum (§4.7). Solum development itself is done that way.

On machines without Solum, accelerated emulators use `vmm.ko` (bhyve) as today.

## 9. Performance gates

Main domain under Solum against the same kernel and binaries on bare metal, at least 3
runs per arm, exits counted by a positive-controlled counter:

- CPU and memory: `lat_syscall` and app launch through jaild < 1 %; a large `cargo build`
  < 2 %.
- Tessera on passthrough NVMe: sequential and 4 KiB random I/O < 2 % throughput, < 5 µs
  p99 latency added.
- Wired network on a passthrough NIC: throughput and RTT within run-to-run noise.
- frescod on the R9700: p50 and p99 frame time on the noisy-neighbour and Navigator scroll
  runs, and GPU submit latency, within noise.
- Interrupt latency on passthrough devices: < 5 µs added at p99, measured on a machine with
  posted interrupts and on one without (§4.4); the second also reports the cost per
  interrupt at the NIC's and NVMe's real interrupt rates.
- Exits per second in steady state: near zero; a steady stream is a bug.
- Energy: idle package power and wake-ups per second within noise of bare metal; S3 entry
  and exit within 10 % (§5.7).
- Link classes (Wi-Fi, USB, audio, cameras): line rate of the device, audio latency within
  one period, input latency < 1 ms added.
- Switch costs, measured and counted against the gates above: the side-channel flushes on
  each switch into a driver domain or the vault (IBPB, L1D flush, VERW where the CPU needs
  them), the kick round trip, and how often the vault's SMT co-scheduling takes a sibling
  away from main (§11).
- The service CPUs' cost: exits per second there and main's throughput on them, against the
  same CPUs on bare metal (§4.4).

## 10. Build order

| step | what | gate |
|---|---|---|
| **P0** | prototype the topology on bhyve on the R9700 box (amd64): FreeBSD host, Atrium as a guest with the R9700 and NVMe passed through, Wi-Fi/USB in a second guest over virtio (bhyve has no links) | the §9 numbers for passthrough vs bare metal, and the cost of a hop for the slow classes, measured before Solum code exists. No product code |
| **S0** | null Solum on amd64: boots from the loader, launches the unchanged kernel on large-block EPT, everything passed through | boots to frescod on the R9700; §9 CPU, NVMe, GPU gates. **Stop rule:** if missed and not fixable, stop lane S |
| **S1** | memory ownership, hypercalls, domain manifest, the link (arena, kick, epoch, seal, donate) with a test domain that echoes | a main-domain read of another domain's page faults (positive control first); copy vs seal vs donate and kick latency measured, thresholds fixed |
| **S2** | IOMMU ownership and §5.3 safeguards; main's static superpage IOMMU domain (§5.3 item 8), small domains for the rest; option-ROM and firmware-slot policy | a DMA to another domain's page faults; group, reset and config-filter checks; GPU gates still met |
| **S2a** | ACPI and sleep under Solum (§5.6 item 4): platform link, AML fault logging and quirks, Solum-owned resume, wake sources in driver domains (`_PRW` and GPE in main, PME in the owning domain) | 100 sleep and wake cycles on the R9700 box, each followed by an isolation recheck; a wake from a USB keyboard on the usb domain's xHCI |
| **S3** | first driver domain: usb (xHCI) serving Tactus, file and USB-transfer links; restart path (§6.1) | kill the domain mid-copy: the stick remounts, nothing else stops |
| **S4** | vault with the TPM (§7.2); arcad's vault ring | arca-vm-test.sh passes; vault memory unreadable from root in the main domain; sealing fails without Solum |
| **S5** | net domain (Aura Wi-Fi), audio domain | crash and restart gates per class |
| **S6** | kernel text freeze and signed module loads (§7.3); main-domain crash dump and warm restart (§6.3) | a text write from a test kmod faults; a forced panic dumps and restarts |
| **S7** | arm64 (EL2 nVHE) | S0–S6 gates under Vaahana (EL2), then on arm64 hardware with EL2 |
| **S8** | graphics domain (§5.4) | frame-time gates; GPU fault restarts with client replay |

P0's numbers cover passthrough and the virtio hop only; the vault, seal, kick and
interrupt-emulation costs exist only in Solum and are first measured in S1 and S2.

Test platforms: **Vaahana**, Atrium's own emulator, instead of QEMU (Shankar,
2026-11-27), for everything functional: nested VMX and EL2, the IOMMU, ACPI sleep, the
TPM and the debug stub. What Solum needs from it is listed in
`docs/reviews/2026-11-27-solum-vaahana-requests.md`, ordered by build step. Vaahana's answer
(`docs/reviews/2026-11-27-solum-vaahana-gap-list.md`): nested virtualisation is passed
down to the host, not emulated. amd64 work runs on Vaahana's x86 KVM machine on the
Hostkey box (i9-9900K; no APICv, posted interrupts or IPIv, so it exercises §4.4's service-CPU
design), and arm64 work through HVF's EL2 on the M4 Max (nVHE support still to be probed).
Nothing in the list is fully there yet; Vaahana's own order of work is in that file. Numbers come
from the R9700 box, natively over PXE (x86_64-port §5). Until Vaahana has a feature a step
needs, that step's functional check runs on the R9700 box (Linux KVM nested VMX) or under
QEMU TCG, and the check script says which one it used.

### 10.1 Mac P0 as built

The dedicated host in `~/atrium-vm/solum-p0` runs FreeBSD arm64
`main-n291737-77e6a5a66898` under Virtualization.framework. Its nested EL2
uses nVHE and exposes neither PMUv3 nor NV2. The six host checks in
`scripts/solum-p0-mac.sh check` pass. The §9 hardware measurements still
require the R9700.

Apply these patches from `scripts/solum-p0/` to that upstream revision in
the order shown, then cross-build the arm64 VMM module on the Mac.

| Patch | Change |
|---|---|
| `vmm-no-pmu.patch` | Skip unimplemented PMU register accesses on reset and world switch. |
| `vmm-vgic-lifetime.patch` | Skip v3 backend teardown when its private IRQ array was never initialized. Initialize late-created vCPUs against the attached controller and reject duplicate attachment. VM detach precedes vCPU cleanup, so the VM-wide attached flag cannot decide which locks to destroy. |
| `vmm-vcpu-yield.patch` | At the interrupt-disabled re-entry check, return to userspace for a pending AST or owed preemption. Resume from the current saved guest PC with a zero-length synthetic exit. |
| `vmm-vgic-retire-eoi.patch` | Snapshot the EOI status and each guest list register at EL2. Clear the hardware entries identified by EISR after copying them, so the host can service interrupts while vGIC software reconciles the saved guest state. |
| `vmm-vgic-trace.patch` (optional) | Sample HCR, MISR, EISR and ELRSR on guest exit, and HCR/MISR in the L1 maintenance filter at most once per CPU per second. Build `vgic_v3.c` with `KDTRACE_HOOKS` for a matching DTrace-enabled host. Load `dtraceall` and run `dtrace -s vgic-exits.d` over SSH during bring-up. |

On November 28, the diagnostic build without the EOI correction recorded
guest HCR/MISR/EISR/ELRSR = `1/1/1/fe` and host HCR/MISR = `0/1`.
List register 0 still reported EOI while L1 serviced PPI 25. L1 counted
14,416,259 such interrupts and the vCPU was still present after the run
deadline. Earlier guest-exit samples alone had shown only `1/0/0/ff`.

With the EOI correction, FreeBSD L2 booted to its serial login prompt. The
guest-exit probe still observed EOI, and L1's interrupt table through login
showed zero PPI 25 deliveries (`vmstat -i` omits zero-count sources). A host
ASan/UBSan fixture also exercised v3 cleanup after failed attach, creation
on both sides of attachment, duplicate attach and teardown after detach.
The fixture used mock locks and controller callbacks.

The tested diagnostic module has SHA-256
`c52b4fe974ffbb79a8042082e1977699897d693d997888eb1092899e9fac9d12`.
On a fresh dedicated L1 boot, explicitly load `/root/p0-eoi/vmm.ko` before
running the host gate. The default module on disk contains the earlier PMU
fix. The local build inputs and toolchain are in `~/atrium-vm/solum-p0/{src,obj}`.
Evidence under `~/atrium-vm/solum-p0/evidence/` includes the original
`td2` textdump, `run-dd5e11c6` for the first exit trace,
`run-hostppi.L5rrSj` for the positive host-PPI control and `run-eoi.knSv7Y`
for the corrected FreeBSD boot. L2 UART output was streamed over SSH to Mac disk.

A second corrected boot used Atrium kernel `atrium-os-9f2eed03a36c` on a
standalone copy of the FreeBSD UFS image. The loader selected
`/boot/kernel.atrium/kernel`, the kernel identified itself as `ATRIUM`, and
the guest reached `ttyu0` login. This tests the kernel with FreeBSD userland.
The copied UFS needed a preen before staging. Only the kernel was staged,
so devmatch reported missing linker hints. After login, SIGTERM to the
verified bhyve PID released the vCPU. L1 confirmed the process was gone,
destroyed the VM, checked for open disk references and removed the copy.
The SSH session carrying the signalled process returned 255. A separate
SSH session verified the teardown. See `run-atrium.DTKeS8` for the staged
kernel hash, console, probe and cleanup logs. The next functional gate is
two live guests exchanging data over virtio.

## 11. Risks

- **Near-native depends on hardware features:** interrupt remapping, posted interrupts or
  GICv4, large stage-2 blocks, clean device reset. Machines without them run without Solum
  (§4.7), not slower.
- **GPU reset:** unknown whether the R9700 resets cleanly between domain restarts
  (x86_64-port §6); until known, the GPU is pinned to one domain per boot.
- **Availability:** a hostile main kernel can starve domains; Solum guarantees
  confidentiality and integrity of other domains, plus the driver-domain budget, not the
  main domain's fairness to them.
- **Side channels** between the main domain and the vault or a driver domain: flushes on
  each switch (IBPB, L1D, VERW) cost time on every kick, and keeping the vault's SMT
  sibling idle means Solum **does** preempt main's vCPU on that sibling while the vault
  runs. That is an exception to §4.3's "never preempts", limited to vault calls, and both
  costs are counted in §9. No SMT
  sibling sharing while the vault runs; it runs rarely.
- **Firmware** (SMM, PSP, ME) stays above Solum, as in tpm-boot.md. SMM is in the TCB: Solum limits which SMIs main can raise and requires SMM isolation where the platform has it (§5.6 item 4), but a bug in an SMI handler is still outside what Solum can contain.
- **Fork changes:** `dmar`/`smmu` in a static-domain mode for main, the module-load hypercall, the link driver, the `ATRIUM-DD` config. Small, but ours to carry.
- **Size of the job:** a hypervisor is a security product. It needs its own review thread
  pass and fuzzing before any default boot uses it.

## 12. Licences

Solum, the vault and the back ends are ours (BSD-2). Likely crates: `x86_64`/`x86`,
`aarch64-cpu` (MIT/Apache-2.0), rust-vmm `virtio-queue` and device crates for the Linux lane and the net link
(Apache-2.0/BSD-3), each through `scripts/licence-audit.py`. bhyve (P0 only) is BSD-2. GPL
hypervisors are read for design only.

## 11a. A safety profile (study)

`docs/reviews/2026-11-27-solum-functional-safety.md` looks at an ADAS variant. The main
domain stays non-safety (QM); a `safety` build profile of the same Solum adds reserved
cores, cache and bandwidth partitioning, a cyclic schedule, E2E protection on links that
cross criticality, a health monitor, and lockstep (hardware first, Solum's software
lockstep for small deterministic tasks). Not built. What Solum does now to keep it
possible: `no_std` with no `alloc` in hypercall and exit paths, a bound on every handler,
manifest room for partitions, and reserved E2E fields in link records (study §6).

## 12a. Review, 2026-11-27

The code review thread's adversarial pass (15 findings) is folded in: firmware
persistence and option ROMs (§5.3 item 7, seal to PCR 2/3), seal TOCTOU and bounded
release (study §5.1–§5.2), the vault's real limits, anti-hammering and the non-Solum boot
path (§7.2), static superpage IOMMU domains for main (§5.3 item 8), fixed-address signed
modules and the DTrace `fbt`/`kinst` conflict (§7.3), interrupt-controller emulation, the
preemption timer and IPIs (§4.3), dumps off by default with a debug-key mode and Solum's
own NVMe write path (§6.3), switch and side-channel costs in §9, driver processes stated
as weaker (§5.1, study §6.1), per-record epochs and arena reuse only after device reset
(§6.1), firmware-table fuzzing (§7.4), the camera indicator in frescod's trusted lane
(§5.1), the deferred key ceremony (§4.6), and P0's limits (§10).

A third pass (10 findings, on §5.5–§5.6 and the safety study) is folded in too: sleep
registers and FACS trapped, S3 boot script in SMRAM or a LockBox, SMI port allow-list and
SMM isolation (§5.6 item 4, §11); devassign handover and teardown order, whole groups,
MSI-only interrupts, filtered config calls, and an IOMMU required without Solum (§5.5
item 4); D-states split between Solum and main; reset and power-off through Solum with
MOR set by the vault; CF8/CFC and read-only ECAM for owned functions (§5.6 item 3); DSDT
not trimmed (§5.5 item 1); reserved manifest fields rejected and two-consumer seals for
lockstep (safety study). Vaahana's gap list surfaced one more correction: external-interrupt
exiting must be on wherever a driver domain's interrupts can arrive. The fix is service
CPUs (§4.4): driver domains and the vault run on a few CPUs with exiting on, main's
interrupts go to open CPUs with exiting off, and main's ICR is passed through, so current
hardware without posted interrupts stays near native. A fourth pass on §5.7 is folded in as well: Intel PT, SPE and
TRBE trapped, debug images signed only with a development key, a physical UART or an
isolated BMC for the stub, admin-only counters, INIT/SIPI exits, and driver-domain wake
in the S2a gate.

## 13. Decisions (all accepted by Shankar 2026-11-27, as recommended)

1. **Build Solum, a tailored Rust type-1 hypervisor; bhyve is the prototype and the
   non-Solum VM engine, not the product.** *Recommend yes.*
2. **Two device modes:** passthrough with the §5.3 safeguards for GPU, NVMe and wired NICs;
   driver domains or driver processes for Wi-Fi, USB, Bluetooth, audio and other slow,
   crash-prone devices (§5.1 table). *Recommend yes.*
2a. **Links carrying Atrium's class protocols, not virtio, between Atrium and its own
   driver domains;** virtio only for foreign guests (§5.2 and the study). *Recommend yes.*
2b. **Driver processes** (jailed user-space drivers with a Solum-programmed IOMMU domain)
   for drivers rewritten in Rust; FreeBSD driver domains only for C drivers we keep.
   *Recommend yes.*
3. **Fresco is the graphics interface;** a graphics domain later (S8), no virtual GPU.
   *Recommend yes.*
4. **Apps stay jails in the main domain;** no app micro-VMs. *Recommend yes.*
5. **Vault domain owns Arca's root keys and the TPM on Solum machines** (amends tpm-boot.md
   decision 1). *Recommend yes.*
6. **Order: P0 on bhyve, then S0 on amd64 with the stop rule, arm64 at S7.** *Recommend
   yes.* Alternative: arm64 first, but no arm64 hardware we have can run it at speed today.
7. **Machines without the hardware features run Atrium without Solum,** with native drivers
   as today. *Recommend yes.*
7a. **Build on the CPUs' virtualisation support** (VT-x/EPT, AMD-V/NPT, Arm EL2/stage-2,
   with the IOMMU), using the optional features in §4.8 where present; confidential
   computing (TDX, SEV-SNP, CCA) only as an extra for the vault. *Recommend yes.*
7b. **Cameras are a frame-stream link, opened only through a grant** (§5.1). *Recommend
   yes.*
7c. **No safety variant now; keep Solum compatible with one** (§11a and the study).
   **Accepted by Shankar 2026-11-27** ("keep it compatible, but don't build it").
7d. **Keep FreeBSD's driver model;** add `solumbus`, static-domain `busdma`, a filtered
   device view for main, and `devassign` for user-space PCI drivers (§5.5). *Recommend yes.*
7f. **Access, debugging and power** (§5.7): Solum reached only through `solumd`, `solumctl`
   and Curia; GDB stub in debug builds only; main owns energy policy, Solum owns resume,
   reset and CPU bring-up; no hibernate under Solum. *Recommend yes; new.*
7g. **Emulators under Solum** (§8.1): software emulators unchanged; accelerated ones use
   a KVM-shaped guest-domain API with a Solum backend in each VMM; no nested
   virtualisation. *Recommend yes; new.*
7h. **Service CPUs** (§4.4): driver domains and the vault run on a few manifest-named CPUs
   with interrupt exiting on; main's interrupts and IPIs stay exit-free on the other CPUs;
   posted interrupts and GICv4.1 optional. *Recommend yes; new.*
7e. **Driver-model weak spots** (§5.6): explicit move sequence in dispensatord, generation
   bump on every move, main's config writes checked, main keeps ACPI with Solum owning
   the resume path (new step S2a). *Recommend yes; this one is new since the acceptance.*
8. **Name: Solum** (Latin: ground, floor, the base the atrium stands on). *Recommend yes.*
