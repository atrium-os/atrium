# GPU placement: which GPU an app draws on

> **Status:** proposed 2026-12-26, for review; §6 (reserving a GPU, at the
> owner's request) added the same day. Nothing here is built. Today
> the GPU broker (`aqueduct-gpu-host --transport broker`) chooses once, at
> start, between the GPUs it has proven (`PROVEN_GPUS`: the gfx1036 iGPU)
> and the CPU executor, and never moves a client
> ([aqueduct-gpu.md](aqueduct-gpu.md), `broker.rs` `choose_device`). This
> spec is what replaces that choice on a machine with two GPUs.

## 1. The question

A desktop or laptop can have two GPUs: an integrated one in the CPU (the
Ryzen's gfx1036, sharing system memory and the CPU's power budget) and a
discrete one (the R9700, its own VRAM, its own tens of watts). Each display
connector belongs to one of them. Other systems split the work several ways:

- Laptops (Optimus, PRIME, AMD hybrid): the iGPU drives the panel, a game
  draws on the dGPU, and its frames are copied to the iGPU for scanout. The
  dGPU sleeps whenever nothing draws on it.
- A desktop with the monitor on the dGPU, as on girivs-ubuntu: an app can
  draw on the iGPU and have its frames copied to the dGPU for scanout. That
  saves energy only if it lets the dGPU stay idle, which a dGPU driving a
  display mostly is anyway.
- Browsers: Chromium and Firefox ask the platform for a "low power" or "high
  performance" adapter (WebGL `powerPreference`, WebGPU `powerPreference`,
  DXGI's GPU preference). The platform decides; on Windows the person can
  override it per app in Settings.

## 2. Decision: the OS places, the app may hint

The OS decides which GPU an app draws on. An app may only say what it would
like. Reasons:

- An app knows its own work. Only the OS knows the power source, the posture
  ([atrium-power-posture.md](atrium-power-posture.md)), which GPU drives the
  display the app's window is on, what else holds each GPU awake, the heat,
  and whether each GPU's driver is proven to keep clients apart
  ([gpu-isolation.md](gpu-isolation.md)).
- The broker already chooses for every client and never lets one pick a
  device node: apps get a minted descriptor or the CPU executor. Placement
  is one more input to that choice, not a new authority.
- A hint that could force a GPU would let an app keep the dGPU awake, or
  push its work onto a GPU whose isolation has not been proven.

### 2.1 The hint

- Manifest: `[gpu] preference = "low-power" | "high-performance" | "none"`
  in `atrium.toml` (default `none`). Portcullis passes it to the broker with
  the jail's door, as it passes the uid and jid today; the app cannot change
  it at run time.
- Vulkan has no power preference of its own. `atrium-vk-icd` enumerates
  one physical device: the one the broker placed the app on. An app that
  enumerates sees one GPU, so no app can pick around the placement. (A
  later version may list both for apps whose manifest asks for
  `gpu.multi = true`, such as a compute app; out of scope here.)
- The browser's `powerPreference` is a hint inside Navigator's engine jail:
  `navigatord` maps it onto the engine's own manifest preference when it
  starts the engine, never per page.

## 3. When the OS places an app, and on what

The broker places a client once, when its session opens (the first
`OP_GPU_HANDSHAKE` on its door). It never moves a running session: moving
means rebuilding every buffer, image, pipeline and in-flight fence on the
other GPU. A placement that has become wrong (the power source changed, the
window moved to another display) takes effect for the app's next session,
except for relocatable sessions, which the broker may move while they run
(§6.3): when a person reserves a GPU (§6), and to let a GPU sleep (§3.3).

### 3.1 Inputs, in order

1. **Proven isolation.** A GPU whose driver has not passed the isolation
   checks (`FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`,
   `FEAT_CACHE_ISOLATED`, and an entry in `PROVEN_GPUS`) gets no app. This
   rules out the R9700 today.
2. **The display.** The GPU that drives the connector the app's window is on
   (Forum knows; the broker asks `forum-wm` for the window's output when the
   session opens, or takes the primary output when there is no window yet).
   Drawing on the other GPU costs one copy of every shown frame: at 1920x1080
   and 60 frames a second, about 0.5 GB/s and one more frame of latency at
   worst.
3. **Whether the other GPU could sleep.** The iGPU saves energy only if
   nothing else keeps the dGPU awake: the dGPU sleeps (runtime D3, BACO on
   AMD) only with no client, no scanout and no pending work. The broker
   counts live sessions per GPU; the display service says whether the dGPU
   is scanning out.
4. **The posture and the power source**
   ([atrium-power-posture.md](atrium-power-posture.md)): `powersave` or on
   battery favours the GPU that lets the other sleep; `performance` or Game
   Mode favours the faster one.
5. **The kind of app**, from its manifest hint (§2.1): the compositor,
   browser engines, video and ordinary apps default to `low-power`; a game
   under a Game Mode lease ([game-mode.md](game-mode.md)) to
   `high-performance`.
6. **Heat**: a GPU at its thermal limit takes no new `high-performance`
   session while the other has headroom.

### 3.2 The rule

- Exactly one proven GPU: it, as today.
- Two proven GPUs, and the app's display is on GPU D:
  - `high-performance` (or Game Mode): the faster GPU.
  - Otherwise D, unless D is the dGPU, D is not scanning out anything else,
    and the posture is `powersave` or the machine is on battery: then the
    iGPU, with the frames copied to D.
- No proven GPU: the CPU executor, with the reason in the broker's
  `drawing` file, as today.

The broker writes each placement and its reason to its log and its
`drawing` file, so a person can see why an app drew where it did.

### 3.3 Letting a GPU sleep: moving what is left

A placement made while the dGPU was awake anyway (a game was running, so a
browser opened then was put beside it) goes stale when that work ends: the
dGPU then stays awake for the browser alone. So the broker looks again
whenever a session closes or the posture or power source changes:

- If a GPU holds only relocatable sessions, no scanout, and §3.2 would now
  place each of them elsewhere, the broker moves them (§6.3), one at a time,
  and the GPU may then sleep.
- Hysteresis: the GPU must have been in that state for a while (proposed
  30 s) before anything moves, and a session moved once is not moved again
  for a few minutes, so a game that starts and stops does not bounce the
  browser between GPUs.
- The slow part of a move (recompiling the session's pipelines for the
  other GPU, creating its objects there, copying its textures) runs while
  the session keeps drawing; only the switch, which copies what changed
  since, happens between two of its frames (§6.3), and a switch that would
  hold a frame past one refresh is put off.
- Moves go the other way only for a reason in §3.1 (the posture went to
  `performance`, the window moved to the dGPU's display), never to fill a
  GPU that is awake anyway.
- The broker logs each move with its reason and its pause, and the move
  policy is on only after the saving has been measured on the machine
  (§5 item 3); before that it moves only on a reservation.

## 4. Showing a frame drawn on the other GPU

Today the two GPUs cannot share a buffer: `BO_IMPORT_SHARE` refuses a share
fd from another device (`EXDEV`). The copy needs memory both can reach:

- The rendering GPU draws, or copies its frame, into system memory (an
  exportable BO; on the iGPU that is the memory it draws in, and the direct
  map of [atrium-gpu-bo-export.md](atrium-gpu-bo-export.md) §3.2 already
  gives the CPU the same pages).
- The display GPU imports those pages through a new cross-device share
  (pages pinned in system memory, mapped into its GART, read-only) and
  copies them into its VRAM scanout buffer with its copy engine (SDMA), or
  scans out of them directly where the display engine can read system memory.
- Synchronisation is a syncobj each side waits on, exported as a fence fd.
- Everything stays inside Fresco: `frescod` owns the copy, because it owns
  the scanout ([atrium-display-architecture.md](atrium-display-architecture.md)).
  The app sees no second GPU.

## 5. What this needs before it is built

1. The R9700's isolation proof and reset accounting on our own driver (the
   reason it is not in `PROVEN_GPUS`).
2. A cross-device system-memory share in the GPU ABI (§4), with the same
   lifetime rules as map fds (no pages held past the owner, mapping only in
   the owner's jail).
3. dGPU runtime sleep (BACO / runtime D3 on RDNA4) and a reading of the
   power it saves; without the saving this spec has no point. The iGPU's
   rails are shared with the CPU, so the saving is measured at the wall or
   from the dGPU's SMU.
4. A per-window output query from `forum-wm` to the broker.
5. For §6: the reserve/release control socket, the drain states in the
   broker, executor replay of a session's object graph on another GPU, a
   pager page swap for direct mappings, and a test that drains a GPU with a
   relocatable session drawing and a non-relocatable one open, then hands it
   to vfio and back with no reset and no lost frame beyond the pause.

## 6. Explicit control: reserving a GPU

A person can take a GPU away from the desktop on purpose and give it back,
for example to pass it through to a VM by VFIO (as girivs-ubuntu does with
the iGPU today), to update its firmware, or to run a benchmark on it alone.
This is the one case where the OS moves running sessions from one GPU to
another while they run.

### 6.1 The controls

- `atrium gpu reserve <gpu> [--for <reason>]` and `atrium gpu release
  <gpu>`, and the same in Curia's settings. Only the person at the seat (or
  root) may reserve; the call goes to the broker through a control socket
  that no app jail can reach.
- `atrium gpu status` lists each GPU's state (`in use`, `draining`,
  `reserved`, `free`), its sessions by app, and for a draining GPU what each
  remaining session is waiting on.
