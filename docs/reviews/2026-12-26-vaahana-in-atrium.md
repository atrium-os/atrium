# Vaahana inside Atrium: running Windows, Linux and plain FreeBSD apps

Status: **accepted 2026-12-26** (Shankar: "we don't support X11 unless there is a compelling
reason to. Other than that, agreed with all recommendations"). D1 to D9 of §7 stand as
recommended, with D8 changed: no X11, so no Xwayland. Nothing here is built by this study;
[peregrinus.md](../spec/peregrinus.md) revision 2 carries the design forward. Asked by Shankar: can Vaahana, or a flavour of it, be part of Atrium so that
Windows, Linux and plain FreeBSD apps run transparently; is that secure; does it fit
Atrium's philosophy.

Read against Atrium `dc0fbc8` and Vaahana `5158a42` (2026-12-25).

## 1. Short answer

**Yes, it fits, and it can be secure in Atrium's sense.** The reason is structural, not a
property of Vaahana: in Atrium the security boundary is the jail (jaild, sysfil, vnet,
the overlay volume, devfs) plus services that treat every client as hostile. A foreign
app and the whole runtime that hosts it sit on the app's side of that boundary. If the
foreign program takes over the runtime completely, it has become a hostile native app
with the same manifest, and Atrium is already designed for that.

Three things follow, and they shape everything below.

1. **The runtime is never trusted code.** Vaahana's user runtime is about 210,000 lines
   of Rust (182,000 of them the Windows layer, about 4,600 uses of `unsafe`) plus about
   42,000 lines of C shims and a JIT. Nobody can vouch for that, and nobody has to, as
   long as it holds nothing the manifest did not grant.
2. **"Secure" means contained, not safe.** A Windows program is an opaque binary. Atrium
   limits what it can reach; it does not make the program honest. A foreign app that is
   granted the network and a picked file can leak that file.
3. **It is two lanes, not one.** Some foreign apps need only an API (Windows programs:
   the runtime *is* Windows). Others need a real foreign kernel (Chromium's sandbox,
   containers, io_uring). The first kind runs in an ordinary jail. The second runs in a
   micro-VM whose monitor is itself a jailed app. Both exist in part already.

## 2. What already exists

This study is not a fresh start. Three pieces are on main or upstream:

| Piece | Where | State |
| --- | --- | --- |
| **Peregrinus**, the in-jail lane | [peregrinus.md](../spec/peregrinus.md) (proposed 2026-12-06), `peregrinus/` (8 crates, about 19,000 lines) | Tracks A to D built. `scripts/peregrinus-vm-gate.sh` 24/24 on FreeBSD 16 arm64 with sysfil enforcing. The guests in that gate are small freestanding test programs. No real Windows or Linux app has run on Atrium yet: the Win32 shims have no FreeBSD port (Track E). |
| **The micro-VM lane** | Vaahana `vaahana user`; Atrium [kernel-hardening.md](../spec/kernel-hardening.md) §2 (`vmm.ko` loadable, `allow.vmm`, devfs ruleset 36), [pons.md](../spec/pons.md) (accepted 2026-12-20) | Proven on a Linux KVM host with Claude desktop. On Atrium: the policy's `[vmm]` table is empty, the arm64 bhyve backend exists in Vaahana, the x86-64 bhyve backend for micro-VMs is not wired. No Atrium spec describes this lane as a whole. |
| **Vaahana's own plan for Atrium** | Vaahana `docs/multi-host-architecture.md` (Principle 4), `docs/user-mode-security.md` | Names the same two tiers. Its security document makes the micro-VM the default and the in-process runtime the exception. |

Vaahana has moved a long way since Peregrinus pinned it (`31d6c3b`). It now runs real
programs on Linux hosts (7-Zip, PuTTY, Notepad++, SumatraPDF, WinMerge, Godot, Cave
Story), has its own Direct3D 11 and 12 on Vulkan (MIT, no vkd3d, no Wine), and runs
Windows code **natively, untranslated,** on x86-64 Linux hosts (`rt/native/`).

Earlier decisions this study builds on or revises:

- 2026-11-07: "Linux apps, if ever, run in a micro-VM lane, not a syscall layer."
  Kept as the default for Linux apps; narrowed in §4.2.
- 2026-12-01: Solum (our own thin hypervisor) dropped. Unchanged. The VM lane uses
  FreeBSD's `vmm.ko`.
- No Linux or Windows ABI in the kernel. Unchanged, in both lanes.

## 3. The security argument

### 3.1 The claim

> A foreign app, including one that has taken over its runtime, can do exactly what a
> hostile native app with the same `atrium.toml` can do, and nothing more.

It holds if these invariants hold. Each is checkable, and each should become a gate
check, not a sentence in a spec.

| # | Invariant | State today |
| --- | --- | --- |
| I1 | The runtime's process holds only what the manifest granted: no extra sockets, descriptors or tokens. | Holds by construction: it is launched by portcullisd like any app. |
| I2 | **No policy lives in the bridge.** Every rule the bridge applies (clipboard activation, link validation, texture budgets, picked files only) is enforced again by the owning service. The bridge is translation and convenience. | Mostly holds (Tabula, frescod and Scrinium enforce their own rules). Needs an explicit audit: the Peregrinus spec words some of these as if the bridge were the guard. |
| I3 | No code in portcullisd or jaild that exists for foreign apps. | Holds for the jail lane. The VM lane uses the generic `[vmm]` grant. |
| I4 | Nothing writable is shared between two apps or two personas: translation caches, VM snapshots and warm VM pools are per app and per persona. | Design rule; Vaahana's on-disk cache and `--session` pools must be scoped this way or turned off. |
| I5 | The foreign app's data at rest is in the persona's key group (the app overlay). That includes the translation cache, a VM's profile folder and any VM memory snapshot. | Holds for the overlay. Snapshots need a rule: in the overlay or in memory only. |
| I6 | No new kernel code is reachable only because an app is foreign. | Holds for the jail lane. The VM lane adds `vmm.ko`, reachable only from `[vmm]` jails. |

### 3.2 What an attacker gets, lane by lane

**Jail lane.** The foreign code reaches the FreeBSD system call surface that sysfil
leaves open, the same as any app. The translation of Windows or Linux calls happens in
the app's own process with no privilege, so a bug in it is a bug in the app. This is the
important difference from FreeBSD's Linuxulator and from WSL1, whose bugs were kernel
bugs. It also means the in-jail lane adds **no new trusted code at all**.

**VM lane.** The guest reaches `vmm.ko` (VM exits, instruction emulation, the virtual
interrupt controller) and the monitor's device models (console, filesystem share,
entropy, optionally network). The monitor is Rust, in capability mode, inside a jail, so
a monitor escape lands in an ordinary jail. Two walls instead of one, but `vmm.ko` is C
in the host kernel and is new attack surface. On Atrium the VM lane is therefore chosen
for **compatibility, not for security**: it is not safer than the jail lane, it is
different, and it costs memory (2 to 4 GB for an Electron app), start-up time and
integration.

