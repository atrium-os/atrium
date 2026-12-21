# Study: OS personalities on Columen (FreeBSD and Linux)

> **Research track, study only.** Nothing here is built or scheduled. Shankar will decide
> later whether to build any of it (2026-12-21). It does not change Atrium on the FreeBSD
> kernel, and it does not change the running Columen H2 work.

**Status:** study, 2026-12-21. Decisions in §11 are open.
**Question (Shankar, 2026-12-21):** if Columen gets personalities (a FreeBSD C API, a
Linux C API) that map system calls onto the microkernel, can Atrium run on the FreeBSD ABI
and can we even run Ubuntu on Columen? The 2026-11-07 Linux decision was made for a
FreeBSD kernel. Does it still hold on Columen?
**Builds on:** [atrium-microkernel-system.md](../spec/atrium-microkernel-system.md) §5
(FreeBSD personality, §5.9 personalities, SY-D8), [atrium-microkernel.md](../spec/atrium-microkernel.md)
§5.2 (trap dispatch, MK-D13) and §15.3 (VMs deferred to v2),
[columen-hal.md](../spec/columen-hal.md) (dispatch on x86-64),
[2026-11-07-linux-compat-scoping.md](2026-11-07-linux-compat-scoping.md) (Linux apps via
micro-VM), [hospes.md](../spec/hospes.md), [peregrinus.md](../spec/peregrinus.md),
[pons.md](../spec/pons.md).

**How to read the claims.** Line counts and months are estimates, not measurements.
Statements about other systems marked *(memory)* come from what is known about them and
were not rechecked today; the rest cite a source at the end.

## 1. Short answer

- **FreeBSD ABI: yes, and it is already the plan.** It is not a shim of system calls into
  the kernel. Columen has about 50 operations, none of them FreeBSD calls. The FreeBSD
  personality is a **library in each cell**: our own `libsys.so.7` under FreeBSD's
  unmodified `libc.so.7`, a rebuilt `rtld`, and one small **jail server** per jail for
  process tree, signals, ptys and local sockets (system spec §5). Static binaries and Go
  enter it through trap dispatch (MK-D13). That is milestone M6 (6–12 months once M1–M5
  exist). Atrium's ~355 crates then run unmodified.
- **Ubuntu apps: yes, as a second personality in a cell, scoped.** On Columen a Linux layer
  is an ordinary confined library in a cell, the shape of gVisor and Fuchsia's Starnix,
  not kernel code like FreeBSD's Linuxulator. A bug in it reaches only that cell's
  capabilities. Most of what it needs (descriptors, paths, memory, threads, process tree,
  signals) is the same core the FreeBSD personality needs anyway, and Atrium already has a
  user-space Linux system-call layer in Vaahana that Peregrinus uses today.
- **"Running Ubuntu" as a whole operating system: no, not as a personality.** systemd as
  PID 1, udev, NetworkManager, kernel modules, a compositor driving the GPU, `apt`
  upgrading a kernel: these assume they *are* the system. They belong in a VM, and Columen
  v1 has no VMs (v2 adds a hypervisor mode, kernel §15.3). Ubuntu's *userland* in a cell,
  as WSL1 offered, is reachable in tiers (§6).
- **The 2026-11-07 decision should be revised for Columen only.** Its two reasons were that
  a Linux layer on FreeBSD lives in the kernel (security) and is years of work (size). On
  Columen the security reason goes away and the VM alternative is not available until v2.
  The size reason stays. So: **Linux personality in user space, scoped to named apps,
  built on the shared POSIX core; whole-OS Linux waits for v2 VMs.** Atrium on FreeBSD
  keeps the 2026-11-07 split (Hospes, Peregrinus, `vaahana user` micro-VMs) unchanged.

## 2. What a personality is on Columen

Recap of system spec §5.9, because it settles most of the question:

- The **uniform surface** is the native API: capabilities, rings, notifications, memory
  objects, and the services reached through them (store, network, compositor, audio).