- A reservation is kept across reboots until released, so a GPU marked for
  passthrough never comes up on the desktop first. At boot such a GPU's
  driver does not attach, and it is handed to `vfio`/`ppt` at once.

### 6.2 Draining a GPU

A reservation drains the GPU before anything detaches it:

1. The broker places no new session on it (§3 treats it as absent).
2. Each running session on it is moved or waited for (§6.3). The display
   moves first: if the GPU scans out a connector, Fresco moves its scanout
   to the other GPU's output, or, when that connector is the only display,
   the reservation is refused with that reason.
3. When it holds no session, no scanout, no pending work and no exported
   buffer, the driver detaches it cleanly: the queues are unmapped, the
   firmware is told (PSP rings destroyed, SMU mode-2 reset on AMD, as the
   rdna2 module's detach does today), and only then is the PCI function
   handed to `vfio`/`ppt`.
4. The reservation reports `reserved` and the VM may start.

Nothing in this path resets a GPU under a running session or yanks a
function that still has work on it. If a step fails (a session will not
move, the detach reports an error), the GPU stays `draining` and the
person sees why; the drain can be cancelled, which puts the GPU back in
service with the sessions it still holds.

`release` runs the other way: the VM must have stopped and given the
function back; the driver attaches, the GPU passes its own isolation checks
again (the same probe the broker runs at start), and the broker may place
new sessions on it. Sessions are not moved back on their own.

### 6.3 Moving a running session

A session can move while it runs because the app never touches the GPU:
every object it has is an id in its executor, which holds the whole object
graph and how it was made. Moving is the executor replaying that graph on
the other GPU:

The move has two phases, so that the slow work happens while the app keeps
drawing on the old GPU and only a short switch happens between frames:

1. **Prepare, while the app runs on the old GPU.**
   - Recompile every pipeline from the SPIR-V the executor kept, for the
     target's ISA. This is the slow part (tens of milliseconds to seconds
     for a game-sized set) and the app never waits for it. A pipeline the
     app creates during the prepare is compiled for both GPUs.
     Compiling is CPU work in the executor (SPIR-V to the target's ISA);
     the target GPU takes no part, so it can run on spare cores at any
     time. Compiled pipelines are cached on disk keyed by GPU model, so a
     session that has run on both GPUs before compiles nothing; and a
     relocatable session may compile every pipeline for both GPUs when it
     creates it (`gpu.precompile = "all"`), at a cost in CPU time only.
     By default, on a machine with two proven GPUs, the executor of a
     relocatable session compiles each pipeline for the other GPU in the
     background after the app's own compile returns: on a low-priority
     thread (Laminar's background class), never on battery or under
     `powersave`, and into the same cache. By the time a move is wanted the
     cache usually holds everything, and the prepare only fills the gaps.
   - On a minted descriptor for the target, create the same memory,
     buffers, images, views and samplers under the same ids. Buffer device
     addresses and acceleration structures keep their addresses: the
     executor allocates them at the same VAs in the new VM (it owns the
     address space layout), or the session is not movable.
   - Copy the contents of everything the GPU has not written since a mark
     (textures, static vertex and index buffers: most of a session's
     bytes), and from then on track which objects the old GPU or the host
     writes (the executor already knows which images and buffers each
     submission writes, and keeps dirty marks for host-visible memory).
2. **Switch, between two frames.** The executor holds the client's next
   submission (bounded), waits for the fences in flight, copies only what
   was written since the mark (render targets, dynamic buffers, mapped
   memory), carries timeline and fence values over, and runs the held
   submission on the new GPU. Shared surfaces (the app's window buffers in
   Fresco) are exported again and Fresco swaps its imports at the same
   frame boundary. Direct mappings (map fds) are the one thing the app
   holds itself: the old pages are copied to the new BO and the kernel
   swaps the pager's pages under the app's mapping while the switch holds
   the session, or the session is not movable.
3. **Free** the old GPU's objects once the new ones have run a frame. Until
   then the move can roll back: a failed switch resumes on the old GPU.

The switch costs the copy of what changed since the mark, usually the
frame's render targets: about 8 MB for a 1080p RGBA8 target, under a
millisecond on a copy engine. If the dirty set is too large to copy within
one refresh, the switch is put off (§3.3) rather than stalling a frame.

The app sees at most one late frame. A session is movable only if:

- its manifest says `gpu.relocatable = true` (the compositor, browser
  engines and ordinary apps; not a game unless it opts in),
- every feature, format and limit it was promised at `vkCreateDevice` holds
  on the target. Relocatable sessions are offered only the features both
  GPUs have, so this always holds for them;
- everything it holds fits the target's memory.

A session that is not movable (a game on the dGPU) is waited for: the
drain reports "waiting for <app> to end" and proceeds when its session
closes. The OS never kills it or loses its device to free the GPU; the
person may quit the app themselves. A reservation may carry a deadline
after which the person is asked again, never one after which the app is
stopped.

### 6.4 The CPU executor as a bridge

The CPU executor is a third place a session can run, and every move in
§6.3 works to and from it the same way. It can hide the waits a GPU makes:

- **A launch while the GPU sleeps.** A relocatable session placed on a
  sleeping GPU starts on the CPU executor at once, while the GPU wakes
  (tens to hundreds of milliseconds); the broker moves it to the GPU when
  the GPU is up and the session's pipelines are compiled for it. The person
  sees the app at once rather than after the wake.
- **A move that would otherwise be put off** (the dirty set too large, a
  pipeline still compiling) can switch to the CPU executor first and on to
  the target later.
- **A shorter sleep timer.** If wakes are hidden this way, the deep-sleep
  delay can be shorter, which is where the energy is.

Limits:

- Only for light sessions: desktop-sized frames of UI, a browser page,
  video. The broker measures each session's GPU time per frame and uses
  the bridge only when the CPU executor would hold the frame rate; a
  game never bridges.
- A session that may bridge is offered only the features the CPU executor
  has as well (the feature set of a relocatable session is already the
  intersection of where it may run).
- The CPU executor must give the same picture the GPU would, within
  Vulkan's precision rules; output that differs visibly when it switches
  is a bug in one of them, found by the same comparison the conformance
  sweeps run.
- It costs CPU time and energy while it bridges; the broker logs every
  bridge and its length, and the bridge is off until a measurement shows
  that the wake it hides is worth that.

### 6.5 Fresco apps

An app that draws through Fresco (Pergola, the retained-mode scenegraph
served by `frescod`) holds no GPU object at all: it sends a content-addressed
scene, and `frescod` owns every buffer, texture and pipeline it renders
with. So a Fresco app is always relocatable and needs no manifest opt-in:

- `frescod` places its own rendering by the same rule (§3.2); the scene is
  the whole state, so a move is `frescod` building the next frame from it on
  the other GPU (or on its CPU renderer) and dropping the old GPU's caches,
  with no copy of an app's memory and no fence to carry over.
- Its texture and glyph caches are rebuilt from the scene's content hashes
  on the new GPU during the prepare (§6.3), while the old GPU keeps drawing;
  the switch is a frame boundary.
- Its pipelines are a fixed set that ships with the OS, so Opifex compiles
  them for every proven GPU at install (§7) and a move never waits on a
  compile.
- An app's own GPU work inside Fresco (a custom compute or shader node) is a
  Vulkan session of its own and follows §6.3.

## 7. Compiling at install time

Shaders are compiled for a GPU model by a compiler version; neither changes
often on one machine, and Atrium ships the compiler with the OS. So Opifex
compiles an app's pipelines before it first runs, the way Android compiles
an app at install:

- **When:** an app is installed or updated, the OS's shader compiler
  changes, or a GPU model appears that the machine has not had before.
- **What:** every shader the bundle holds, for each proven GPU model on
  the machine, not only those on a list. A pipeline is shaders plus state
  (vertex layout, attachment formats, blend, sample count, specialisation
  constants), and the combinations cannot be read from the bundle, so the
  compile is split the way RADV's fast-linked pipelines are: each shader
  is compiled once to its full ISA with the state left open, and the
  state-dependent parts are small prologs and epilogs (vertex fetch,
  colour export) that the executor builds and links in microseconds when
  the pipeline is made. So every shader is ready ahead; the list (the
  pipeline states the app uses, shipped in the bundle or recorded by
  earlier runs, as Steam's Fossilize caches are) adds fully optimised
  whole-pipeline compiles for the states it names, which replace the
  linked ones as they finish.
- **Shaders not in the bundle.** Shaders a game builds at run time (a
  translation layer turning another API's shaders into SPIR-V, generated
  permutations, shaders packed in the game's own archives) cannot be found
  ahead; they compile on first use and are recorded for the next run.
- **Where it goes:** the same on-disk cache the executor uses (§6.3), keyed
  by GPU model, compiler version and pipeline.
- **Who can write it.** The cache holds machine code the GPU runs, so the
  app must never be able to write it: an app that could would plant its own
  ISA and have its executor load it as if our compiler had made it. The
  cache is a directory portcullisd makes for the app in the app's key group
  (as for any service's per-app data), owned by the executor's uid, mode
  0700, and not mounted into the app's jail at all. Only the app's executor
  and Opifex's compile jail write it; removing the app removes it. An entry
  names the hash of the SPIR-V and pipeline state it was compiled from and
  the compiler version; the executor loads an entry only under the key it
  computed itself from what the app sent, and refuses one whose header does
  not match its key.
- **Never shared between apps.** Each app has its own cache, even for the
  same shader, so one app can never fill an entry another app loads. (A
  shared, system-compiled cache for system components would be written
  only by Opifex and read-only to every executor; not proposed now.)
- **How:** in the background, on Laminar's background class, never on
  battery or under `powersave`; the app's first run does not wait for it.

**A new GPU.** When the broker sees a GPU model that is not in the cache
(the card was swapped, or a second one added), it tells Opifex, which
starts the same background compile for every installed app for that model.
Until it reaches an app, that app compiles on first use as it does today,
and fills the cache as it goes; nothing is wrong, only slower for that run.
The old model's entries stay until the cache needs room, so putting the old
card back costs nothing.

**Shown, never silent.** A person should see "compiling shaders", not a
game that stutters for no reason:

- At launch, if Opifex has not finished an app's compile for the GPU the
  broker placed it on, Forum shows a launch sheet over the app's window:
  "Preparing shaders for <GPU>", a progress bar (the bundle's shaders
  done of all of them, then the listed pipelines), and
  two choices, **Wait** (the default) and **Play now**, which says it may
  stutter until done.
- Once the person is waiting, that app's compile jumps the queue and runs
  in the foreground class on every free core, on battery too: the person
  asked for it.
- Play now, or a pipeline nobody knew of (an app with no list, a new level),
  compiles on first use; the executor counts those and Forum's status bar
  shows a small "compiling shaders" item while any are running, so a
  hitch has a visible cause. Each one is added to the app's recorded list,
  so the next run's launch sheet covers it.
- Opifex's background compiles show in its own status item (apps and
  pipelines left), and the person can pause them.

**A shader-compiler change** (an OS update with better optimisation) makes
every cached entry stale. The executor never runs a stale entry: the key
includes the compiler version. Opifex recompiles in the background; until
an app's turn, its first run compiles as today.

## 8. Open questions

- The hysteresis times in §3.3, and whether a person may pin an app to a
  GPU so it never moves.
- How long a quiesce may take before the drain reports a session as stuck,
  and whether a stuck move rolls back (the old objects are freed only after
  the new ones run, so it can).
- Video decode: the decoder on the GPU that drives the display avoids the
  copy; a video app's hint might name the decoder rather than power.
- A person's override, per app, in Curia's settings, as on Windows.