This reverses the emphasis of Vaahana's own security document, which is right for
macOS and Linux hosts (where the alternative is an unconfined process) and not for
Atrium (where the alternative is already a jail).

### 3.3 Real weaknesses and what to do about each

1. **Raw system calls on x86-64.** On an x86-64 host the program's code runs natively.
   Its own `syscall` instructions (copy-protection stubs, copied ntdll stubs, Go
   binaries) reach the FreeBSD kernel with Windows or Linux numbers, which mean
   unrelated FreeBSD calls. Vaahana's document says a Windows binary "cannot issue raw
   FreeBSD syscalls"; that is true only when the code is translated (arm64). It is not
   an escape, because sysfil and the jail still apply, but it is wrong behaviour and it
   means the design must never lean on that sentence.
   *Fix:* Atrium already has the mechanism. Hospes K1 added a `procctl` hook that
   delivers `SIGSYS` for a `syscall` executed from registered address ranges
   ([hospes.md](../spec/hospes.md), step K1). Turned around (only the runtime's own text may
   make system calls; everything else traps to the runtime) it gives correct Windows
   behaviour, makes a native x86-64 Linux lane possible without rewriting instructions,
   and shrinks what hostile code can ask the kernel for. The Peregrinus spec's plan to
   rewrite `syscall` instructions with a JIT should be dropped for this.