- A **personality** is a library inside a cell that presents another system's API on top
  of that surface. It runs with the cell's authority and no more. There is no layer under
  the kernel, no second kernel, no guest.
- **How programs enter it.** A dynamically linked FreeBSD program calls `libc`, which
  calls our `libsys`: a function call, and the trap-page defence stays fully on. A Linux
  program (or a static FreeBSD one) executes `syscall`/`svc` itself. With **trap
  dispatch** on, the kernel resumes the same thread at a registered entry in the cell's
  trap page with the registers saved: one kernel entry and exit, no IPC. It is off unless
  the cell's manifest asks for it, and fixed when the trap page is set.

So "shimming system calls to the microkernel" is the right intuition with one correction:
the calls are not shimmed *into* the kernel, they are handled *beside the program* in its
own cell, and only reach other cells (store, network, jail server) through capabilities
the cell already holds.

## 3. The FreeBSD personality (already planned)

Nothing new is proposed here; this section places it next to Linux.

| part | where | size (estimate) |
|---|---|---|
| `libsys.so.7` replacement: fd table, path resolution against granted directory caps, `mmap` via the memory manager, `thr_new`, `_umtx_op`, `kqueue`/`poll` on notifications, signals in-process, Capsicum, `sysctl` snapshot | library in every FreeBSD cell | 20–35k lines Rust |
| rebuilt `rtld-elf` (BSD) | library | upstream, small patch |
| jail server: pids, `wait`, process groups, sessions, cross-process signals, ptys, Unix sockets and fd passing, shared `_umtx` queues, spawn | one cell per jail | 10–15k lines |
| trap dispatch front end for static binaries and Go | library | 1–2k lines |

Scope is census-driven: sysfil's base profile (145 calls), then the union (188), then
full C API compatibility for ports over time (SY-D8). Known costs: `fork` is copy-on-write
through the memory manager (slow by construction; Atrium code moves to `posix_spawn`),
cross-process signals and shared mutexes go through the jail server.

## 4. Prior art

| system | where the foreign ABI runs | how calls arrive | what it reached | lesson for Columen |
|---|---|---|---|---|
| **FreeBSD Linuxulator** | kernel, ≈25k lines C in `sys/compat/linux`, 366 amd64 entries | native trap, second syscall table | runs many Linux CLI and some GUI binaries; advisories through 2026 (SA-26:30) | what Columen avoids: a second ABI in the most privileged code |
| **WSL1** (Microsoft) | Windows kernel drivers (`lxcore`, pico processes) | pico-process syscall hook | most of Ubuntu's CLI userland; dropped for WSL2 because of file-system speed and "full system call compatibility" | even a large, well-staffed team did not reach full compatibility; the long tail (file-system semantics, `/proc`, `ptrace`, `inotify`) is where it stalls |
| **gVisor** (Google) | user-space Go "Sentry", one per sandbox | Systrap: seccomp trap to a signal handler, plus rewriting `syscall` instructions on x86 | runs most server workloads in production (GKE Sandbox, Ant); interception about 800 ns against 70 ns native in one published production report | the architecture works and is secure enough to sell; it is hundreds of thousands of lines and a decade of a team *(memory)* |
| **Starnix** (Fuchsia) | user-space Rust runner on Zircon, a microkernel | Zircon hands the thread's syscall to Starnix | glibc and bionic binaries; runs Android userspace on Fuchsia *(memory: shipped in products since about 2024)* | the closest precedent: Rust, microkernel, user space. Shared kernel objects map Linux objects 1:1 where possible |
| **QNX** | libc plus the process manager (`procnto`) as servers on Neutrino | message passing | full POSIX, decades in cars and industry | proves the FreeBSD-personality shape (POSIX as library + process server on a microkernel) for a native API, not for foreign binaries |
| **L4Linux, UML, LKL** | a real Linux kernel ported to run as a user-space program | the kernel itself, paravirtualised | complete compatibility, at the cost of maintaining an arch port of Linux | a third option (§8, D): real compatibility without hardware VMs, but GPL and a moving port |
| **Vaahana** (ours, `girivs82/vaahana`) | user-space Rust, inside the app's jail | binary translation, or same-ISA `syscall` rewriting | ≈145 Linux calls incl. `futex`, `epoll`, `eventfd`, `timerfd`, `signalfd`, `inotify`; Peregrinus gate 24/24 with Linux x86-64 CLI and GUI ELF on FreeBSD arm64 | **the starting asset.** It already translates Linux semantics onto `_umtx_op` and `kqueue`; on Columen it would target `atrium-rt` instead |

