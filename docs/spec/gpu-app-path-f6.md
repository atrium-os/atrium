# F6: the app GPU path

*Status 2026-11-05: option A chosen (Shankar). G3's library is built (`atrium-gpu-app`), G2's channel runs on gpusim (`atrium-gpu-fuzz`), and runs an app's own kernel end to end on gpusim (`app-path-e2e`). G1 is done (bb3f7ba4): VM faults fail their work with EIO at once, and app code is bound read-only (ABI rev 3). Threat model §2.5.3 and §2.5.4 row F6. Owner: the GPU driver
thread, with Fresco for the broker wiring.*

## What F6 must end with

An app that brings its own shaders (a 3D app, a game, an ML job, Orbis) runs them on the GPU
with:
- no GPU fd in the app's jail ("apps hold no GPU fds" stays true);
- its own GPU VM, holding only its own buffers and code;
- every PM4 packet written by the broker, never by the app;
- a hang or fault that costs only that app: its work fails with EIO and the others carry on.

## What is already true

- **F1 is done** (`atrium-gpu-amd/ISOLATION.md`). Per-VM page tables, queue ownership, deferred
  frees, revocable doorbells and a root-only control node are in place. The attestation gate
  passes on gpusim (`etc/jaild.policy.toml`), but status stays `experimental` until the
  isolation test has run on silicon.
- **The hang model is done** (622693d1). Completions are tracked per queue. A watchdog stops a
  queue that makes no progress for `hang_ms`, and the work it owed fails with EIO.
- **The split is done** (Fresco F4b to F4d, F3). Each client has a jailed renderer with no GPU
  node, the broker reads only fixed records, and the broker fuzzer exists.
- **The broker already turns validated data into RDNA4 work.** frescod's gpu backend uploads our
  own `bin`/`raster` ISA, builds PM4 with `atrium-rdna4-cmd`, and submits it. The app path
  reuses that machinery, with the app's ISA in the app's VM.

## The trust question (decided: A)

§2.5.3 puts the shader compiler in the app's jail and has the broker receive "machine code plus
the aqueduct-gpu §11 validation record". But anything the app's jail produces, the app controls.
That includes the record. A malicious app can send any machine code with a record that says it
is fine. So for a hostile app, only three things confine it:
1. the GPU MMU: its VMID and the page tables the kernel built (F1);
2. the broker writing every PM4 packet, so app data never reaches the CP as commands;
3. the watchdog, so a hang costs only that app's queue time.

That is also how amdgpu treats user ISA on Linux. Validation (§11's bounded loops and
descriptor coverage) still catches buggy shaders early. But it is not a security boundary for
code an app compiled itself.

Options:
- **A. Untrusted ISA (recommended).** Compile in the app's jail, as §2.5.3 says. The broker
  checks only the code header against hardware limits (VGPR/SGPR counts, LDS size, workgroup
  size, code size) and builds every packet itself. aqueduct-gpu §11 gets amended to say its
  validation is advisory for app-compiled code. This is the smallest piece to build and is
  honest about the boundary.
- **B. A per-app compiler jail run by the broker.** The broker trusts the record from a compiler
  jail it launched. This only helps until a hostile SPIR-V exploits the compiler, and then
  it is the same as A. It also costs an extra process per app.
- **C. Install-time code only.** The broker accepts only code that atrium-pkg's install hook
  compiled and validated, looked up by hash in Tessera, and there is no runtime shader upload.
  This matches §11's wording most closely, but it rules out runtime-generated shaders. It can
  be added later on top of A as a cache.

## Slices (written for option A)

### G1. Driver: what a broker needs to host app VMs (done, bb3f7ba4)
- The broker creates one VM per app on its own device fd. The ABI already supports this.
- Code BOs: today a VM's PTEs are always writable. Add a read-only bind flag so app code and
  constant buffers can't be overwritten by the app's own dispatches. This is hygiene, not
  isolation, since the app can only damage itself.
