# Investigation: an Atrium kernel in Rust

**Status: investigation, for Shankar's decisions in §10.** Asked 2026-12-18: "investigate
building the freebsd kernel from scratch in rust. another option is to build it in a way
that it has all the freebsd posix compatibility so it looks like freebsd but we design it
the atrium way, with security in mind... since atrium relies extensively on jails, we have
to support it too."

**Builds on:** [2026-11-07 kernel security review](2026-11-07-freebsd-kernel-security-rust.md)
(decision D1 there was "no rewrite"; this note revisits it on purpose),
[jail-sysfil.md](../spec/jail-sysfil.md), [LANGUAGE-POLICY.md](../LANGUAGE-POLICY.md),
[solum.md](../spec/solum.md) (dropped 2026-12-01; its §0 says why, and those reasons apply
here too), [hospes.md](../spec/hospes.md), [peregrinus.md](../spec/peregrinus.md).

## 1. Short answer

- **Do not port FreeBSD's kernel to Rust.** Translating the ~1.6M lines Atrium runs
  (c2rust or by hand) gives unsafe Rust with FreeBSD's design, its locking and its logic
  bugs, at 50–150 person-years (2026-11-07 review §8.1). It buys the least security per year
  of any option.
- **The second option is the right shape if we build a kernel at all:** a new Rust kernel,
  designed around Atrium's security model, that **looks like FreeBSD from user space**:
  it runs FreeBSD's own `libc.so.7`/`libsys.so.7`/`rtld` and Atrium's binaries unchanged,
  and it has jails and Capsicum as its native objects rather than as features added to a
  Unix kernel. Call it a FreeBSD *personality* on an Atrium kernel.
- **The compatibility target should be what Atrium actually uses, not all of FreeBSD.** We
  measured it: an Atrium app jail is allowed **145 syscalls** (sysfil `base` profile), and
  the union over every jail class is **188**. FreeBSD has about 590 syscall slots. Atrium's
  own daemons add the FreeBSD-specific calls: kqueue, Capsicum, process descriptors,
  `jail_*`, `nmount`, `sysctlbyname`, pf ioctls, vnet/epair (§3). That is a bounded,
  testable target. Asterinas reached a comparable size (240+ Linux syscalls) in four years.
- **The long poles are not the syscalls.** They are the network stack (TCP/IPv6, vnet,
  a pf equivalent), the drivers (NVMe, xHCI/USB, NICs, Wi-Fi, the AMD GPU), and power
  management on real laptops. Every Rust kernel to date (Redox, Asterinas, Moss) is
  strong in the core and thin in drivers. Atrium has an advantage here: many of its drivers
  are already ours (atrium-gpu-amd, Aura, Tessera, zram) or already in user space (Vinculum,
  Tactus, Capsa).
- **Recommendation:** keep FreeBSD as the product kernel, and start the new kernel as a
  **separate research track with hard exit gates** (§8). The first gate (K0–K2, about
  3–4 months with AI help) is cheap and tells us a lot: an ABI census from the VM gates we
  already have, and an Atrium kernel booting under Vaahana that runs unmodified FreeBSD
  dynamic binaries. Only if K3 (jails, Capsicum, kqueue, jaild and one jailed headless app)
  lands do we commit to networking and drivers. Full parity with today's Atrium on one real
  laptop is a **3–5 year** effort at the project's current pace, and we should say so now.

## 2. Three ways to read the ask

| | what it means | verdict |
|---|---|---|
| **A. Port FreeBSD to Rust** | same kernel, same design, file by file in Rust | **No.** Cost of a rewrite, benefit only on the memory-safety class (59% of kernel advisories), none on the logic class (30%), which holds most jail and Capsicum escapes. A permanent fork that must re-implement every upstream fix |
| **B. New Rust kernel with a FreeBSD personality** | Atrium's own kernel design; user space sees FreeBSD's syscall ABI, `struct` layouts, errno values, signals, `/dev` names; FreeBSD libc and rtld run unchanged | **Yes, as a gated research track** (§8) |
| **C. Source-level POSIX only (the Redox route)** | a new kernel with its own syscall ABI and our own libc | **No.** We would lose FreeBSD's libc, rtld, base tools and the package tree at once, and must port the Rust `libc` crate's FreeBSD target. B costs a little more in the kernel and saves all of that |