Two facts from this table matter most. Everybody who needed *every* Linux program moved to
a real Linux kernel (WSL2, ChromeOS Crostini, Apple Containerization). Everybody who needed
*a known set* of programs with strong isolation built a user-space layer (gVisor, Starnix)
and kept it.

## 5. The Linux personality in detail

### 5.1 Entry, per architecture

- **x86-64 (Columen v1 hardware).** Linux x86-64 binaries run natively, no translation.
  `SYSCALL` from outside the trap page is redirected to the dispatch entry with RCX =
  return address and R11 = flags (hal §5a), which is exactly what the handler needs.
  Points the design must settle:
  - **Stack.** The handler must not write below the program's `rsp` into the 128-byte red
    zone; a leaf function may keep live data there across an inline `syscall`. Switch to a
    per-thread personality stack (as an alternate signal stack would) or skip 128 bytes.
  - **Personality's own thread state.** glibc owns FS; the handler uses GS (`wrgsbase`,
    FSGSBASE is on) for its per-thread block, and restores the program's GS on return.
  - **vDSO.** Provide a vDSO image and `AT_SYSINFO_EHDR` so `clock_gettime`,
    `gettimeofday`, `getcpu` read the shared time page with no trap at all.
  - **Fast path.** Optional `syscall`-site rewriting to direct calls (gVisor does this on
    x86) once the trap path is measured; not needed to start.
- **arm64 (VMs in v1, hardware later).** `SVC` clobbers nothing, so dispatch needs a place
  for the return address; hal leaves this "decided with the arm64 layer". Linux arm64
  binaries run natively once it is.
- **Cross-ISA** (x86-64 apps on arm64): Vaahana's translator inside the cell, as Peregrinus
  does on FreeBSD today. Same personality underneath.

### 5.2 What it implements, in tiers

| area | tier 1: CLI and runtimes | tier 2: desktop apps | tier 3: browsers, Electron, sandboxes |
|---|---|---|---|
| process, memory | `clone` (threads, `vfork`, plain fork), `execve`, `wait4`/`waitid`, `mmap` family, `brk`, `madvise`, `prctl` subset, `arch_prctl`, `set_tid_address`, `rseq` (accept and ignore), rlimits | `memfd_create` + seals, `mremap` | `pidfd_*`, `process_vm_readv` refused, `CLONE_NEW*` (§5.4) |
| sync | `futex` (wait, wake, requeue, bitset, PI, robust lists) onto `atrium-sync`, jail server for shared | | `futex_waitv` |
| files | `openat`/`openat2`, `stat`/`statx`, `getdents64`, `*xattr` (refuse or store), `fcntl` locks, `fadvise`, `copy_file_range`, `sendfile`, `splice` (copy) | `inotify` onto store change notifications, `fanotify` refused | |
| events | `epoll` (level, edge, oneshot, exclusive), `eventfd`, `timerfd`, `signalfd`, `poll`, `select`, `ppoll` | | `io_uring`: refuse with `ENOSYS` (programs fall back) |
| signals | full Linux numbering, `rt_sig*`, `sigaltstack`, `SA_RESTART`, real-time queues, `tgkill` | | |
| net | `socket` (inet, inet6, unix, `SOCK_CLOEXEC/NONBLOCK`), `sockopt` table, `accept4`, `recvmmsg`/`sendmmsg`, `SCM_RIGHTS`, `SCM_CREDENTIALS` | netlink route, read-only (addresses, links) for `getifaddrs` and network-change watchers | `AF_NETLINK` audit/uevent refused |
| `/proc` | `self/{exe,fd,maps,status,stat,cmdline,environ,auxv,limits}`, `cpuinfo`, `meminfo`, `stat`, `uptime`, `loadavg`, `sys/kernel/{osrelease,random/uuid,pid_max}` | `self/mountinfo`, `self/cgroup`, `pressure/*` (empty) | `self/{task,ns,oom_score_adj,setgroups,uid_map}` |
| `/sys` | `devices/system/cpu/{online,possible,present}` | `class/` and `devices/` entries for display and input that toolkits probe, mostly absent | `fs/cgroup` minimal |
| `/dev` | `null`, `zero`, `full`, `random`, `urandom`, `tty`, `pts/*`, `shm` | `fuse` (to a FUSE cell, later) | `dri/renderD*` (§5.5) |
| ioctls | tty (`TCGETS`, `TIOCGWINSZ`, ...), `FIONREAD`, `FIONBIO` | | DRM (§5.5) |

