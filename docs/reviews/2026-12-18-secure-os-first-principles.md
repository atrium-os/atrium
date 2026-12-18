# A secure OS from first principles, then constrained

> **Amended 2026-12-18** after the [critical review](2026-12-18-microkernel-design-review.md).
> "No root" below means no ambient super-user and no global namespace. The design does
> have a root of authority (the root task, then the supervisor), and its trusted base is
> listed honestly in [atrium-microkernel-system.md](../spec/atrium-microkernel-system.md)
> §10. The parts of this note that can be done on FreeBSD today are milestone M0 of the
> [kernel spec](../spec/atrium-microkernel.md) §17.


**Status: design study, 2026-12-18.** Shankar: "since you know the Atrium philosophy, how
would a secure OS built from ground-up look like? maybe we start there and then constrain
it." Companion to [the kernel investigation](2026-12-18-atrium-kernel-investigation.md),
which started from FreeBSD and worked forward; this one starts from nothing and works back.

Part 1 states the principles Atrium already lives by. Part 2 designs an OS around them with
no constraints at all. Part 3 adds the real constraints one at a time and says what each one
costs. Part 4 sorts every idea into "Atrium can do this on FreeBSD now", "needs a new
kernel", and "needs hardware we don't have".

## Part 1. The Atrium principles

Each of these is already a rule somewhere in the tree. Stated plainly:

| # | principle | where Atrium already does it |
|---|---|---|
| P1 | **Nothing is ambient.** A program can do only what it was handed. Default deny. | portcullis manifests, sysfil, Capsicum in decoders |
| P2 | **Use, don't hold.** Apps use secrets through a service; they never see the bytes. | Arca and its courier |
| P3 | **Parse hostile input where there is nothing to steal.** No secrets, no network, no other files in the parser's reach. | Navigator engines, Folium, Capsa, Vinculum, Tactus, decision D9 |
| P4 | **The person's action is the authority to cross a boundary.** A real click mints the right; an app cannot ask its way across. | frescod activation tokens, Scrinium picker, opening-files (one file as one descriptor) |
| P5 | **The system draws the truth.** Who a window belongs to, which persona, where a password goes: drawn by the system, not the app. | atrium-chrome, persona colours, Limen credential slots |
| P6 | **Data belongs to a person's side of life, and dies with its key.** | personas, key groups, Tessera encryption, erase by key destruction |
| P7 | **Name things by what they are.** Content hashes for code, data, scenes and updates. | Tessera, Fresco scenegraph, Aqueduct CAS, CAS delta updates, signed bundles |
| P8 | **One job per service, its own identity, the smallest grant.** | every daemon has its own uid and jail |
| P9 | **Every client is hostile.** One wire profile. Bound everything before buffering. | AGENTS.md review checklist |
| P10 | **Crash is normal; recovery is designed.** | fresco-recovery replay, supervisor budgets, A/B boot |
| P11 | **What runs is what was signed, and the machine can prove it.** | tpm-boot, signed kld, KLP, measured boot |
| P12 | **Everything the GUI does, a CLI does too.** | cli-parity |

## Part 2. The unconstrained design

Assume: any hardware we want, no compatibility debt, all code written fresh. Working name
below is just "the system".

### 2.1 One rule underneath everything

**The only authority is an unforgeable handle (a capability), and the only way to get one
is to be given it.** There is no root, no uid, no global file namespace, no global process
list, no "the network". Everything P1–P12 asks for falls out of this one rule plus the
services in 2.4.

- A capability names one object and a set of rights on it. Rights only narrow when passed.
- **Every capability can be revoked.** A grant made through the UI can be taken back while
  the app runs, and every copy it made dies with it. (Capsicum, the closest thing FreeBSD
  has, cannot revoke a descriptor once it is passed.)
- **Every capability carries who gave it** (a badge). A service receiving a call knows the
  caller's identity from the channel itself, not from a uid lookup that can be raced.

### 2.2 The kernel

Small, verified, and boring:

- **Objects:** memory regions, address spaces, threads, channels, notifications, interrupt
  lines, DMA domains (IOMMU contexts), timers, and capability spaces. Nothing else: no
  files, no sockets, no users, no paths, no devices.
- **Size and proof:** tens of thousands of lines of Rust, with its central invariants proved
  (isolation between address spaces, capability rights never grow, revocation is complete,
  the scheduler's time guarantees). seL4 shows this is possible at that size.
- **Scheduling with budgets:** every component has a CPU budget and period, so a hostile
  app cannot starve the compositor or the audio path. Laminar's classes become budgets.
- **Memory is a resource you hold:** a component can only allocate from memory it was given,
  so one app cannot exhaust kernel memory for the others. No global heap in the kernel.
- **IPC is the hot path, designed as such:** synchronous calls for small requests (a few
  hundred cycles), shared-memory rings plus notifications for bulk data (audio, scenes,
  disk blocks), and content-addressed payloads for anything large (Aqueduct's CAS, moved
  into the design).

### 2.3 Components and cells

- A **component** is an address space with its threads and capabilities.
- A **cell** is the unit an app, a service or a driver runs as: one or more components plus
  their grants, a resource budget, and a principal (2.5). It replaces the jail, the uid and
  the process group at once.
- Only one component, the **supervisor** (Portcullis's successor), creates cells, and only
  from a signed manifest. A cell's grants are exactly what the manifest declares and what
  the person has granted since. Nothing else can be reached because nothing else can be named.

### 2.4 System services, each a cell

| service | role | its own rule |
|---|---|---|
| **supervisor** | makes cells from signed manifests, restarts them on budget | the only minter of cells |
| **vault** (Arca) | keys, passwords, tokens, cookies | **runs on its own core or in a hardware-isolated enclave**; apps hold capabilities to *operations* (sign this, present this cookie to this origin), never to bytes |
| **compositor** (Fresco) | owns the screen and all input | the trusted path: mints activation capabilities from real input only; draws chrome, persona colour and secure prompts that apps cannot cover or imitate; has a secure attention key |
| **store** (Tessera) | content-addressed storage | holds ciphertext per key group; hands out directory and file capabilities; cannot read a persona's data unless that persona is unlocked |
| **picker** (Scrinium) | the powerbox | the only way an app gains a file it did not create: the person picks, the app receives a capability to that one file |
| **fetcher** (Nuntius) | the network | apps never touch the network; they hold capabilities to **destinations** (an origin, a mail server), and the fetcher speaks to them. Raw sockets are a grant very few cells hold |
| **identity** (Vestibulum, Sigillum) | who is at the keyboard, tokens | unlocking a persona releases its key group to the store and vault, nothing else |
| **broker** (Limen, Monstrator) | app to app | roles with typed contracts; one app embeds another without either trusting the other |
| **drivers** | one cell per device | a device capability plus a DMA domain plus an interrupt line; nothing else. A driver that parses radio frames or USB descriptors has no secrets, no files, no network |

### 2.5 Identity

The principal of a cell is a tuple: **(person, persona, app, publisher, instance)**. The
kernel does not know it; the supervisor stamps it into the badge of every channel the cell
is given. A service answers "who is calling" by reading the badge, so Mail · Work and
Mail · Personal are different principals by construction, not because two uids happen to
differ.

### 2.6 Storage and data

- **Code and data are named by hash.** A program is a manifest of hashes; the loader maps
  only pages whose hash is in a signed manifest. Unsigned code has no way to become
  executable: W^X is a property of the loader, not a sysctl.
- **No paths cross a cell boundary.** A cell sees its own data directory and the files it
  was handed. "Open with" passes a file capability, never a name.
- **Every persona is a key group.** The store holds ciphertext; erasing a persona is
  destroying one key in the vault.
- **Versioned by default:** since content is immutable, every save is a snapshot, so
  ransomware-style overwrites can be undone by the person.

### 2.7 Devices and hostile input

- IOMMU always on; a device can only reach memory its driver cell was given.
- Every parser of untrusted bytes (USB, Bluetooth, Wi-Fi frames, filesystems on sticks,
  images, fonts, PDFs, web content, mail) runs in a cell with nothing worth stealing, and
  restarts on crash. This is P3 made universal.
- Hot paths (NVMe, GPU queues, NIC rings) are user-space drivers mapping the device
  directly, with the kernel only routing interrupts: the speed of in-kernel drivers
  without kernel privilege.

### 2.8 Memory safety, all the way down

- Rust everywhere; `unsafe` only in the kernel's audited core and in drivers' MMIO
  accessors, each with a proof or a `SAFETY:` argument.
- Hardware memory safety under that: **CHERI** capabilities (pointer bounds in hardware),
  or at least **MTE** (memory tagging) plus PAC and BTI on arm64, CET on x86.
- JIT only in cells holding a JIT capability (Navigator's live code), never in the vault,
  compositor or supervisor.

### 2.9 Boot, updates, recovery

- Measured boot from a hardware root; the kernel, supervisor and vault are measured; the
  vault's keys unseal only for the expected measurements (TPM or secure element).
- Updates are content-addressed deltas into an A/B system; components update live by
  restarting with state handed over; the kernel is small enough that it rarely changes.
- Any component may crash; its clients reconnect and replay (as Fresco clients do today).

### 2.10 The person sees and controls authority

- "What can this app do?" is a direct listing of the cell's capabilities, in words.
- Every grant made by the person can be revoked live (2.1), and the app sees the object
  disappear, not a policy flag it may ignore.
- Every crossing of a persona boundary is visible and off by default (personas.md).

### 2.11 Compatibility, if any

POSIX is a **personality**: a library plus a helper component that builds a Unix-looking
world (paths, fds, fork) out of the capabilities a cell was given. A POSIX program sees a
filesystem, but it is only its own directory and its granted files. This is Fuchsia's
Starnix model. Native programs skip it.

### 2.12 Content addressing and the kernel

Asked 2026-12-18 ("we also use content addressing a lot. does it have a place in the
kernel?"). **The kernel guarantees immutability; user space does the naming.**

What content addressing gives Atrium is one promise: *a name always means the same bytes*.
Hashing makes the name; something has to make sure the bytes cannot change underneath it.
Only the second part needs the kernel.

**In the kernel (a few hundred lines, no crypto):**

- **Sealed memory objects.** A memory object can be sealed once, after which no one,
  including its creator, can write it again. A sealed object can be mapped read-only by any
  cell holding a capability to it, shared without copying, and passed over IPC with no
  time-of-check-to-time-of-use gap: the receiver reads exactly what the sender hashed.
- **Executable mappings only from sealed objects, and only through one minter.** Pages
  become executable only if they come from a sealed object *and* the mapping is made with an
  exec capability that only the code verifier cell holds. The verifier checks the hash
  against a signed manifest; the kernel only enforces "sealed, and minted by the holder".
  W^X becomes structural.
- **Sealed objects in IPC.** An Aqueduct message carries a capability to a sealed object
  instead of bytes. Fresco scene uploads, Tessera blocks and update chunks travel
  zero-copy and cannot be changed in flight.

**Out of the kernel, in cells:**

- **Hashing, manifests, signatures, the CAS index**: the store (Tessera), the verifier and
  Aqueduct's payload store. Hashing large objects is unbounded work, and a SHA-256 or
  signature implementation in the verified core would grow what has to be proved.
- **Deduplication** is the store handing out *the same* sealed object for the same hash.
  The kernel never scans memory for identical pages: kernel-wide dedup (Linux KSM) is a
  known cross-tenant timing side channel. The store dedups only public or signed content
  (code, bundles, fonts), and **never across personas** for private data.
- **A hash is never a capability.** Knowing a hash must not grant the bytes, or anyone
  could test whether a machine holds a known file. The store looks a hash up only inside
  what the caller's capability already covers.
- **Boot measurement** happens before the kernel, in the loader (tpm-boot already does
  this); the kernel and the first cells are themselves sealed, hashed objects.

## Part 3. Adding the constraints

Each constraint below is real for Atrium. They are ordered from least to most damaging to
Part 2.

### C1. Licences are permissive only

- **Rules out reusing** seL4 (the kernel is GPLv2), Linux, Genode's core (AGPL/commercial).
  We may read their papers, not their code.
- **Keeps** the design; Hubris, Theseus, Redox (MIT/MPL) and FreeBSD (BSD) are usable.
- **Cost:** a verified kernel must be our own. Moderate.

### C2. The team is one person and AI agents

- Full seL4-style proof (≈20 person-years for seL4) is out of reach. Keep the kernel tiny
  and prove the core invariants with Kani and Verus, which the project already runs
  (1178 Kani harnesses today).
- Everything that can stay off the critical path does: drivers in cells, compatibility as
  a personality.
- **Cost:** proof becomes "strong checking of the core", not a full refinement proof.

### C3. Hardware we actually have

- The Apple Silicon Mac (arm64 VMs through Vaahana) and the amd64 R9700 box. **No CHERI**.
  MTE on arm64 is limited to a few chips and is not exposed to our VMs.
- **Keeps:** IOMMU (SMMUv3, VT-d, AMD-Vi), PAC/BTI, CET, TPM.
- **Loses:** 2.8's hardware memory safety; it becomes "where available". Software memory
  safety (Rust) carries the load alone.

### C4. Drivers

- Laptop hardware is a long tail; every Rust OS has stalled there.
- **Keeps:** the cell-per-driver model (2.7); we start with virtio, NVMe, xHCI, one NIC,
  the AMD GPU (already ours), Aura's Wi-Fi.
- **Loses:** "runs on your laptop" for years. One chosen machine first.

### C5. Performance: near native, GPU and games included

- Microkernel IPC costs are real but small when the hot paths use rings, not calls (2.2,
  2.7). The risky paths are the filesystem and the network stack, which a classic
  microkernel puts in a server.
- Two ways through: (a) keep Part 2's microkernel and engineer the store and network as
  ring-driven cells; (b) the **framekernel** compromise from the companion note: one
  address space for kernel services, isolation by the Rust type system, hardware
  isolation only for drivers and untrusted parsers.
- **Cost of (b):** a logic bug in a kernel-side service then has whole-kernel reach,
  because language isolation is not hardware isolation. **Cost of (a):** more design work
  on the two hottest paths and a performance risk we can only measure by building it.
- This is the biggest single fork in the road (decision F-D3 below).

### C6. Atrium's existing code: about 350 Rust crates written for FreeBSD

- Every daemon uses kqueue, Capsicum, jails, process descriptors, `getpeereid`, nullfs
  mounts, pf ioctls. 2.11's personality is therefore **required from day one**, not later,
  and must be good enough to run jaild and portcullisd unmodified at first.
- Then the native capability API is introduced underneath, and services move to it one by
  one, starting with the ones whose security gains most (vault, compositor, supervisor).
- **Cost:** the personality is most of the kernel-facing work (the 188-syscall surface in
  the companion note). It does not weaken the design, because it is built out of the
  cell's capabilities and cannot reach past them.

### C7. FreeBSD binaries and packages must run

- Adds the FreeBSD binary ABI (libc.so.7, libsys.so.7, rtld) to the personality.
- **Cost:** ABI-exact struct layouts and error behaviour; differential testing against
  FreeBSD. Moderate, and the companion note's K0–K2 already plan it.

### C8. Jails, as Atrium uses them

- A jail becomes a cell running the POSIX personality, with vnet as its own network
  capability set and the sysfil profile as its personality's syscall table.
- `jail_set` and friends become supervisor calls. **Cost:** small, once C6 exists.

### C9. FreeBSD keeps shipping while this is built

- Two systems for years. Everything in Part 4's first column should be done on FreeBSD
  now, so the product gets most of the benefit regardless.

## Part 4. Where each idea can live

| idea (Part 2) | on FreeBSD today | needs a new kernel | needs hardware we lack |
|---|---|---|---|
| default-deny grants from signed manifests (2.3) | **yes**, portcullis | | |
| use-don't-hold secrets (2.4 vault) | **yes**, Arca | vault on its own core or enclave: partly | secure enclave |
| parsers with nothing to steal (2.7) | **yes**, and should become universal | | |
| activation from real input, trusted chrome (2.4) | **yes**, frescod | secure attention key that bypasses everything: better with one | |
| per-file capability handover (2.6) | **yes**, Scrinium and opening-files | | |
| personas as key groups (2.6) | **yes**, Tessera encryption | | |
| destination capabilities instead of sockets (2.4 fetcher) | **mostly**: Nuntius exists, vnet plus pf scope apps; could go further | | |
| badge identity on every channel (2.5) | **partly**: `getpeereid` plus the app registry; a new "who is calling" field in Aqueduct's envelope, stamped by portcullisd, would close most of the gap | true unforgeable badges | |
| code mapped only from signed hashes (2.6) | partly: signed kld, signed bundles; no per-page check for userland | yes | |
| versioned-by-default storage (2.6) | **yes, cheaply**: Tessera is already immutable underneath; snapshots per save is a policy | | |
| live revocation of any grant (2.1) | **no**: Capsicum cannot revoke passed descriptors; we can only kill the app | **yes** | |
| no root, no global namespace (2.1) | **no**: root and the host namespace exist; jails narrow them | **yes** | |
| per-component memory and CPU budgets (2.2) | partly: rctl and Laminar | **yes**, as a kernel guarantee | |
| verified kernel core (2.2) | no | **yes** | |
| user-space hot-path drivers with IOMMU (2.7) | partly: Vinculum, Tactus in user space; GPU and NVMe in kernel | yes | |
| hardware memory safety (2.8) | PAC/BTI/CET where on | | **CHERI, MTE** |

The left column is a list of things worth doing on FreeBSD whatever is decided about a
kernel. The middle column is the real case for a new kernel: **revocation, no ambient
authority anywhere, guaranteed budgets, and a verified core.** Those are the properties
that address the logic-bug class (30% of FreeBSD's kernel advisories, and most jail
escapes), which Rust alone does not.

## Part 5. Decisions for Shankar

| # | decision | recommendation |
|---|---|---|
| **F-D1** | Adopt Part 1 (P1–P12) as Atrium's written security principles, in AGENTS.md or a short `docs/PRINCIPLES.md` | **Yes**; they are already practice. **Accepted** (Shankar 2026-12-18) |
| **F-D2** | Do the left column now on FreeBSD: badge identity in Aqueduct, versioned saves on Tessera, parsers-with-nothing-to-steal everywhere, destination capabilities for every networked app | **Yes**, as small separate specs. **Accepted** (Shankar 2026-12-18) |
| **F-D3** | For a new kernel: the Part 2 microkernel (a: hardware isolation between services, more design risk on the store and network paths) or the framekernel (b: one address space, Rust isolation, faster to build) **Decided 2026-12-18 by Shankar: (a)**, "the true microkernel with a very small trusted surface". As recommended: **(a) as the target, measured early**: the middle column only pays off fully with hardware isolation between services. Build K1–K3 of the companion plan on (a) and measure the store and IPC paths before K4; fall back to (b) if they miss by more than ~10% |
| **F-D4** | POSIX/FreeBSD as a personality built from capabilities (2.11, C6–C8) rather than the kernel's native API | **Yes**. **Accepted** (Shankar 2026-12-18) |
| **F-D5** | Hardware memory safety: design for CHERI/MTE as optional, don't depend on it | **Yes**. **Accepted** (Shankar 2026-12-18) |

If F-D3 is (a), the companion note's plan keeps its gates but K1 builds a capability
microkernel instead of a framekernel core, and K2's personality runs as a user-space
component beside the POSIX programs it serves.