2. **Programs that write their own code.** The Atrium kernel refuses mappings that are
   writable and executable at once (`kern.elf64.allow_wx=0`). The translated lane
   already complies (two views of one cache). The native lane must emulate a
   read-write-execute page by flipping it between writable and executable on faults.
   That needs no policy change, but programs with their own JIT (.NET, browsers) will
   be slower. Treat any request to loosen `allow_wx` for foreign apps as a refusal.
3. **Many processes.** The `app` sysfil profile denies `fork` and `execve`. Installers,
   compiler drivers and Chromium-style apps need them. Windows child processes can be
   more guests inside one runtime process (Vaahana does this). Linux apps that need
   real process trees belong in the VM lane. Do not widen `app`.
4. **Look-alike windows.** Foreign pixels can imitate an Atrium consent sheet inside
   their own window. Server-side chrome drawn by forum-wm, with a visible "foreign app"
   mark, and consent sheets that are always separate system windows keep the trusted
   path. Vaahana's viewer does the same with its amber border.
5. **Secrets.** Arca's rule is that apps use secrets and never read them. A foreign app
   expects DPAPI, the Windows credential manager or a Linux Secret Service. Today the
   VM lane seeds a passwordless keyring in the profile folder, protected only by the
   overlay's encryption. Acceptable as a start; a per-app Arca-backed store is the
   proper answer later.
6. **The 3D path.** A foreign game's Direct3D ends as Vulkan. In the jail lane that
   should be Atrium's own Vulkan driver with the ordinary `gpu` grant, where the client
   is already assumed hostile (per-jail accounts, resets charged to the culprit). Then
   a foreign game is no different from Ludus. Venus and a render server on the host
   are needed only in the VM lane and add another parser of hostile input; defer them.
7. **Supply chain.** One upstream, a very large runtime, pulled by a git pin. Keep the
   pin, the licence audit and a rebuild-from-source recipe; never follow a branch.
8. **Who the adversary is.** Native Atrium apps are mostly ours. Foreign apps will
   include real Windows malware. That makes the `app` profile and the manifest defaults
   the front line for the first time. The good side: ransomware in a wrapped Windows
   app can encrypt its own overlay and whatever files the person picked for it, and
   nothing else.

### 3.4 What is not a weakness

- Memory-unsafe code in the runtime (the C shims, the JIT). It is on the hostile side.
- The Linux call translation layer (`rt/syscall_freebsd.rs`, about 145 calls). Same.
- Running DXVK (zlib licence) or a program's own DLLs. They are guest payload.

## 4. Design

### 4.1 One front door, two lanes, three kinds of guest

Peregrinus stays the name and the only integration layer. Vaahana stays upstream and
embedded, not forked. What changes is that Peregrinus owns both lanes and chooses per
bundle, stated in `peregrinus.toml`, never guessed at run time and never falling back
silently from one lane to the other.

```
                       portcullisd launches a bundle like any app
                                        |
                 +----------------------+-----------------------+
                 |                                              |
        lane = "jail"                                    lane = "vm"
  runtime in the app's jail                     monitor in the app's jail (allow.vmm)
  (sysfil, vnet, overlay)                       guest kernel + agent + app in a micro-VM
        |                                              |
        +------------- peregrinus-bridge --------------+
           Fresco windows, Tabula, Lyra, Scrinium, Monstrator, Prelum
```