Every unimplemented call returns `ENOSYS` and is counted per binary in a log, never a
silent success, never a crash of the personality (AGENTS: silent-drop paths hide bugs).

**What it reuses from the FreeBSD personality.** Descriptor table, path resolution against
directory capabilities, region list and memory-manager calls, thread creation, the
synchronisation primitives, the time page, the jail server's process tree, ptys, Unix
sockets and cross-process signals. The Linux-specific part is decoding the Linux calling
convention, Linux structure layouts and errno values, and Linux-only objects (`epoll`,
`eventfd`, `timerfd`, `signalfd`, `inotify`, `memfd`, `pidfd`, `/proc`, netlink). This
argues for one **POSIX core** crate on `atrium-rt` with two thin front ends (§11 PD-2).

### 5.3 The jail server, Linux flavour

A Linux cell needs pids, `wait`, process groups, sessions and cross-process signals just
as a FreeBSD jail does. The same jail-server cell serves it, with Linux semantics where
they differ (`waitid` flags, `PR_SET_PDEATHSIG`, `PR_SET_CHILD_SUBREAPER`, signal numbers).
One personality per cell keeps this simple; mixing FreeBSD and Linux processes in one cell
is not proposed.

### 5.4 Sandboxes inside Linux apps

Chromium, Electron and Flatpak sandbox themselves with user and PID namespaces and
seccomp-bpf. On Columen:

- **Namespaces map onto sub-cells.** `clone(CLONE_NEWUSER|CLONE_NEWPID|CLONE_NEWNET)` from
  a cell with the spawn right creates a sub-cell holding a subset of the parent's
  capabilities. This is a better fit than Linux's own: the child really holds less.
- **seccomp-bpf is not a boundary inside the cell.** The filter would be checked by the
  personality, which lives in the same address space as the code it filters, so
  compromised code can jump past it. Implement the BPF interpreter for compatibility, and
  make the real narrowing capability-based: when a process installs a strict filter, the
  personality also drops the capabilities the filter forbids. Say this plainly in the
  manifest docs.
- Until tier 3, Electron apps run with `--no-sandbox` inside their own cell, as they do
  under `vaahana user` today; the cell is the outer boundary either way.

### 5.5 Drivers and hardware

There are **no Linux kernel modules** on Columen, and none can exist: there is no Linux
kernel. Linux programs reach hardware only through Atrium services, like every other cell.