The real choice is B against "stay on FreeBSD" (the 2026-11-07 D1). §7 compares them.

## 3. What "looks like FreeBSD" has to cover

### 3.1 Levels of compatibility

1. **Syscall ABI** (required). Syscall numbers, argument and `struct` layouts, errno,
   signal numbers and frames, ELF auxv, `sysctl` MIBs that libc and rtld read. Since
   FreeBSD 15 the syscall stubs live in `libsys.so.7`, so dynamic binaries cross the
   boundary through one library; static binaries trap directly. Both must work, so the
   kernel speaks the real ABI, but `libsys` gives us a clean seam for tracing and testing.
2. **Device and control ABI** (only what Atrium uses). Each ioctl is a small private ABI.
   We implement the ones Atrium's code and libc issue (tty, `FIONREAD`, the GPU and Fresco
   cdevs, which are ours) and **not** the long tail (GEOM control, net80211, CAM, most of
   pf's 70+ ioctls). Where Atrium's own daemon is the only caller (atrium-net, portcullisd,
   jaild, dispensatord), we change the daemon rather than emulate FreeBSD.
3. **Kernel-internal KPI** (no). Running FreeBSD `.ko` drivers would chain us to FreeBSD's
   internals (newbus, mbufs, `struct proc`), which is the thing we are leaving. Drivers are
   written for the new kernel or run in user space (§5.4).

### 3.2 Measured surface

From the tree as of `ab47683`:

- **sysfil profiles** (`etc/jaild.policy.toml`, already tested on the Mac and amd64 VMs):
  `base` 145 syscalls, 6 ioctls, 11 socket options; union over all classes 188 syscalls.
  This is the app-facing surface, and it is already curated and enforced (`mode = 2`).
- **Atrium Rust code** calls 179 distinct `libc::` functions. The FreeBSD-specific ones,
  by number of mentions in the tree: `kqueue`/`kevent` (423), `unmount`/`nmount` (207), `cap_enter`
  (121), `sysctlbyname` (104), `getpeereid` (104), `jail_set`/`attach`/`get`/`remove`
  (131), `kldload` (55), `ptrace` (42, the debugger), `pdfork`/`pdkill` (57),
  `cap_rights_limit`/`cap_ioctls_limit` (46), `memfd_create` (38), `procctl`,
  `copy_file_range`, `extattr_*`, `fhopen`/`lgetfh`, `__specialfd`.
- **Filesystems mounted by Atrium code:** nullfs (54 sites), tessera (36), tmpfs (22),
  ufs (18), devfs (7), plus a few zfs, fusefs, unionfs, msdosfs.
- **Networking control:** pf ioctls (`DIOC*`), `SIOC*` interface ioctls, epair and vnet,
  mostly in portcullis and atrium-net.
- **Our fork's kernel features** that the new kernel must carry natively: sysfil, the
  Laminar scheduler, KLP live patching, signed kld loading, the zram swap hooks, Tessera
  as the default root, measured boot (P5B loader), `INIT_ALL=zero`.

### 3.3 What we have that the census can reuse

sysfil's log mode (`scripts/sysfil/learn.sh`) already records every syscall, ioctl and
socket option a jail makes. Running every existing VM gate under log mode with a host-wide
class gives the exact ABI census (K0), with call counts, at almost no cost.

## 4. Prior art, December 2026

| project | state | what we take from it |
|---|---|---|
| **Asterinas** | Rust "framekernel", Linux ABI, 240+ syscalls, x86-64 tier 1, arm64/RISC-V tier 2; 0.19.0 on 2026-10-13 added a DRM subsystem and a Rust device model and self-hosted a NixOS build; ~4 years, large team; **MPL-2.0** | the design to copy: all `unsafe` confined to one framework crate (OSTD), everything above it `#![forbid(unsafe_code)]`, TCB ~14% of the code (ATC '25). MPL-2.0 is case by case under our policy (§9) |
| **Redox** | microkernel, ~10 years; POSIX at source level via relibc; syscall ABI deliberately unstable | shows the cost of option C, and of the driver long tail for a small team |
| **Moss** (2025) | Rust + AArch64 kernel, async core, runs Arch Linux arm64 userspace (bash, busybox, coreutils); no networking, read-only FAT32 | binary compatibility with an existing libc is reachable early; everything past the shell is the work |
| **Rust for Linux** | non-experimental since early 2026; new drivers in Rust (Nova, Tyr, binder) | the bindings and safe abstractions for locks, refcounts, DMA are where the years go |
| **FreeBSD Rust KPI** | out-of-tree bindings; Q4 2025 report: "not very stable", hoped usable for new drivers in 2026 | what our kmods use today; not a basis for a new kernel |
| **Theseus, Hubris, Tock** | research / embedded Rust OSes | ideas: live update (Theseus), static task tables and no dynamic loading (Hubris) |
| **Fuchsia (Zircon)** | capability microkernel, C++; Starnix runs Linux binaries as a personality | the closest *design* to what §5 proposes: capability handles as the only authority, a POSIX personality on top |

The FreeBSD status pages are blocked from this container, so the FreeBSD row is as of the
Q4 2025 report; check the 2026 reports before deciding D4.

## 5. The Atrium way: the kernel's shape

These follow from Atrium's existing rules (AGENTS.md: every app is a jail, small
privilege-separated services, hostile-input parsing in jails, permissive licences) rather
than from FreeBSD's history.

### 5.1 Capabilities are the only authority

- Every kernel object is reached through a handle (an fd). Capsicum's rights model is the
  native permission model, not a mode a process enters. A process starts with the handles
  it was given and nothing else.
- The global namespace (paths, pids, sysctls, sockets by address) exists **only through a
  handle to a namespace**, which is what a jail is (5.2). "Capability mode" then just means
  "this process holds no namespace handle". FreeBSD's `cap_enter` keeps working: it drops
  the namespace handle.
- This attacks the logic class directly. Most jail and Capsicum escapes in the advisory
  record are a path or a lookup that forgot to check which jail or which mode it ran in.
  If the lookup needs a namespace handle to exist at all, there is nothing to forget.

### 5.2 Jails are first-class kernel objects

- A jail (working name: *cell*) is one object holding: a filesystem namespace (a root
  plus mounts), a process namespace, a network stack (vnet is the only kind), a syscall
  personality (sysfil built in: the per-jail syscall table *is* the dispatch table, so
  an unfiltered call never exists to be filtered), resource limits, and an owner.
- Jails are referenced by descriptor (like `pdfork`), not by a reusable integer jid, so
  "jail id reused after removal" races cannot happen. The FreeBSD `jail_set`/`jail_get`/
  `jail_attach`/`jail_remove` ABI is a compatibility layer over descriptors, so jaild,
  `jls` and `jexec` keep working.
- Nesting is allowed and strictly narrowing: a child cell can only have a subset of its
  parent's syscalls, mounts and network.

### 5.3 A framekernel core

- One crate (Asterinas calls it OSTD; ours could be *atrium-kcore*) holds all `unsafe`:
  page tables, context switch, interrupt entry, MMIO and DMA mapping, the allocator.
  Everything else (VFS, process model, jails, networking, drivers) is `#![forbid(unsafe_code)]`.
- The core is small enough to verify: the project already runs 1178 Kani harnesses and
  Miri on 293 suites. The core's invariants (no two owners of a frame, DMA only into
  IOMMU-mapped memory, user pointers never dereferenced directly) get Kani or Verus proofs.