| Guest | Lane | Engine | Notes |
| --- | --- | --- | --- |
| Windows x86-64 | jail | Vaahana Win32 runtime; native on x86-64, translated on arm64 | The runtime is the whole of Windows. A VM adds cost and nothing else. |
| Linux, command-line and simple programs | jail | Vaahana Linux layer over FreeBSD calls | Only where the program passes; decided by the packager. |
| Linux, everything else (Electron, GTK/Qt desktops, anything with its own sandbox) | vm | real Linux kernel in a micro-VM | The 2026-11-07 decision, kept. |
| Plain FreeBSD, same processor | jail | none | See §4.3. |
| Plain FreeBSD, other processor | vm or translated jail | later | Low value; not planned. |

### 4.2 The Linux decision, restated

The 2026-11-07 study rejected a Linux syscall layer for two reasons: in the kernel it is
a standing source of kernel bugs, and anywhere it is an endless compatibility chase. The
first reason does not apply to an in-process layer inside a jail. The second still does.
So: the VM lane is the answer for Linux apps in general, and the in-jail Linux layer is
an optimisation for tools that happen to work (quick start, no guest image, no 2 GB of
memory), never a promise.

### 4.3 Plain FreeBSD apps

No emulation is involved, so this is the safest of the three, and it is mostly a
packaging and bridging job:

- **Command-line programs already work** in workspaces ([homes.md](../spec/homes.md)
  §5): a jail with a FreeBSD userland where `pkg` runs.
- **Graphical programs** need a display protocol. Vaahana's Wayland-to-Fenestra shim
  (today inside its VM agent) can run as a small process in the app's jail and feed the
  same bridge. **X11 programs are not supported** (Shankar 2026-12-26: no X11 unless
  there is a compelling reason), so there is no Xwayland, in base or as payload.
- **A FreeBSD userland as the jail's root**, installed by the person through Opifex
  as a layer, not shipped in base (GTK and Qt are LGPL).
- **Kernel features Atrium removed on purpose** stay removed: System V IPC, 32-bit
  compatibility. Programs that need them do not run. No setuid inside the jail.

### 4.4 "Transparent"

Opening an `.exe`, an AppImage or a FreeBSD package from Files should work without the
person learning any of this, but it must not mean "run it in place with my files":

1. Monstrator hands the file to `peregrinus-wrap` (as specified in peregrinus.md §7.4):
   unpacking and any installer run happen in a throwaway jail with no network.
2. One consent sheet names the program, says it is a foreign app, and offers the grants
   (default: a window and its own storage; no network, no files, no sound).
3. The result is an ordinary installed app, signed with the device's local key, shown
   in the Applications grid, removable in Settings, with a command-line way to do each
   step (`peregrinus-wrap`, `opifex`).

### 4.5 The VM lane in Atrium terms

This lane needs its own section in peregrinus.md; Pons already assumes it. In outline:

- The monitor (`vaahana user`) is the bundle's entry program, in a jail named in
  `[vmm]`, in capability mode after start. `allow.vmm_ppt` never.
- Devices: console, filesystem share, entropy; network only when the manifest has it,
  and then the monitor's user-mode network stack runs inside the jail's own vnet, so
  the app's pf rules apply unchanged.
- Files: only descriptors that came from Scrinium or picked workspaces are exported.
- Windows: the guest's Wayland shim feeds peregrinus-bridge directly; Vaahana's own
  viewer is not used on Atrium, forum-wm draws the trusted chrome.
- One VM per app per persona. No warm pool across apps. Snapshots per I5.
- The guest kernel and userland are a user-installed image (Linux is GPL: Atrium never
  ships it), fetched and verified by Opifex on first use.
- Work to do in Vaahana: the x86-64 bhyve backend for micro-VMs.

## 5. Does it fit the philosophy?