| need | path |
|---|---|
| display | Wayland server shim in the cell (Vaahana's `wayland_shim`, via Fenestra/`FEN1`) onto frescod. X11 apps via an Xwayland-like bridge later, or not at all |
| GPU | **day 1:** software rendering (llvmpipe, MIT). **Later:** a Mesa build (MIT) inside the Linux cell with an Atrium winsys that speaks the Atrium GPU ABI directly, the same idea as virtio-gpu native context with no VM. Emulating amdgpu DRM ioctls is not recommended: large, version-coupled, and it re-exposes the kernel-driver interface we removed |
| audio | a PipeWire/PulseAudio protocol endpoint in the cell onto Lyra |
| input | through Wayland only; no `/dev/input`, no `uinput` |
| files | the cell's overlay plus Scrinium portal grants (`xdg-desktop-portal` shim), as Peregrinus does |
| secrets | Secret Service (D-Bus) shim onto Arca's use-not-read model; apps never see Arca's keys |
| USB, Bluetooth, cameras | denied by default, as for Peregrinus |
| network | sockets into the persona's stack instance and the filter cell (system §7) |

A per-cell D-Bus session bus runs inside the cell; nothing on it reaches the system except
through the shims above.

### 5.6 Security

- **What a bug in the personality reaches:** the cell's own capabilities, exactly as a bug
  in the app itself would. The personality adds no authority, so it is not in the trusted
  base (system spec §10). This is the decisive change from the FreeBSD kernel, where the
  Linuxulator was kernel code.
- **What trap dispatch costs:** in a dispatch-enabled cell, injected code can make
  "system calls" that reach the personality instead of faulting, so the trap-page
  hardening is reduced to what the personality checks. Kernel calls still need the trap
  page. Only cells declared to run Linux or static binaries turn it on (MK-D13 as accepted).
- **New kernel surface:** none beyond MK-D13, which is already accepted. Compare the
  Linuxulator (≈25k lines in kernel), a hypervisor mode (EL2/VMX root, VCPU objects,
  device models), or L4Linux (none in kernel, but a GPL kernel in the cell).
- **Isolation compared with a VM.** A VM cell's wall is the microkernel plus the hypervisor
  mode and device models; a personality cell's wall is the microkernel. The personality is
  the *smaller* trusted base. The VM wins only on compatibility.
- **Review rules apply as for any service that parses hostile input:** every pointer,
  length, count and struct from the program is bounded and checked; no `unwrap` on guest
  values; fuzz the decoder and `/proc` generators.

### 5.7 Performance

- Library-only calls (time, fd bookkeeping, signal masks): a function call or, through
  dispatch, one kernel entry and exit. Expected comparable to or better than Linux for the
  vDSO and dispatch paths; to be measured at M1 against seL4-class figures.
- Calls that reach the store, network or jail server: one or two IPCs, the same as the
  FreeBSD personality.
- Fault-heavy patterns (process start, `fork`, large `mmap` churn, JITs) carry the memory
  manager's cost (kernel §16.2, 3–5× a Linux minor fault, mitigated by batching). V8 and
  the JVM are the workloads to watch.

### 5.8 Effort

Estimates for one engineer, on top of M6 (the FreeBSD personality and jail server), and
assuming the POSIX core is shared:

| step | covers | estimate |
|---|---|---|
| L0 | port Vaahana's Linux syscall layer to `atrium-rt` + dispatch entry, vDSO, auxv, ELF loader with `PT_INTERP` (glibc's `ld-linux`) | 2–3 months |
| L1 (tier 1) | coreutils, bash, Python, git, rustc/cargo and clang from Ubuntu, `/proc` basics, netlink read-only | 4–6 months |
| L2 (tier 2) | GTK/Qt apps under Wayland, fonts, D-Bus session bus, portals, PipeWire endpoint, Secret Service | 6–9 months (reuses Peregrinus/Vaahana Track E work) |
| L3 (tier 3) | Chromium/Electron with their sandbox, `inotify` at scale, Mesa Atrium winsys | 9–12 months |
| ongoing | new Ubuntu releases, new glibc behaviour, app regressions | a standing fraction of a person |