- Fault reporting: a VM fault should fail that VM's outstanding work with EIO at once, instead
  of waiting `hang_ms` for the watchdog.
- Per-app scheduling weight (deferred): with two shared hardware queues, the `SCHED` weights are per
  queue, not per app. Real per-app weights wait for per-VM MES queues (review §A2.3), which is
  also what removes the brief `EBUSY` one app's work can cause another.

### G2. The broker protocol for app GPU work (built, in review with Fresco)
Each app context is its own `SOCK_SEQPACKET` connection to frescod's GPU socket
(`FRESCOD_GPU_SOCK`), separate from the renderer channel. Reaching the socket is the grant (the
TCB mounts it only for jails with `gpu.access`), and a uid holds at most 4 contexts. Records are
the split's 96-byte framing in their own kind range (`fresco_split::gpu`):
- `HELLO(arch, upload, work)` with two broker-made slots: the broker's GPU architecture id, and
  shared memory for code uploads and work records.
- `CODE(id, bytes)`: a code header and machine code from the upload slot. The broker copies it
  out, checks the header for that architecture, and loads it read-only into the app's VM.
- `BUFFER(id, size)` → `BUFFER_OK(id, va)` with a staging slot; `WRITE` and `READ` copy
  between the staging slot and the buffer (a copy for now; F4e's zero-copy import replaces
  it); `FREE(id)`.
- `SUBMIT(fence, bytes)`: work records from the work slot (bind code, user data, dispatch,
  barrier), built into a ring that is read-only to the GPU, so the app's own dispatches cannot
  rewrite the packets after theirs. Answered `DONE(fence)`, or `LOST(fence, EIO)` after which
  the connection closes and the VM goes with it.
- Anything refused gets `REFUSED(reason, detail)` and the connection closes.

The broker side is `atrium_gpu_app::session`: a `Session` written against an `Arch` trait (code
header checks and the packet builder; `Rdna4` is the one implemented) and a `Backend` trait (the
driver; `AmdBackend` drives atrium-gpu-amd), so another GPU slots in without changing the
channel or the records. Tests: `atrium-gpu-fuzz honest` (8 checks) and `atrium-gpu-fuzz
hostile` against `frescod` with `FRESCOD_GPU_ONLY=1` on gpusim.

On a disposable commissioned guest, add an `[[exec.env]]` entry with `key = "ATRIUM_F6_ACCOUNTING"` and `value = "1"` to the root-owned `/etc/atrium/services.d/40-atrium-frescod.toml` before the operator boots the service. Read its stderr in `/var/log/atrium/atrium-frescod.log`. Remove the entry and restart the service during operator teardown to restore the default. For each live F6 connection it records the connection serial, peer UID and the broker's process-local descriptor for the driver-created GPU VM. At each device-completed fence it records the same tuple and the page-rounded resource charge the session enforces. The fixed submission ring, fence page, staging and driver metadata are separate. The peer UID belongs to the Aqueduct executor on the jailed renderer path. Match overlapping VM descriptors against the device service's descriptor inventory and bracket lifecycle changes with kernel VM and BO counters. Numeric descriptor values can be reused after close.

Open: a global GPU memory budget across contexts (today one app can use up to 256 MiB, and
gpusim answers ENOSPC once the pool is full), and folding the hostile run into
`scripts/fresco-split-fuzz.sh`.

### G3. Broker PM4 builder (library done)
- `atrium-gpu-app` (6dcd221f): code header checks, the closed record set (bind code, user
  SGPRs, dispatch, barrier), and a builder that writes every packet with `atrium-rdna4-cmd`. A
  mutation fuzzer is built in, and it found an overflow on its first run. `app-path-e2e` (feature
  `e2e`) stands in for the broker on the device: an app's own kernel runs in its own VM, the
  same kernel aimed at that VA from a second app's VM writes only that app's page, and bad
  headers and oversized dispatches are refused before anything is submitted.
- A library crate turns a validated frame into PM4 with `atrium-rdna4-cmd`, using the app's VAs
  and the broker's own syncobj.