| Atrium rule | Jail lane | VM lane |
| --- | --- | --- |
| No foreign ABI in the kernel; BSD-native primitives | holds | holds (`vmm.ko` is FreeBSD's) |
| Every app is a jail; jaild alone makes jails; portcullisd enforces the manifest | holds | holds: the monitor is the app |
| No per-app code in portcullisd | holds | holds |
| Small, jailed, privilege-separated daemons; hostile input parsed without secrets | the runtime is large, but it is the app, not a service; no new daemon | same |
| Treat every client as hostile | this is what makes it work (I2) | same |
| Files through Scrinium, secrets in Arca, links through Monstrator | files and links yes; secrets are a gap (§3.3 item 5) | same |
| Permissive licences only in what ships | Vaahana MIT, no Wine, no vkd3d; DXVK zlib; OFL fonts stripped | Linux guest and Mesa are user-installed, never shipped |
| Userspace is Rust | trusted side yes; the C shims are on the untrusted side | same |
| Personal data only in the persona's key group | holds with I4, I5 | holds with I4, I5 |
| A command-line way for everything | `peregrinus-wrap`, `opifex` | same |
| Prefer native apps | foreign apps are marked as such and get the tightest defaults | same |

The one place the philosophy is strained is size: Atrium likes small things with one
job, and this brings in a quarter of a million lines. The strain is acceptable only
because none of it is trusted. The day any part of the runtime is given authority of
its own (a shared cache, a system-wide helper, a line in portcullisd) the argument in
§3 stops holding.

## 6. What should change in the current plan

1. **Processor order.** peregrinus.md makes arm64 the first host and x86-64 the last
   phase. The hardware is now x86-64, and Vaahana's native lane exists but builds only
   for x86-64 Linux (`build.rs` admits FreeBSD on arm64 only). Porting `rt/native/` to
   FreeBSD x86-64 is the first job.
2. **Pin.** Move from `31d6c3b` to a current Vaahana commit, behind the gate.
3. **System calls.** Replace the instruction-rewriting plan with the Hospes trap hook
   (§3.3 item 1).
4. **Prove it with real programs.** The gate should run 7-Zip (command line) and one
   window program (Notepad++ or SumatraPDF) in an enforcing jail, not only test stubs.
5. **Write the VM lane into the spec** (§4.5) and add FreeBSD apps as a guest kind.
6. **Audit I2**, and turn I1 to I6 into gate checks (for example: a guest that asks the
   bridge for an unpicked path, a clipboard read with no gesture, a second app's cache).
7. **Correct Vaahana's Tier 2 sentence** about raw system calls.

## 7. Decisions (accepted 2026-12-26)

All accepted as recommended, D8 as changed by Shankar.

| # | Decision | Recommendation |
| --- | --- | --- |
| D1 | Peregrinus owns both lanes behind one front door; lane fixed per bundle | yes |
| D2 | Windows in a jail; Linux in a micro-VM by default, in a jail only for programs that pass; FreeBSD in a jail with no engine | yes (narrows the 2026-11-07 decision, does not overturn it) |
| D3 | x86-64 host first, arm64 second | yes |
| D4 | Generalise the Hospes trap hook so only the runtime's text may make system calls in a foreign app's process | yes; small kernel change, reviewed like sysfil |
| D5 | Opening a foreign file wraps it into an app with a consent sheet; never run in place; defaults are window and own storage only | yes |
| D6 | Linux guest images and FreeBSD userlands are user-installed through Opifex, never in base | yes (licence policy requires it) |
| D7 | Foreign 3D goes through Atrium's own Vulkan driver with the normal `gpu` grant; no Mesa or Venus in base; starts when the driver has the features DXVK and the D3D12 layer need | yes |
| D8 | FreeBSD graphical apps: Wayland programs only. No X11 and no Xwayland unless a compelling reason appears (Shankar's change). System V IPC stays off | accepted as changed |
| D9 | Foreign windows carry a visible mark in the server-side chrome | yes |

## 8. First step if the decisions are accepted

Fold §4 to §6 into peregrinus.md as revision 2, then one proof on x86-64: port
`rt/native/` to FreeBSD, and run 7-Zip and one window program in an enforcing jail in a
disposable Vaahana amd64 guest, with the invariant checks of §3.1 in the gate. That
work touches the Vaahana repository (pull requests there merge on Shankar's word).