Total to tier 3: roughly **2–2.5 years after M6**, i.e. after the FreeBSD personality
exists. The long tail never closes; the target list does.

## 6. "Running Ubuntu", taken apart

| what "run Ubuntu" means | on Columen v1 with a Linux personality | needs a VM (v2) |
|---|---|---|
| an Ubuntu CLI tool or language runtime | yes, tier 1 | |
| an Ubuntu desktop app (GTK/Qt) in an Atrium window | yes, tier 2 | |
| Chrome, VS Code, Slack, Claude desktop (Electron) | tier 3 | or `vaahana user` style VM until then |
| an Ubuntu userland you `apt install` into, like WSL1 | mostly: a "Linux workspace" cell with an Ubuntu rootfs on a Tessera volume; `dpkg` maintainer scripts that call `systemctl` or touch `/sys` partly fail | |
| systemd as PID 1, Ubuntu services, `snap` | no (cgroups v2, full namespaces, `udev`, `logind`, netlink everything) | yes |
| Ubuntu's own kernel, drivers, kernel modules, DKMS | no, by construction | yes |
| Docker / Podman containers | rootless Podman partly at tier 3; Docker's daemon no | yes |
| Ubuntu as the desktop (GNOME Shell driving the GPU) | no | yes, with GPU passthrough or native context |

Licensing: Ubuntu's userland and any Linux kernel are user-installed, never in our image
(LICENSING-POLICY), as in 2026-11-07 §6.

## 7. What changes from the 2026-11-07 decision

| reason in 2026-11-07 | on FreeBSD | on Columen |
|---|---|---|
| a Linux layer is kernel code, so its bugs own the machine | true (Linuxulator) | **false**: the layer is a library in a confined cell |
| a user-space layer (gVisor style) needs a trap hook FreeBSD lacks | true | **false**: trap dispatch (MK-D13) is already accepted |
| the micro-VM is the cheaper, more compatible lane | true (bhyve/vmm, `vaahana user` proven 2026-12-20) | **not available in v1**; v2 adds a hypervisor mode, judged then |
| emulating Linux is years of work and never complete | true | **still true** |
| the CDM is a library, not a program (Hospes) | true | still true: Hospes moves unchanged to a `no_std` cell on `atrium-rt` |

So decisions 1 and 2 of 2026-11-07 (split jobs; Hospes for the CDM) stand. The "Linux apps
via micro-VM" half changes on Columen to "Linux apps via a user-space personality, VM
later for whole systems". On FreeBSD-kernel Atrium, nothing changes.

## 8. Options

| | option | security | compatibility | cost | available |
|---|---|---|---|---|---|
| A | FreeBSD personality only; Linux software rebuilt from source (Fabrica/Opifex) | best | only what builds for FreeBSD | none extra | M6 |
| B | **Linux personality in the cell**, POSIX core shared with FreeBSD, Vaahana's layer as the start, tiers L0–L3 | cell boundary; no new kernel surface past MK-D13 | named apps, growing | ~2–2.5 years after M6 | from M6 + L0 |
| C | Linux VM cells (hypervisor mode in Columen, user-installed kernel) | microkernel + hypervisor mode + device models | complete | hypervisor mode is its own project (v2), plus virtio devices, GPU native context | v2 |
| D | Linux kernel as a user-space cell (L4Linux/LKL style), no hardware VMs | GPL kernel in a cell; its bugs stay in the cell | near complete | maintaining an arch port of Linux, forever; user-installed only | any time, high upkeep |
| E | Peregrinus as is, on the FreeBSD personality | as today's Peregrinus | as today's Peregrinus (V2 Linux, cross-ISA) | **nearly zero**: Peregrinus is a FreeBSD program | at M6, free |