- One address space, one kernel, monolithic speed. Not a microkernel: the hot paths
  (VFS, page cache, sockets, the GPU and NVMe queues) are calls, not messages.

### 5.4 Drivers

- **Hot-path drivers in the kernel, in safe Rust over the core's DMA/MMIO API:** NVMe,
  virtio, xHCI host controller, the wired NIC, atrium-gpu-amd, the display. All DMA
  through the IOMMU (SMMUv3 / VT-d / AMD-Vi), on by default.
- **Everything that parses hostile input in user space, in a jail**, as Atrium already
  does for Bluetooth (Vinculum), HID (Tactus) and removable filesystems (Capsa): USB
  class drivers, Wi-Fi management (Aura's MLME already runs jailed), audio codecs, printers.
  The kernel gives them a device handle with an IOMMU domain and interrupt delivery.
- **No loadable modules from the outside.** Drivers are built in or signed by the boot key
  (our KLP and `require_sig` work carries over); live update replaces whole components.

### 5.5 Storage, memory, scheduling

- **Tessera is the native root filesystem.** Its decoders are already `no_std` Rust
  (`rs/tessera-decode`); the kernel's page cache can be content-addressed, so identical
  bundle files in different app jails share pages.
- nullfs, tmpfs and devfs become namespace features (bind, anonymous, device views) rather
  than separate filesystems.
- Compressed memory (zram) and the Laminar scheduler are ported as designs, not as code.
- Personal data at rest stays in the persona's key group (AGENTS.md); the kernel knows
  key groups, so an unlocked key never sits in a structure another cell can name.

### 5.6 Networking

The biggest single item. Each cell has its own stack (vnet) and the host policy is pf
today. Options, to decide at K5: write our own stack (years; TCP, IPv6, congestion
control), or start from **smoltcp** (0BSD, embedded-grade, no full TCP features) and grow
it. Either way, the host firewall becomes a small Atrium policy engine driven by
atrium-net and portcullisd directly, **not** a pf-ioctl emulation; `pfctl` is not part of
the compatibility promise.

## 6. Security: what this buys and what it doesn't

- **Memory safety:** of FreeBSD's 111 kernel advisories (2020–2026), 61 (55%) would not
  exist in safe Rust and 17 more would be much less likely. With `unsafe` confined to the
  core, that holds for the whole kernel except the core.
- **Logic bugs:** 33 (30%) of the advisories, including most jail and Capsicum escapes.
  Rust does nothing here. The design in §5.1–5.2 removes the most common shape (an
  ambient lookup that forgets its jail), but a new kernel **will have new logic bugs** that
  FreeBSD's 25 years of review have already found in its own. Mitigations: differential
  testing against FreeBSD (§8, every gate), syzkaller with its existing FreeBSD syscall
  descriptions pointed at the new kernel, FreeBSD's own `tests/sys` ATF suites as the
  conformance oracle, and the standing adversarial reviewer on every core change.
- **What we give up:** FreeBSD's security team, syzbot's continuous fuzzing, Netflix-grade
  TCP, and every driver. For the life of the track, FreeBSD remains the kernel we ship.

## 7. Compared with staying on FreeBSD

| | stay on FreeBSD (D1, incremental) | new Atrium kernel (B) |
|---|---|---|
| memory safety of the kernel | our kmods in Rust; FreeBSD's core stays C, audited upstream | whole kernel safe Rust except the core |
| jail/Capsicum logic bugs | inherited, fixed upstream | designed out in part; new ones of our own |
| app-reachable surface | sysfil narrows 145–188 of ~590 calls; the code behind them is FreeBSD's | the same 188 calls are the whole kernel |
| hardware | FreeBSD's drivers | only what we write (§5.4) |
| cost | low, ongoing | 3–5 years to parity on one laptop |
| risk | stays bounded | high; mitigated by gates and by keeping FreeBSD shipping |

The two are not exclusive. Every Rust kmod we write under D2 today (Tessera decoders,
Aura, GPU validation) is code we can lift into the new kernel, so the incremental path
also feeds track B.

## 8. Plan: a gated research track

Everything runs under Vaahana first (arm64 HVF on the Mac, `x86-sys` for amd64), with the
same `scripts/lib/gate.sh` checks the project uses elsewhere. Each gate ends with a stop
or go from Shankar.

| step | what | exit gate | rough effort |
|---|---|---|---|
| **K0 ABI census** | run every existing VM gate with sysfil in log mode under a host-wide class; collect syscalls, ioctls, sockopts, sysctl names, `/dev` nodes, mount types, with counts; diff against `syscalls.master` | a checked-in census table; the K1–K3 target list derived from it | 2–3 weeks |
| **K1 core boots** | atrium-kcore on arm64 virt: boot via our UEFI loader, MMU, SMP, timers, GICv3, IOMMU, virtio console and block, an ELF loader | a static FreeBSD binary (`/rescue/sh` style) runs and exits under Vaahana | 1–2 months |
| **K2 FreeBSD personality** | the syscall ABI for the census's process, file, memory and signal calls; `rtld` + `libc.so.7` + `libsys.so.7` unchanged; tmpfs | unmodified FreeBSD `sh`, `ls`, and one Atrium Rust CLI run; FreeBSD's ATF tests for those calls pass | 2–3 months |
| **K3 jails and capabilities** | cells (§5.2), Capsicum, process descriptors, kqueue, unix sockets with fd passing, `getpeereid`, the jail ABI shim | `jaild` + `portcullisd` start one jailed headless Atrium daemon; sysfil ATF suite passes; a syzkaller hour with no crash | 3–4 months |
| **Decision point** | | is the core sound, is the pace credible? continue or stop | |
| **K4 storage** | Tessera as root on virtio-blk then NVMe; namespaces for null/tmp/devfs | Tessera VM checks pass unchanged on the new kernel | 3–4 months |
| **K5 network** | per-cell stacks, the policy engine, DHCP/IPv6, the network gates | Navigator fetches a page from a jailed app | 6–12 months |
| **K6 graphics** | atrium-gpu-amd and display, frescod, Forum | the desktop on virtio-gpu, then the R9700 | 4–6 months |
| **K7 one real laptop** | power, suspend, Wi-Fi via Aura, USB, audio | daily use on one chosen machine | open-ended |

Rough totals: K0–K3 about 7–10 months of focused work with AI help; to K6, 2–3 years;
K7 depends on the hardware. These are honest ranges, not commitments. The work is
semantics (VM, locking, TCP), which AI help speeds up less than typing.

## 9. Licences

- Our code: BSD-2 or MIT, like the rest of Atrium.
- **FreeBSD** (BSD): we may port code and read anything; the ABI headers are BSD.
- **Asterinas** (MPL-2.0): case by case under LICENSING-POLICY. Using OSTD unmodified as a
  dependency is file-level copyleft only; forking it means our changes to its files stay
  MPL. Decide at K1 (D3).
- **smoltcp** (0BSD), **Redox**, **Theseus** (MIT): fine.
- **Linux, seL4 kernel** (GPL): never read for code, never copy.

## 10. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **K-D1** | Start a new-kernel research track (option B), with FreeBSD staying the shipped kernel and D1's "no FreeBSD rewrite" kept? | **Yes**, gated as in §8 |
| **K-D2** | Compatibility level: FreeBSD binary ABI for the census's syscalls, plus the ioctls our own code needs; no kernel KPI; no pf-ioctl or GEOM emulation | **Yes** |
| **K-D3** | Core: write our own atrium-kcore, studying Asterinas, or build on Asterinas OSTD (MPL-2.0)? | **Our own**, but evaluate OSTD for a week at K1 before deciding |
| **K-D4** | Drivers: hot path in-kernel safe Rust; hostile-input parsers in jailed user-space drivers; no external modules | **Yes** |
| **K-D5** | First targets: Vaahana arm64, then amd64; no real hardware before K6 | **Yes** |
| **K-D6** | Name for the kernel (Latin, per NAMING.md) | e.g. **Cardo** ("hinge, pivot"; the main street of a Roman town), or Shankar's choice |
| **K-D7** | Start K0 now? It is cheap, uses existing gates, and is useful even if the track stops (it sharpens the sysfil profiles) | **Yes** |

## Sources

- Asterinas: [repository](https://github.com/asterinas/asterinas) (240+ syscalls, 0.19.0
  of 2026-10-13, MPL-2.0); [USENIX ATC '25 paper](https://www.usenix.org/conference/atc25/presentation/peng-yuke);
  [arXiv 2506.03876](https://arxiv.org/abs/2506.03876); [LWN](https://lwn.net/Articles/1022920/).
- FreeBSD Rust KPI: [Q4 2025 status report entry](https://lists.freebsd.org/archives/dev-commits-doc-all/2026-January/005006.html);
  [Phoronix summary](https://phoronix.com/news/FreeBSD-Q4-2025-Status-Report).
- Moss: [overview](https://news.lavx.hu/article/moss-a-rust-based-linux-compatible-kernel-exploring-async-design).
- Redox: [FOSDEM 2025 slides](https://fosdem.org/2025/events/attachments/fosdem-2025-5973-redox-os-a-microkernel-based-unix-like-os/slides/238806/redoxos-a_VThTapJ.pdf).
- Rust for Linux: [2026 project goals](https://rust-lang.github.io/rust-project-goals/2026/roadmap-rust-for-linux.html).
- Advisory data and the 1.6M-line figure: [2026-11-07 review](2026-11-07-freebsd-kernel-security-rust.md)
  and its CSV.