- On EIO the app's GPU context is lost: the broker reports it, drops the app's VM, and the app
  starts again with a fresh one.

### G4. Tests on gpusim (hostile apps) (passing: `atrium-gpu-fuzz isa` and `hostile`)
- An honest app's compute shader fills a buffer that it then reads back.
- Hostile ISA:
  - an infinite loop: the watchdog fails it with EIO, and another app's dispatch runs within
    `hang_ms`;
  - loads and stores at another app's VAs: they fault in the hostile app's VM, and nothing leaks;
  - huge dims and bad headers: the broker refuses them.
- The broker records are fuzzed (an F3 extension).

Status 2026-11-05 on gpusim 354fffb: all of the above pass through frescod (`atrium-gpu-fuzz isa`:
a self-branching kernel is lost with EIO while another app's dispatch completes in 5 s; stores
at VA 0, a high VA and past the app's buffer are each lost with EIO; an honest app is served
afterwards). On gpusim 354fffb the spinning kernel took about 20 s to fail, because the
dispatch ran inside the doorbell write. Since gpusim 3d31e61 (async doorbell) it is lost after
5.2 s, i.e. at `hang_ms` (5 s), and the other app finishes in 4.7 s. G5 still has to measure the
real time to fail on silicon.

### G5. On silicon (needs Shankar's OK)
`test_gpu_isolation` and the hostile-ISA test on the R9700. They deliberately cause VM faults
and hangs on a shared GPU, so they run only when it is quiet and Shankar says so. Passing them
is what lets the stanza go to `production`.

## Order
G1 (driver, done 37148ed4), then G3 (library, testable without the broker), then G2 (with Fresco), then G4,
then G5.


### Device-specific RDNA4 completion

The F6 session, the on-device app-path check and Fresco's compute renderer
finish each compute stream with the same command builder. On R9700 it emits
an eight-dword GFX12 end-of-pipe packet, including INT_CTXID, with GL2 writeback
and no userspace interrupt. The driver supplies the interrupt that signals the
submission syncobj. Gpusim uses its six-body-dword packet and raises the interrupt
from that packet. Device discovery selects the form for each VM. F6 answers
`DONE` only after its bounded syncobj wait succeeds.


### Offscreen RGBA8 graphics

Each F6 connection owns separate graphics pipeline and target tables. A
pipeline describes a packed XYZ position input and a constant fragment color
supplied as four finite floats in [0, 1]. Frescod compiles both stages from
these typed inputs and checks the NGG and pixel shader ABIs. The vertex stage
takes binding zero, location zero, stride 12, attribute offset zero, and a
per-vertex R32G32B32_SFLOAT. The client receives only a pipeline handle.
Targets are RGBA8 UNORM, single-sample, and 1–64 pixels per edge.

A varying-pipeline request carries only a new pipeline handle. It selects the
trusted XYZ/RGBA vertex fetch and smooth location-0 fragment input. Position
and colour share a 28-byte binding, with the four colour floats starting at
byte 12. Frescod validates the compiled stages and remembers this layout for
draw-range checks.

A render message carries a fence and one 56-byte work record. The record
names the pipeline, target, vertex buffer and readback buffer. It gives the
first vertex, three-vertex count, binding and readback byte offsets, and the
clear color. Before drawing, the service checks the complete vertex and
readback windows against the connection's live buffers and charges the
physical storage to that context. It clears a private linear 64×64 target
and submits a broker-built indirect buffer to a strict graphics-family queue
on the physical gfx1201 adapter. After the GPU fence, the service copies the
logical rows from the 256-byte pitch into the tightly packed readback buffer
and answers DONE. The caller can then read its buffer through ordinary F6
staging. Both object kinds have explicit release messages.

Host protocol and session tests cover these operations using a marked device
row to check pitch and copy boundaries. Both reference and hardware runs use the same loader graphics clear app,
with explicit Vulkan state and a full-image readback.