E deserves notice: because Peregrinus runs Linux programs as a FreeBSD program, the FreeBSD
personality gives Columen a working, if double-layered, Linux lane the day M6 passes.
B is then the same code (Vaahana's Linux layer) moved down one layer and given a direct
entry.

## 9. Recommendation

1. **Keep the FreeBSD personality as the default and first** (already decided, SY-D8). Build
   it around a **POSIX core** crate on `atrium-rt` that a Linux front end can share, so the
   Linux option stays cheap to take later without committing to it now.
2. **Choose B for Linux apps on Columen**, scoped to a named target list per tier, with E
   as the interim lane from M6. Begin no Linux-specific work before M6.
3. **Leave whole-OS Ubuntu to C at v2.** Judge D only if v2 slips and a specific need
   (systemd services, Docker) appears; it is the GPL and upkeep option.
4. **Hospes** moves to Columen unchanged in role.
5. **Record the revision** in 2026-11-07 §9 as a Columen-only note, and in system spec §5.9
   replace "Linux personality: what Peregrinus's supported apps need" with a pointer here
   once Shankar decides.

## 10. What to measure before committing

- **Census on Linux.** Run the target apps (tier lists in §5.2) under `strace -f -c` and a
  `/proc`/`/sys` open log on girivs-ubuntu; record calls, ioctls and files per app. Same
  method as the FreeBSD census (system §5.6), and it sizes L1–L3 honestly.
- **Vaahana coverage.** Map Vaahana's ≈145 calls against that census; the gap is L0–L1.
- **Dispatch cost** at M1: trap-to-dispatch round trip on the R9700 box against a Linux
  null `syscall` on the same machine, three runs per arm.
- **Fault cost** with V8 and a JVM at M3, the likely worst cases.

## 11. Decisions for Shankar (all open; nothing to build now)

| id | decision | recommendation |
|---|---|---|
| PD-1 | Linux apps on Columen via a user-space personality (B), not by waiting for VMs | yes, after M6 |
| PD-2 | Build the FreeBSD personality on a shared POSIX core so a Linux front end can reuse it | yes; costs little at M6 |
| PD-3 | Tier target lists: which apps define tier 1, 2, 3 | Shankar to name; suggested: Ubuntu toolchain + Python + git (1); a GTK and a Qt app (2); Chromium or Claude desktop (3) |
| PD-4 | Start from Vaahana's Linux syscall layer (upstream `girivs82/vaahana`, MIT) rather than a new in-tree layer | yes; keep Vaahana unforked, add an `atrium-rt` backend |
| PD-5 | GPU for Linux cells: Mesa with an Atrium winsys, not DRM ioctl emulation | yes |
| PD-6 | Whole-OS Ubuntu (systemd, own kernel) only as a v2 VM cell | yes |
| PD-7 | Peregrinus on the FreeBSD personality as the interim Linux lane from M6 | yes |
| PD-8 | Revise 2026-11-07 for Columen only (§7) | yes, once PD-1 is decided |

## Sources

- Fuchsia RFC-0082, "Running unmodified Linux programs on Fuchsia" (Starnix), fuchsia.dev.
- gVisor: "Releasing Systrap" (gvisor.dev blog, 2023-04-28); Platform and Performance
  guides (gvisor.dev); "Running gVisor in Production at Scale in Ant" (2021-12-02, the
  800 ns / 70 ns figure).
- Microsoft Learn, "Comparing WSL Versions" (WSL1 translation layer vs WSL2 kernel, full
  system call compatibility, file-system speed).
- FreeBSD Linuxulator size and advisories: as cited in 2026-11-07 §Sources.
- Vaahana and Peregrinus state: [peregrinus.md](../spec/peregrinus.md) §2, §6,
  [HANDOFF.md](../HANDOFF.md) Peregrinus row (gate 24/24), project memory on `vaahana user`
  running Claude desktop (2026-12-20).
- Columen: kernel spec §5.2, §15, §16; system spec §2.1, §5; columen-hal.md §5a.
