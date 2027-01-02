# Ludus: Atrium's native game engine

Status: **accepted 2026-12-23** (Shankar accepted D1 to D7 as recommended, then D8 as two
stages, §11). M0 has started (§9). The direction in §0 is Shankar's.
Owner: the "Design a native Atrium game engine" thread (spec and engine), the Fresco thread
(`fresco-3d`, the compositor), the GPU thread (driver, compiler, Vulkan ICD).

*Ludus* is Latin for a game, and for the school where one trains. Names: `ludus` (the engine runtime a game links),
`ludus-scene` (the scene API client, Rust and C ABI), `ludus-cook` (the asset cooker run by
`cargo atrium`). The renderer keeps its accepted name, `fresco-3d`.

## 0. What is decided

All four are Shankar's, 2026-12-23, in the thread.

1. **Two roads for games.** Atrium builds its own engine, which "does things the native
   way". Existing engines (Godot, Unreal, anything with its own renderer) run their own
   Vulkan code and arrive at the compositor as a texture.
2. **Assembly is acceptable** "if the assembly fits well within the atrium framework":
   the engine may be put together from existing permissive Rust parts instead of written
   from scratch. §7 is the fit test.
3. **The game-facing API is our own**, a retained scene API. Games do not program Vulkan.
4. **Three layers** (§3): the scene API the game sees, a GPU-driven renderer inside the
   worker, and a small internal device interface under the worker with a Vulkan backend
   first and a direct backend only if a measurement asks for one.

## 1. Scope

In scope: a runtime for native 3D (and 2.5D) games, its scene API, the real-time renderer
in `fresco-3d`, asset cooking, and how the runtime uses Atrium's services.

Not in scope:

- **Matching another engine's look.** Ludus has one look, defined by its own reference
  renderer. Games authored for Godot's Forward+ or for Unreal use the texture road.
- **An editor, for now.** Blender and glTF are the authoring tools at the start. An editor
  hosted in Artifex comes after a game runs (§9, M6).
- **A scripting language, for now.** Game code is Rust (C through the C ABI).
- **A general GPU API for games.** A game that needs its own shaders outside the validated
  stages of §5.4 uses the texture road for that view.

## 2. The roads a game can take

| Road | Who renders | What the system knows | For |
|---|---|---|---|
| **Native (Ludus)** | `fresco-3d`, the system's renderer, in a worker jail per game | The whole scene: objects, materials, lights, cameras, motion | Games built for Atrium |
| **Texture (own Vulkan)** | The game's engine, through the Atrium Vulkan ICD and the F6 broker path, in its own GPU address space | A finished image and its fence | Godot, Unreal, custom engines ([Vulkan delivery plan](atrium-vulkan-delivery-plan.md), [F6](gpu-app-path-f6.md)) |
| **Foreign binaries** | As the texture road, under Peregrinus | A finished image | Existing Windows and Linux titles ([peregrinus.md](peregrinus.md)) |

A game may mix roads per view: its own Vulkan for the 3D view and Pergola for the HUD, or
a Ludus scene with one texture-road video surface. [Game Mode](game-mode.md) applies to
every road.

## 3. Architecture

```
 game jail (the title's signed bundle, its persona's overlay)
 ┌────────────────────────────────────────────────────────────┐
 │ game code (Rust)                                           │
 │ ludus runtime: entities, transforms, animation, physics    │
 │ ludus-scene: the scene API client          Pergola: HUD    │
 └───────┬───────────────────────────────────────┬────────────┘
         │ scene edits (Aqueduct, private)       │ 2D scene (Fresco)
 ┌───────▼──────────────────────┐        ┌───────▼────────────┐
 │ fresco-3d worker jail        │ fenced │ frescod compositor │
 │ layer 2: GPU-driven renderer ├────────► places the viewport│
 │ layer 3: device interface    │ image  │ among 2D nodes     │
 └───────┬──────────────────────┘        └────────────────────┘
         │ Vulkan backend → Atrium ICD → jailed executor → F6
 ┌───────▼──────────────────────┐
 │ GPU broker (frescod's device service): writes every packet │
 └──────────────────────────────┘
```

What already exists and is kept: the worker jail per owner and generation, the private
Aqueduct channel, staged SET/CLEAR with an expected-version commit, refusal that keeps the
last image, the owner-bound viewport, extension bundles and their activation policy, and
the R9700 runs of two isolated workers
([rendering stack](fresco-rendering-stack.md#retained-physical-scenes)).

The other services a game uses, none of them new:

| Need | Atrium service | Note |
|---|---|---|
| Window, HUD, menus | Pergola and Fresco | The 3D viewport is one node in the game's 2D tree |
| Keyboard, mouse, gamepad | Fresco events from Tactus, `pergola-gamepad` | Pointer capture is the `input.pointer_lock` capability ([fresco-capabilities.md](fresco-capabilities.md)) |
| Sound | Lyra through a Choragus grant | The runtime mixes game voices into its streams; spatial audio is Lyra's ([lyra-spatial.md](lyra-spatial.md)) |
| Saves and settings | The game's app overlay in the persona's key group | AGENTS.md at-rest rule |
| Assets | The signed bundle, read-only, by content hash | §4.4 |
| Multiplayer | The game's vnet profile from its manifest | Offline play needs no network grant |
| Scheduling | Moderamen's focus lease | [game-mode.md](game-mode.md) |

## 4. Layer 1: the scene API

### 4.1 Rules

- **Retained.** The game creates objects once and edits them. There is no per-frame draw
  list and no frame the game must submit.
- **Declarative.** The game says what is there (geometry in metres, materials by physical
  parameters, lights by emitted power, a camera). The system chooses how to draw it.
- **Transactional.** Edits are staged and committed against an expected scene version, as
  today. A refused commit changes nothing and names the reason.
- **No GPU objects.** No handles, buffers, shaders or command lists cross this API.
- **Hostile-client safe.** Every count, size and float is bounded before it is buffered.
  Limits are negotiated per connection, never compiled-in constants.
- **Engine-neutral.** Nothing in the records is specific to Ludus. The Godot fixture stays
  as a second producer to keep that true (§8).

### 4.2 Objects

| Object | Carries | State today |
|---|---|---|
| Mesh asset | Positions, normals, tangents, UVs, colours, indices; submeshes; bounds | Positions and one-byte indices only |
| Texture asset | 2D, cube; format, mips, colour space | Missing |
| Material | The glTF metallic-roughness model: base colour, metallic, roughness, normal, occlusion, emission, alpha mode, double-sided | One diffuse colour |
| Instance | Mesh, material per submesh, world transform, visibility and shadow flags | Built (`INSTANCE` 0x100d), one material |
| Instance batch | One mesh, many transforms and tints | Missing |
| Light | Directional, point, spot; colour, power, range, cone, shadow flag | Missing |
| Environment | Sky radiance (uniform, then an image), ambient, fog | Uniform only |
| Camera | Pose, perspective or orthographic, near and far, exposure | Image plane only; no orthographic, no clip planes |
| Skin and pose | Joints, weights, inverse binds; a pose palette per instance | Missing |
| View | A camera, an extent, a quality request, a target viewport | One fixed 80×60 view |

Conventions, proposed (D3): right-handed, Y up, camera looks down −Z, metres, linear
colour, radiometric light units. These match glTF, so a cooked asset needs no conversion.

### 4.3 Time and frames

Today a commit runs a full render and the reply waits for it. That couples the game loop to
the renderer and is the first thing to change.

- **A commit acknowledges acceptance**, with the new scene version, as soon as the edits
  are validated. It does not wait for pixels.
- **The worker presents on the compositor's clock.** Each presented frame names the scene
  version it shows. The game can ask for a frame-presented event to pace itself.
- **Motion is data.** A transform edit may carry the time it is valid for. The worker keeps
  the previous and current pose, interpolates to the presentation time, and derives motion
  vectors. This is what lets the system own frame generation and reprojection later.
- **A late worker shows its last complete frame.** A late game shows its last accepted
  scene. Neither blocks the desktop.

### 4.4 Assets by content hash

A game's bulk data never needs to pass through the game process.

- `ludus-cook` runs at build time (`cargo atrium bundle`). It reads glTF and images on the
  developer's machine and writes cooked, bounds-checked blobs named by their hash, plus an
  index. Shaders for the system's materials are compiled then too.
- At launch the worker receives a read-only descriptor to the title's cooked assets from
  the verified bundle, the same way it receives extension artifacts today. The game names
  an asset by hash; the worker loads it. Tessera stores identical blobs once across titles.
- **The runtime never parses an authoring format.** glTF, PNG and the like are parsed only
  by the cooker, or, for a game that loads user content, by a jailed decoder worker
  (`atrium-assets`' image decoder, `atrium-worker`). The cooked format has one profile: the
  hostile one, validated again by the worker.
- Geometry a game generates at run time goes over the scene channel in bounded chunks,
  charged to the game's grant.

### 4.5 The surface

`ludus-scene` is a Rust crate with a C ABI header beside it, as the language policy asks.
It hides the wire: it allocates ids, coalesces edits, tracks acknowledged state, and
replays the scene into a new worker generation after a restart. A game that wants no engine
can use `ludus-scene` alone.

## 5. Layer 2: the renderer in the worker

### 5.1 GPU-driven

The scene lives in persistent GPU buffers: an instance table, a material table, geometry
pools, light lists, and acceleration data. An accepted edit patches the affected rows. A
frame is a fixed, small set of passes over those buffers, the same number of passes for ten
objects or ten thousand. Culling, level of detail and draw selection run on the GPU.

This is where a scene graph and a GPU fit well, and it is the shape Fresco's 2D renderer
already has (compute kernels over scene buffers).

### 5.2 Two integrators, one scene

| | Real-time | Reference |
|---|---|---|
| Purpose | Play | Correctness oracle, stills, photo mode |
| Method | Rasterised visibility, clustered lights, shadow maps, image-based ambient; ray-traced shadows and reflections where the device has ray tracing | The existing path tracer, with an acceleration structure |
| Budget | A frame time set by the display and Game Mode | Unbounded |

The existing path tracer becomes the reference. The acceptance rule for the real-time
renderer is stated against it: for scenes inside the real-time renderer's declared model,
the two images agree within a published tolerance, and a feature outside the model is
refused by name, never drawn wrongly in silence.

D6 asks which real-time technique comes first.

### 5.3 Quality is the system's

A view asks for a quality level and an extent; the worker may grant less. Resolution
scaling, anti-aliasing, upscaling, frame generation, HDR output, VRR and power posture are
policies of the worker, the compositor and Moderamen, the same for every Ludus game, with
one place in Curia to set them.

### 5.4 Shaders

- **System materials** cover §4.2's material model and are compiled at build time.
- **A game's own look** (a toon ramp, a water surface, a post effect) is an extension
  bundle: declared stages with typed inputs, validated SPIR-V, bounded work, activated
  under the accepted policy
  ([which games may activate an extension](fresco-rendering-stack.md#which-games-may-activate-an-extension)).
  It runs in the game's own GPU context, so a hostile shader can cost only that game.
- Anything wider is the texture road.

### 5.5 A scene kernel in short passes, not a resident program

Shankar asked (2026-12-23) whether a persistent program could live on the GPU as an
asynchronous scheduler, "an OS of sorts", facing the scene graph. The substance of that is
adopted now; the resident form is stage 2, once the driver can put it to sleep.

**Adopted.** The GPU owns the scene's per-frame bookkeeping. The worker appends accepted
edits to an **edit ring** in GPU memory at any time. Once per presented frame a **scene
kernel** (a few compute passes) drains the ring into the scene tables, composes transform
hierarchies, samples animation and skins, culls, picks levels of detail, and writes the
draw lists and counts the render passes consume through indirect draws. The host sends
edits and a clock tick; it does not walk the scene. This is the same decision Fresco 2D
took from measurement ([§3.6](fresco-rendering-stack.md#36-where-scenegraph-traversal-runs):
GPU-side traversal tied host traversal on frame time with far less host CPU and bus
traffic, on an Apple M4 under Metal; it has not been re-measured on RDNA4).

**Not the starting point: a program that never returns.** On RDNA4 with our driver as it is today:

| Concern | A resident kernel | Short passes per frame |
|---|---|---|
| Waiting for work | A shader cannot sleep or take an interrupt, so it must spin reading memory | Nothing runs between frames |
| Idle power | Compute units stay busy, so the card cannot gate clocks or power | The card idles; Moderamen's posture rules hold |
| Preemption | Needs compute wave save and restore (CWSR), which our driver has not wired on silicon ([game-mode.md §13](game-mode.md#remaining-integration--hardware-work-items)); without it the kernel holds its compute units until it yields by its own choice | Every pass boundary is a preemption point |
| Hang recovery | Indistinguishable from a hang: the watchdog stops any queue with no completion for `hang_ms` (5 s). Exempting it means trusting its code | The watchdog stays the defence; a hang costs that game alone |
| Isolation | One per game, each spinning, each in its own GPU address space; one shared between games would put them in one address space, which is ruled out | Unchanged: per-owner context, broker-written packets |
| Gain | Saves the per-frame dispatch cost, tens of microseconds by the earlier estimate | — |

The hardware's own form of "the GPU schedules its next work" is work graphs: shader threads
enqueue further compute and mesh work without a host round trip. AMD ships it for Direct3D
12 on this card family, and the Vulkan form (`VK_AMDX_shader_enqueue`) is a provisional,
AMD-only extension. On our stack it would be compiler and driver work of our own, so it is
a later tier, not a foundation.

#### Driver-assisted sleep (stage 2)

Shankar's follow-up (2026-12-23): we own the driver, so the driver can do the sleeping. That
is right, and it removes the first three rows of the table as objections. The shader still
cannot sleep, but it can ask to be put to sleep:

1. The kernel finds its edit ring empty and raises an interrupt from shader code
   (`s_sendmsg` with `MSG_INTERRUPT`, present in the RDNA instruction set; our compiler
   already emits other `s_sendmsg` forms). This is its yield call.
2. The driver's interrupt handler asks MES to suspend that queue. The CWSR trap handler
   saves the kernel's waves to the queue's save area. The compute units are free.
3. With no queue active the existing inactivity path lets the card enter GfxOff
   ([game-mode.md §6.4](game-mode.md#64-driver-internal-demand-adaptive-smu-clocks-fail-closed-no-coupled-loop)).
4. The worker appends an edit and rings a doorbell through the broker. The driver resumes
   the queue, the waves are restored, and the kernel continues where it stopped.

What it takes, in our own code:

| Piece | State today |
|---|---|
| CWSR armed on RDNA4: the trap-handler shader, its TBA/TMA wiring, the save area | Save-area allocation and MQD plumbing exist, compiled out under `ATRIUM_MES12_CWSR_HW` until the handler is imported. Linux carries an MIT-licensed gfx12 handler (`cwsr_trap_handler_gfx12.asm`, about 1,700 lines) to work from. Game Mode needs CWSR anyway (Gap 3) |
| Shader-raised interrupt routed to a per-queue yield | New: interrupt-handler source decode, a yield state per queue |
| A long-running queue class | New, already listed as a gap ([gpu-arbitration.md §4](gpu-arbitration.md)): exempt from the 5 s hang clock, lower priority, and it must yield or complete a heartbeat fence within a bound, or it is treated as hung |
| Wake through the broker | New F6 operation; the broker, not the game, rings the doorbell |
| Compiler: a yield intrinsic, loops that never exit | New; today's validation assumes bounded loops |
| gpusim: suspend, save and restore | New, so the path is tested before silicon |
| R9700 validation: save and restore under load, suspend refused, loss while suspended | New gates |

What stays a hardware or firmware limit:

- **MES is AMD's closed firmware and does the suspending.** We have already seen it refuse
  a suspend after a command-processor halt, where only a full reset recovered
  ([gpu-security-model.md](gpu-security-model.md)). A resident kernel's recovery rests on
  that path behaving.
- **Save and restore covers compute waves.** The resident part must be compute; raster
  passes stay ordinary bounded submissions.
- **GfxOff entry and exit times are the power firmware's.** A kernel that wakes every few
  milliseconds never lets the card gate, so the frame tick, not each edit, should be the
  usual wake.
- **A device-wide reset still interrupts every game.**

What residence adds over stage 1 is register and local state kept across idle, no dispatch
setup per wake, and a base for the kernel to schedule its own further work. The scene state
already lives in tables, so stage 1 loses nothing by returning.

#### The plan (D8)

- **Stage 1, now.** The scene kernel is an event-driven pass: it runs while the edit ring
  or the frame has work, within a bounded slice, and returns when idle. The broker
  dispatches it on the frame tick or the worker's doorbell. Sleeping is returning.
- **Stage 2, when CWSR is armed for Game Mode.** Build the yield interrupt, the
  long-running queue class and the broker wake, and run the same scene kernel resident on
  the R9700. Compare frame time, wake latency and idle power against stage 1, three runs
  per arm. Keep whichever wins; the edit ring and tables are shared, so the scene API and
  games do not change.
- **Later tier.** Work-graph style enqueue in our compiler and driver.

## 6. Layer 3: the device interface

Inside the worker, a small Rust trait is the only thing layer 2 calls: create and patch
buffers and images, build a pipeline from an admitted module, record a pass, submit, wait
on a fence, hand a completed image to the compositor.

- **Vulkan backend first.** It runs today on the R9700 through the Atrium ICD, and on any
  Linux or macOS development host, on the remote viewer, and on other GPUs later.
- **Direct backend next, as the primary one on Atrium.** The worker sends typed GPU
  operations to a separate executor jail that holds the GPU, with no Vulkan between. The
  reason is the architecture, not speed: it must match the reference and be no measurably
  slower. The plan and its bars are in
  [native-graphics-compute-stack.md](../design/native-graphics-compute-stack.md) (§6 Step
  1.3, §8 D1 and D8). The Vulkan backend then stays for development hosts and the software
  test gates. (This replaces the earlier rule, "only when Vulkan costs frame time or
  memory that matters".)

What layer 2 needs from the GPU stack, in the order it needs it: indexed draws with depth,
sampled textures, storage buffers in vertex and fragment stages, indirect draws, compute,
then ray queries. These line up with phase 4 of the
[Vulkan delivery plan](atrium-vulkan-delivery-plan.md), and Ludus becomes that plan's
first engine workload. One gate is shared: the native executor admits only a few exact
reviewed shaders today, so the SPIR-V → GIR → RDNA4 compiler has to accept general modules
before any real renderer runs on our driver.

## 7. The engine runtime, assembled

### 7.1 The fit test

A part may be used only if all of these hold:

1. Its licence and every dependency's pass `scripts/licence-audit.py`.
2. It builds for `aarch64-unknown-freebsd` and `x86_64-unknown-freebsd` with the pinned
   toolchain.
3. It needs no ambient authority: no window system, no GPU, no audio device, no files
   outside what the game's jail is given.
4. It parses no untrusted input in the game process (§4.4).
5. It does not bring a second way to do something an Atrium service already does.

### 7.2 Candidates

| Job | Candidate | Licence | Why |
|---|---|---|---|
| Entities and scheduling | `bevy_ecs` 0.20 (with `bevy_app`, `bevy_time`, `bevy_transform`) | MIT OR Apache-2.0 | Mature, documented, parallel; usable without Bevy's renderer or windowing |
| Math | `glam` | MIT OR Apache-2.0 | What the above already use |
| Physics | `rapier3d` 0.36 | Apache-2.0 | Pure Rust, deterministic option |
| Asset reading (cooker only) | `gltf` 1.4 | MIT OR Apache-2.0 | Build-time only, never in the runtime |
| Animation | Our own, small | — | Sample cooked clips into poses; blend |
| Rendering | `fresco-3d` through `ludus-scene` | ours | §4, §5 |
| Windowing, UI, input, audio, saves, network | Pergola, Fresco, Tactus, Lyra, the overlay, vnet | ours | Rule 5 |

Not used: Bevy's renderer, `wgpu`, `winit`, its asset server, audio and UI. Those are the
parts that would duplicate Atrium.

Evidence, 2026-12-23, in a cloud container: a scratch crate depending on the first four
rows resolved to 166 crate versions; `licence-audit.py` reported 0 failing and 0
unchecked; `cargo check -Zbuild-std` passed for both FreeBSD targets with the pinned
nightly. That is a type-check only. Nothing has run on a guest, and rules 3 to 5 are met
by leaving the listed parts out, which a build of the real runtime must confirm.

D2 asks whether to take `bevy_ecs` or the much smaller `hecs` (71 crate versions for the
same set with `hecs`, against 165).

### 7.3 What a game looks like

A game is a normal Atrium app: a signed bundle with an `atrium.toml`, `graphics =
"fresco-socket"` for its window, and a grant for a physical worker. `cargo atrium new
game` gives a template; `cargo atrium run` launches it as a dev app; `cargo atrium bundle`
cooks assets and signs. Game logic is systems over entities. A render-extract system turns
changed transforms, materials and visibility into scene edits, so the game never calls the
renderer directly.

## 8. What happens to the Godot work

- **Kept:** `fresco-3d`, its tests and gates, the extension bundle work, and the headless
  Godot fixture (`scripts/fresco-godot-host-check.sh`), which stays as a second producer
  proving the scene API is engine-neutral.
- **Retired (D4):** the Godot parity backlog (G01 to G39 as "match Godot",
  [fresco-3d-godot-features.md](fresco-3d-godot-features.md) and its coverage index), and
  the parts of the [Godot port](godot-pergola-port.md) that route Godot's drawing through
  Fresco (R03, P05, P06). Their feature lists remain useful as a checklist for §4.2.
- **Redirected:** a Godot port to Atrium becomes a texture-road port: Godot's own Vulkan
  renderer on the Atrium ICD, with an Atrium display, input and audio backend.

Review findings to fix on the way (2026-12-23): `fresco-3d/Cargo.lock` is stale on main,
so the Godot check's `--locked` build fails; the renderer tests every ray against every
triangle and renders once per commit, which is why the scene is capped at 128 triangles
and 80×60; mesh indices are one byte; the native executor admits only exact shader bytes.

## 9. Milestones

Each ends in a check script under `scripts/` that sources `scripts/lib/gate.sh`.

| | Deliverable | Gate |
|---|---|---|
| M0 | The scene contract grows up: wide indices, normals and UVs, negotiated extent and limits, commit separated from presentation, assets by hash from a descriptor | The existing two-owner gates still pass; a 100,000-triangle mesh loads; a commit returns before its frame; an over-grant asset is refused with the old frame kept |
| M1 | The real-time renderer on the Vulkan backend, on a development host: textured, lit, shadowed rigid scenes at 1280×720 | Agreement with the reference renderer within the published tolerance on a fixture set; three timed runs per scene; refusal by name for an unsupported feature |
| M2 | `ludus` runtime skeleton and `ludus-cook`: a glTF scene with physics, moving under input, on a development host | The cooked bundle loads with the authoring files absent; zero geometry bytes on a transform edit; the runtime links no parser of an authoring format |
| M3 | The same demo on an Atrium guest under Vaahana: signed bundle, game jail, worker jail, Pergola HUD over the viewport, gamepad, Lyra sound, a save | Jail and uid attestation for both jails; the save lands in the persona's key group; a second game is unaffected by killing the first |
| M4 | A first small playable game on the R9700 through our driver | Frame-time percentiles from at least three runs; Game Mode on; no GPU handle in the game jail |
| M5 | Characters and effects: skinning, animation blending, instance batches, particles, a validated custom stage | One fixture each, against the reference |
| M5.1 | Renderer breadth (§9.14): the glTF metallic-roughness material model, point and spot lights, shadows beyond the fitted map's distance | Each against the reference within the published tolerance; frame time on the iGPU beside M4's |
| M5.2 | Characters, second pass (§9.14): morph targets, inverse kinematics, ragdolls (design §9.43) | One fixture each; the yard's figure places its feet on the ramp |
| M6 | A level editor hosted in Artifex (§9.34, D15 to D18), in seven steps | A level made in it from pieces modelled in Blender is played, changed while it plays, saved, and cooks to the same bytes; each step has its own check (§9.34) |
| M7 | A small complete game (§9.47): Lamplighter, a walking figure on a made level, with sound, a clock and a goal | A test plays it from its first lantern to its gate with the player's own buttons; its level opens in the editor; it runs in its jail on a guest |
| M8 | Around the play (§9.49): a title page, a pause, volume and keys of the player's choosing, for any game | Tests drive the menu with keys, a pad and a mouse; choices are kept; in a guest Lamplighter is begun, paused and ended from its menu |
| M9 | More of Lamplighter: text and menus over the scene (§9.50), then levels one after another, changed while the game runs (§9.51) | In a guest the title page and the pause stand over the scene at its full size; a play goes from one level to the next in one window, without a black frame or a click |
| M10 | Easier level building (§9.52): new levels, pieces from the project's art, several things at once, a Run from the level shown | Tests build a level so and compare it with its cook; in a guest it is done by the pointer and the keys, saved, and Run |

M0 and M1 can start now on a development host. M4 waits on the compiler gate in §6.

### 9.1 As built: M0

In `fresco-3d`, on the private channel, class display. Checked by
`cd fresco-3d && cargo test --release` and `scripts/fresco-godot-host-check.sh`
(the older records are unchanged: the Godot fixture's frames are byte-identical).

- **Reference renderer.** `render.rs` traces through a bounding volume
  hierarchy (median split, four triangles a leaf) and returns the same hit as
  testing every triangle, ties to the lowest index. `frame_at(snapshot, width,
  height)` renders any extent up to 4096; `frame()` is the 80 by 60 case.
- **Limits, op 4.** Empty request; the reply is 28 bytes, little-endian:
  `u32` format (1), `u32` largest record, `u64` scene byte grant, `u32` node
  count, `u32` triangles across all geometry, `u32` largest view extent. A
  client sizes its uploads from this instead of from constants. The grant is
  the worker's `--scene-limit` (default 64 KiB, ceiling 256 MiB).
- **Geometry, node op 0x100e.** A SET declares `vertices: u32`, `triangles:
  u32` and `streams: u8` (bit 0 normals, bit 1 UVs) and is charged in full
  against the grant at that moment. The bytes follow in **data records, op 5**
  (one-way): `u32` node id, `u8` stream (0 positions, 1 triangles as three
  `u32`, 2 normals, 3 UVs), then whole elements, each stream in order. Data is
  taken only for a geometry declared in the open transaction; a committed
  geometry never changes. A value that is not finite or is past 1e6, an index
  at or past the vertex count, an undeclared stream, a partial element or more
  than was declared fails the transaction. A commit with a stream short is
  `invalid`; a declaration past the grant is `capacity`. Either way the last
  committed version and its image stay.
- A surface or an instance may name a geometry where it named a mesh. Normals
  and UVs are stored and not yet used by the reference renderer. A scene with
  geometry and an extension colour node is `unsupported` for now.

- **Accept, op 6, and the frame event, op 7.** An accept takes the commit's
  32-byte request, runs every check a commit runs, makes the staged edits the
  committed scene and replies with the new version as a `u64`, without
  drawing. The worker draws when the owner's socket has nothing to read, or
  as soon as the frame on show is two accepted versions behind, and always
  draws the newest version: versions between are never drawn. Each frame it
  publishes this way is announced by an unasked one-way record, op 7: `u64`
  version shown, `u64` count of such frames. A frame that cannot be drawn is
  skipped and the last one stays; the scene stays accepted. The waiting
  commit (op 0x31) is unchanged and the two may be mixed.

- **Assets by hash, node op 0x100f.** The worker may be started with a
  read-only descriptor of a directory (`--assets DIR` on a host) whose files
  are named by the lowercase hex SHA-256 of their bytes, Tessera's and
  Aqueduct's hash. A SET with a 32-byte hash opens that name under the
  descriptor (no symlinks), refuses a file longer than the grant, checks the
  hash, and validates the cooked geometry exactly as it validates records:
  8-byte magic `LUDUSGEO`, `u32` format (1), vertices, triangles, streams,
  then positions, triangles, normals and UVs with nothing after. It is charged
  like any geometry; two nodes naming one hash share one copy. No store is
  `unavailable`, as is a missing name; a mismatch or malformed file is
  `invalid`; one past the grant is `capacity`. `cook_geometry` writes the
  format (the start of `ludus-cook`).

**M0 gate:** `sh scripts/ludus-m0-check.sh` (6 checks; 7 with `GODOT` set, which
adds the older two-owner Godot check). Passed on a Linux x86_64 build host on
2026-12-23, Godot frames byte-identical to those from before M0.

What M0 leaves for M1, which replaces the diagnostic worker with the
long-lived one:

- The worker still captures every record, takes 4,096 records a connection
  and stops at 64 versions, so it cannot yet carry a game loop or a
  100,000-triangle upload over one connection. The library does both in its
  tests.
- The frame is still 80 by 60 on the wire. `frame_at` and the reported limit
  are ready; the extent itself belongs to the surface (§4.5) and arrives with
  the real-time renderer.
- The broker does not yet hand the worker an asset descriptor from the
  verified bundle; only the host flag does.
- Normals and UVs are carried and not yet shaded.

### 9.2 As built: M1

**Scene contract** (`fresco-3d`): a sun, node op 0x1010: a direction towards
the light (any length from a thousandth to a thousand, held at length one)
and the irradiance it delivers to a surface facing it. At most one a scene; a
second fails the commit. The reference path tracer adds it at every bounce
with an exact shadow ray; with no sun its frames are unchanged. A scene with
a sun and an extension colour node is `unsupported`.

Textures, materials and models:

- **Texture asset, node op 0x1011**: a cooked image by SHA-256 from the asset
  store, loaded, bounded and checked as a geometry asset is. The cooked form
  is 8-byte magic `LUDUSTEX`, `u32` format (1), width, height, texel format
  (1: four bytes a texel, sRGB-encoded red, green and blue, then alpha), then
  the texels, rows top to bottom, nothing after. Sides up to 4096.
  `cook_texture` writes it. Alpha is read by a finish whose alpha mode
  says so (§9.25) and by nothing else.
- **Material, node op 0x1012**: a base colour in zero to one and a texture
  node id, or zero for none.
- **Model, node op 0x1013**: a geometry node, a material node and a world
  transform. A textured material needs a geometry with UVs; a missing or
  wrong-kind node fails the commit.
- **The sampling rule**, which every renderer of the scene follows
  (`Texture::sample`): the image repeats, UV (0, 0) is the top left, texel
  centres sit at half-texel offsets, and the four nearest texels are decoded
  from sRGB and then blended by distance. There are no smaller levels yet, so
  a texture seen from far away aliases, identically in both renderers.

**Oracles** (`fresco-3d/src/render.rs`): `primary_at` gives what the ray
through each pixel centre sees, and how far away. `shaded_at` gives the
lighting a real-time renderer is held to: reflectance, textured where it
is, times the environment
with nothing in the way, plus the sun by the cosine over pi with its exact
shadow, flat-shaded from the triangle's own normal turned to the eye, no
bounced light. For one surface alone the path tracer and `shaded_at` agree.

**New crate `ludus-render`**, on a development host only:

- **Device interface** (`src/device.rs`): the trait of §6 as far as two
  passes need it. Buffers by id, pipelines from SPIR-V words, a square depth
  target for shadows, sRGB textures, a pass of indexed draws with up to 128
  bytes of constants and one texture each and up to 256 bytes for the pass,
  and readback. The renderer
  holds no GPU handle.
- **Vulkan backend** (`src/vulkan.rs`): Vulkan 1.0 core, no extensions,
  headless. The target is 32-bit float colour, a two-word integer visibility
  image and 32-bit float depth; an adapter without one of them, or that
  cannot sample depth, is refused by name. Scene depth is reversed (one at
  the near plane, zero at infinity), so there is no far plane. A draw is
  checked against the buffers and pipeline it names before anything is
  recorded, and a shadow target cannot be sampled before it is drawn.
- **Renderer** (`src/scene.rs`, `shaders/`): the sun's view of every
  placement fills a 4096-texel shadow map fitted to the scene's boxes; then
  each placement is one indexed draw from the eye, from both sides, with the
  image-plane camera folded into its constants. The fragment stage lights by
  the same rule as `shaded_at`, stepping 1.5 texels along the normal before
  the shadow lookup, and writes per pixel which placement is seen and how
  far away. A vertex is a position and a UV. A geometry or a texture is
  uploaded once and kept while the scene places it: a frame that only moves
  things uploads nothing.
- **Long-lived worker** (`src/worker.rs`, binary `ludus-worker`): one
  owner's private channel served for as long as the owner stays, with no
  count of records or versions and no capture; the grant alone bounds what it
  holds. It speaks the M0 records. Both forms of commit are accepted at once
  and never wait for pixels (the older one keeps its 16-byte reply); frames
  follow as frame events, the newest accepted version only, at most one
  version behind an owner that keeps sending. Op 8 reports frames presented,
  the last version shown and bytes sent to the device. An owner that stalls
  mid-record, or does not read, for ten seconds loses the connection; an idle
  one costs nothing. On a host the channel is the binary's standard input and
  `--dump-last` writes the final frame. Its protocol loop repeats the
  diagnostic worker's; that one goes when the guest gates move over (M3).
- **Checked by** `sh scripts/ludus-m1-check.sh` (9 checks; needs a Vulkan
  adapter and glslang on the host), at 1280 by 720 on three scenes (a small mesh over a wall, one
  sphere placed five times, 131,072 triangles), each with and without a sun,
  and on a textured wall and floor seen at a slant with a shadow across them.
  The worker is driven for 300 frames of twenty moving textured models:
  6,006 records and 300 versions over one connection, 300 frames presented,
  the geometry and texture sent to the device once, and the last frame
  within the lighting tolerance of the reference. The script prints three
  timed frames for each scene run with the adapter's name.

**Published tolerances**, and what llvmpipe (a software adapter) showed on
2026-12-23:

| | Tolerance | Seen |
|---|---|---|
| Visibility: pixels whose placement, or distance by more than a part in a thousand, differs from `primary_at` | 0.02% | 17, 2 and 5 of 921,600 |
| Lighting: pixels seeing the same placement whose colour differs from `shaded_at` by more than 2% of the brightest light | 0.5% | 9, 172 and 300 (at most 0.09%); textured scene 4 of 312,016 |

Both comparisons are shown to fail: a camera nudged by 0.02, a sun turned a
few degrees, a sun left out, a tinted texture and a texture turned upside
down are each caught. Unlit, untextured colour is bit-exact.

**M1 gate passed 2026-12-23** on a Linux x86_64 build host with llvmpipe, a
software adapter; it has not run on a hardware GPU. What M1 does not have,
for the milestones after it: smaller texture levels, normals in the vertex
format (so no smooth shading), the rest of the material model, bounced light
or ambient occlusion (the path tracer has both, so the full reference is
darker in corners than this renderer), more than one light, device-local
buffers with patching, presentation to the compositor (frames are read back),
the asset descriptor from the broker, and jails. Shaders are GLSL built by `shaders/build.sh`
(glslang); the `.spv` files are build outputs. No number from llvmpipe is a
product number.

### 9.3 As built: M2

Four crates, all on a development host. None of this has run on an Atrium
guest.

**`ludus-scene`**, layer 1 as a game links it. `Scene::connect` greets the
worker and reads its limits. A game names cooked assets by hash
(`geometry_asset`, `texture_asset`), makes materials and models, moves a
model with `place`, sets the camera, environment and sun, and calls `commit`,
which returns the new version as soon as the worker has checked the edits.
`stats` asks a long-lived worker for its counts. The API has no call that
sends geometry or texel bytes and no type that holds a GPU handle.
`ludus_scene::index` is the cooked scene index, format 1 (`LUDUSSCN`): asset
hashes, materials, and models with a name, a placement as translation,
rotation and scale, and an optional body (fixed or dynamic) with a box or
ball shape in mesh space; an optional camera and sun; the environment. It is
read as hostile: counts are bounded by the bytes that are left before
anything is allocated, every number is range-checked, and leftover bytes are
refused.

**`ludus-cook`**, the cooker (`ludus-cook SCENE.gltf|.glb OUT`). It reads
glTF 2.0 with the `gltf` crate and PNG and JPEG with `image`, and writes
`OUT/assets/<sha-256>` and `OUT/scene.ludus`. Buffers come from a file beside
the scene, a data URI or the binary part of a `.glb`; a path that leaves the
scene's directory is refused. The node tree is flattened to world placements,
and a placement that shears is refused. Identical geometry and images are
stored once. A directional light (`KHR_lights_punctual`) becomes the sun at
683 lumens a watt; the first perspective camera becomes the view. A body is
asked for in a node's extras, `{"ludus": {"body": "fixed" | "dynamic",
"shape": "box" | "ball"}}`, and its shape is fitted to the mesh's bounding
box by the cooker, so the game never needs the mesh. What the scene holds
that Ludus does not draw (metalness, emission, transparency, normal maps,
skins, animations, more lights) is named in the cook's report, one line each.
The same input cooks to the same bytes.

**`ludus`**, the runtime. `bevy_ecs`, `bevy_app`, `bevy_time` and
`bevy_transform` 0.20 with default features off, and `rapier3d` 0.36.
`Game::open` builds a level from an index: an entity for each model with its
`Transform`, name and body, and the same level described to the worker and
committed once. A frame is:

| Schedule | Set | What runs |
|---|---|---|
| `FixedUpdate`, 60 a second | `Simulate::Control` | the game's systems: read `Input`, push bodies |
| | `Simulate::Physics` | one physics step |
| | `Simulate::Settle` | each moving body's pose written to its `Transform` |
| `PostUpdate` | `Draw` | every placement and view that differs from what the worker has, then one commit |

A frame in which nothing moved sends nothing. `Clock::Stepped` runs exactly
one step a frame, so the same input gives the same game; `Clock::Wall` runs
the steps that are due. `Input` is a set of held `Button`s that whoever owns
the game's input sets between frames; on a development host that is a
script, and the Tactus adapter is M3's. `ludus::host::spawn_worker` stands in
for the system on a build host: it starts `ludus-worker` with the cooked
assets and hands back the game's end of the channel.

**`ludus-yard`**, the sample game: a ball the player pushes into two crates
on a textured slab, about a hundred lines over the runtime.

**M2 gate passed 2026-12-23**: `sh scripts/ludus-m2-check.sh`, 9 checks, on a
Linux x86_64 build host with llvmpipe.

- *The cooked bundle loads with the authoring files absent.* The yard is
  written as glTF (`ludus-cook/fixtures/make-yard.py`), cooked, and its
  glTF, buffer and PNG deleted before the game starts. The game reads
  `scene.ludus` alone; the worker loads the three blobs by hash. A blob with
  one bit changed, or missing, is refused.
- *Zero geometry bytes on a transform edit.* Over 300 frames the channel
  carried exactly 64 bytes a placement and 42 a commit and nothing else, and
  the worker's device held 40,516 bytes when the level opened and when it
  ended: two geometries and one texture, once. Naming the level's five
  models took 764 bytes.
- *The runtime links no parser of an authoring format.* `cargo tree` of
  `ludus-scene`, `ludus` and `ludus-yard` holds none of `gltf`, `gltf-json`,
  `serde_json`, `image`, `png`, `zune-jpeg`, `base64`; the same probe finds
  all seven in `ludus-cook`.
- *Physics, input and the picture.* A dropped ball follows the integrator's
  free fall to a centimetre and rests at its radius; a crate dropped on a
  crate rests on it. With nothing held the ball stays put; with right held
  for a second and a half it rolls into the crates and moves them, and the
  worker's last frame shows the ball where the game says it is in each run
  and not where the other run has it.

Fit test (§7.1) for the runtime as built: 196 crate versions in the game's
lockfile, `licence-audit.py` 0 failing over all five Ludus lockfiles (213
versions); `cargo check -Zbuild-std` of `ludus-yard` passes for
`aarch64-unknown-freebsd` and `x86_64-unknown-freebsd`. That is a type-check;
nothing has run on FreeBSD.

A frame is not owed for every commit: a worker that falls behind draws the
newest accepted version and may pass over the one before it, never more. An
earlier version of the M2 tests asserted a frame per commit and failed once
under load; they now assert that the last commit is shown.

For the system-started shape (M3), `ludus-worker --supervised stdout` waits
on a second socket for `START <token> <generation> <scene bytes>
<assets|none>`, takes the assets directory as a passed descriptor and answers
`READY <adapter>`; `ludus-yard --scene stdin` is handed its end of the scene
channel and starts nothing. Run with no arguments, as a signed bundle's entry
is, each takes that form. A host test plays the system.

What M2 does not have: animation, sound, saves, a HUD, real input devices
(all M3, through Atrium's services), trimesh or convex colliders, joints,
removal of a despawned entity's model from the scene, more than one level, and `cargo atrium` templates. Presentation is
still a frame read back in the worker.

### 9.4 On a hardware GPU

2026-12-24, girivs-ubuntu, AMD Radeon AI PRO R9700 through RADV (Mesa
26.2.4) on Linux, the M1 and M2 checks run once each from a scratch worktree
with `LUDUS_VK_DEVICE=R9700`: **both 9 of 9**. The comparison counts match
the software adapter's to within three pixels (visibility 17, 2 and 5 of
921,600; lighting 9, 171 and 298; textured 4). This is the Linux driver, not
Atrium's.

The first run took about 100 ms a frame whatever the scene. The backend took
the first host-visible memory type for its readback buffers, which on RADV is
uncached, and reading 22 MB a frame out of it was the whole cost. Host
buffers now prefer cached memory: 5 to 11 ms a frame for render plus readback
of colour and visibility at 1280×720, three frames a scene. Those are not
product numbers; a game's frame will not be read back at all.

RADV prints a warning into the test output, which the M2 script first
miscounted as four tests not run; it now accepts a result on a later line.

### 9.4a On Atrium's own driver, CPU backend

2026-12-24, a cloud container with no GPU: the renderer runs on
`atrium-vk-icd` with `aqueduct-gpu-host --backend tier2`, the CPU
rasterizer, and the M1 gate passes **9 of 9** there
(`sh scripts/ludus-cpu-driver-check.sh`; it builds the host,
driver and shader compiler, starts the host on a private socket and makes
that driver the only one the loader sees). The M2 gate (the runtime, the
yard game and its worker) passes there too, **15 of 15**; the script runs
both. The comparison counts are those
of llvmpipe and the R9700 to within a pixel or two: visibility 17, 2 and 5
of about 250,000 to 340,000 covered pixels (worst 0.0018%); lighting 9, 172
and 299 (worst 0.088%); textured 4. The worker carries 300 versions with
299 frames shown and no pixel seeing differently. Frames take 0.3 to 1.2 s
at 1280×720: a CPU rasterizer, not a product number.

The driver used to refuse the adapter ("32-bit float colour target"),
because the CPU backend's profile is not full graphics. What it took is in
[tier2-renderer.md](tier2-renderer.md) §7.2: 32-bit float and integer
colour targets with clears in their own format, depth-only passes (the
shadow map), sampled depth, and a fragment shader that reads a uniform
block beside its textures. That last one was a compiler ABI fault (the
block was read from the descriptor table's first bytes), fixed in all
three shader backends. This is the path the R9700 run will also take
through the driver; what differs there is the backend.

2026-12-25: run several at a time on one host, the renderer's tests broke
each other (a later shadow redraw 25,644 pixels off the reference, the host
saying `buffer id(icd-runtime, 0xb) not registered`). Every client numbers
its ids from 1, and the host's listener gave all sessions one backend keyed
by those ids, so one instance's teardown destroyed another's objects; the
devices of one instance also counted their pipeline ids from 1 each. The
host now builds a backend per session and the driver keeps one id sequence
per instance ([aqueduct-gpu.md](aqueduct-gpu.md) §6.2). The check runs
ludus-render's tests a sixth time, four at a time, on one host: all 14
pass, where the old host fails all six reference tests. 6 checks.

### 9.5 M3, first step: on a FreeBSD guest

2026-12-24, girivs-ubuntu, a disposable amd64 FreeBSD 16.0-CURRENT guest
under Vaahana (KVM): `ARCH=amd64 sh scripts/cloud-vm.sh test ludus`, which
runs `scripts/ludus-guest-vm.sh`, **8 of 8**. `ludus-worker` and `ludus-yard`
are cross-built on the host, staged with the cooked yard onto the guest's
disk (hash checked there), and the game is run twice, 300 frames each. The
results are those of the host runs to the fourth decimal: the ball rests at
y = 0.4999 and, pushed, at x = 2.1927; 80 and 179 commits, the last of each shown; the
device held 40,516 bytes at open and at the end.

What this is not yet. The game starts its own worker, unjailed, as root in
the guest. The worker's Vulkan is Mesa's software driver installed from
packages (`vulkan-loader`, `mesa-devel`), a development guest's convenience
that does not ship; the worker does not yet say which adapter it chose.
Atrium's own Vulkan driver refuses a depth attachment on its native graphics
path today, so the renderer cannot run on it until that grows. The base
guest image's root is too small for those packages; the check grows a
disposable clone first.

### 9.6 M3, second step: a game and its worker in separate jails

`ARCH=amd64 sh scripts/cloud-vm.sh test ludus-jails` runs the unjailed
check of §9.5 and then `scripts/ludus-jail-gate.sh` in the same disposable
guest (9 checks on the host, 11 in the guest). Run 2026-12-24 on
girivs-ubuntu at `56cf6db`, on a clone of a guest that has jaild,
atrium-volumes and the Portcullis stack: 9 ok, 0 failed, about 7 minutes.

What the gate does. It signs and installs three bundles with Opifex: the
worker (`org.atrium.ludus.worker`: the program, its shaders, and the
software Vulkan with what it loads) and two games built from the same
cooked yard (`org.atrium.ludus.yard-a`, `-b`: the program, `scene.ludus`,
`assets/`, an `autoplay` script). It authorises the worker in
`/etc/atrium/policy.toml` for the compositor's user, running as
`_fresco-render`. Then `ludus-gate-host` (crate `ludus-gate`), standing
where the system will, launches two workers and two games through
`portcullis exec --daemon`, each into a jail of its own:

| Program | Jail user | Memory ceiling | Given |
|---|---|---|---|
| `ludus-worker` (twice) | `_fresco-render`, 65011 | 2048 MiB | the scene channel, a control socket, then one game's installed `assets/` as a read-only directory descriptor |
| `yard` (twice) | the person's app user | 256 MiB | its end of the scene channel and nothing else |

A worker draws nothing until the supervisor's `START` names its token,
generation and scene budget and passes the descriptor; it answers with the
adapter it draws with. A game takes its bundle from its jail's root, holds
before its first frame until told to go, and never sees a worker's program,
shaders, or a Vulkan library.

What was checked: four distinct jail ids, each program alive as its
expected user under its RCTL memory ceiling; game A killed in mid-game
while game B plays; game B's result equal to the unjailed run (ball at
x 2.1927, y 0.4999; 179 commits, 179 shown; 40,516 device bytes at open
and at the end); worker A ending by itself when its owner is gone; all
four jails, their directories and mounts gone afterwards.

What this is not. The supervisor is a test harness run as root, not a
system service: the lasting home for "start a scene worker for this game
and hand each its end" is a generic primitive in the owning service, not
new code in portcullisd for one app. The worker draws with lavapipe
carried in its bundle (about 136 MiB, nearly all of it LLVM), a dev-guest
stand-in. The frame is still read back, not shown. The guest's kernel was
GENERIC, which has no sysfil, so the jails ran without the `app` system
call filter. The gate makes its own accounts, the person's policy
directory and the launch broker when a disposable guest lacks them.

### 9.7 M3, third step: the scene on screen in the game's window

`ARCH=amd64 sh scripts/cloud-vm.sh test ludus-show` adds a display to the
jail gate of §9.6 (10 checks on the host, 14 in the guest). Run 2026-12-24
on girivs-ubuntu at `1dbc75f`: 10 ok, 0 failed, about 9 minutes.

How a frame reaches the screen. No pixel passes through the game.

1. The game, in its jail with the signed capability
   `graphics = "fresco-socket"`, opens an ordinary window on the
   compositor, draws its own frame around an empty place, and reports the
   window's embed token (`ludus-yard/src/window.rs`).
2. The supervisor, standing where Limen does, asks the compositor for a
   connection that can only open windows waiting to be embedded, owned by
   the render user, and passes it to the worker (`START ... display WxH`,
   `SEND_DISPLAY`).
3. The worker opens its window there and reports that window's token
   (`EMBED`). It sends each finished frame as one sRGB texture, set once
   and then updated in place (`ludus_render::display`).
4. The supervisor binds the worker's window into the game's at the place
   the game left (a plain slot); the compositor answers with the two
   owners' uids, which must be the app user and the render user.

The compositor in the gate is frescod run headless by root, drawing the
desktop to a picture, with root allowed to bind slots
(`FRESCOD_SLOT_UIDS=0`): a stand-in for the seat's frescod and Limen.

What was checked, by `scripts/ludus-screen-verdict.py` on the kept
screens (1280 by 720): with both games held at frame 120 of the same play,
each game's window holds a bound scene, each scene has 496 colours, and
the two differ in 0 of 57,600 pixels; after game A is killed, all 57,600
pixels where its scene was have changed and one colour remains (the
desktop), only B's window still holds a scene, and B's scene has moved on
(775 pixels). The verdict script fails a made-up screen where the killed
game's scene stays.

What it costs and what is missing. A 320 by 180 frame is 230,400 bytes
copied to the compositor each frame; a full-size frame the compositor
reads from the device with no copy is M4's. The worker looks at the
compositor's events only when it presents, so a window closed under an
idle game is noticed at the next frame. frescod gives no answer at all to
an embed request from a uid that may not bind, and the caller sees only a
timeout: worth making loud.

**Keys and a heads-up line** (same gate, run 2026-12-24 at `e1258ec`:
10 ok on the host, 15 in the guest). In the display run no script presses
a button. The supervisor, as the seat's pointer and keyboard on the
headless compositor's input socket, clicks the second game's window and
holds the right arrow; the game reads keys from its own window each frame
(arrow keys, W A S D and space by HID usage, `ludus-yard/src/window.rs`)
and lets go when the supervisor does. The ball ended at x 2.1978, as it
does on a development host with the same key held over the same frames,
so the key reached the game and nothing else moved the ball. The game
also draws a line of its own above the scene, ordinary app drawing in its
own window ("Ludus yard   ball +0.0 m", rewritten only when it changes):
on the kept screens both games' lines match with both showing, and 159
pixels of the survivor's line were rewritten after the ball moved, to
"+2.2 m". With the copy to the compositor in the loop the worker showed
219 frames for 229 commits; the last commit was shown.

Still owed for M3 at this step: sound, a save, and the supervisor's job
moved into the system (done in §9.8). A save needs the last of these first: the gate starts a game on
Portcullis's one-shot lane, which has no lasting app data, and a game
started the ordinary way has nobody to hand it a scene channel yet. The
owning service is Limen, which already starts a provider for an app,
gives it an embed-only compositor connection and binds its window into
the app's; its web-island request already makes a private socket pair
between a parent and a fixed engine (limen.md §4). A `scene` role there,
which also passes the parent's installed `assets/` to the worker, is the
generic primitive; nothing for it belongs in portcullisd.

### 9.8 M3, fourth step: a game launched the ordinary way

The supervisor's job is in the system. Limen has a `scene` role
(limen.md §2.11): a fixed worker, `org.atrium.ludus.worker`, in a plain
slot, asked for with its own request.

- **The game** (`ludus::system::scene`) opens its window, connects to
  limend (its manifest names `embeds = ["scene"]`, which is what mounts
  limend's socket in its jail), and asks for a scene in that window.
  limend answers with the embed and then `SceneWire`, the game's end of a
  socket pair limend made and never reads.
- **limend** checks the manifest, starts the worker through portcullisd
  with its own channel as the worker's standard input and the other end
  of the pair as its standard output, hands the worker an embed-only
  compositor connection, and binds the worker's window into the game's
  when the worker says it is ready. The system rule is
  `[workers."org.atrium.ludus.worker"] callers = ["_limen"]`,
  `per_instance = true`: the worker runs as a user of the game instance it
  serves, one per person, worker and persona, never as a shared account.
- **On the private channel** the game writes one line, `SCENE <token>
  <generation> <scene bytes> <assets|none> <WIDTHxHEIGHT>`. With `assets`
  the worker answers `SEND_ASSETS` and the game passes its own cooked
  `assets/` directory as a descriptor: limend relays regular files only,
  and the directory needs no broker, since the worker opens blobs by hash
  beneath it and checks each. The worker answers `READY <adapter>`, and
  from then on the channel carries the scene contract. A game's scene
  limit is a request: the worker holds it to 256 MiB, and a frame to 4096
  a side.
- **The worker leaves** when the game quits, when limend says the embed
  is detached, or when limend is gone.

The same `ludus-worker` serves both lanes: the first line on its standard
output's socket is `START` from a supervisor or `SCENE` from a game. The
yard asks the system when it is started without a scene channel on its
standard input.

Checked on a build host by `a_game_gets_its_scene_from_limend_and_its_frames_reach_the_bound_window`
(`ludus/tests/game.rs`, in `sh scripts/ludus-m2-check.sh`, now 12 items): a
real limend in the test's process, a real `ludus-worker` process, and
stand-ins for the compositor and for portcullisd. It asserts the capped
limit, the geometry arriving from the passed directory, one bind of the
worker's window into the game's as a plain slot, every presented frame at
the worker's window, and the worker ending by itself after the game quits.
Limen's own tests cover the request (`a_scene_comes_with_a_private_channel_and_only_by_its_own_request`).

The game's dependency tree now holds the JSON reader inside the system's
client libraries (limend's launch and address wires). The M2 check names
exactly who uses it; no reader of an authoring format is linked.

On a guest the gate's last stage does the same with nothing standing in
(`VMDIR=<a guest with the jail stack> ARCH=amd64 sh scripts/cloud-vm.sh
test ludus-launch`): limend runs as `_limen`, a third signed game is
started with `portcullis launch`, and while it stands still the gate keeps
the screen and reads who runs where.

Passed on girivs-ubuntu, 2026-12-24, at `83660b2` (disposable amd64
FreeBSD 16.0-CURRENT guest, software Vulkan; evidence
`~/atrium-vm/evidence/ludus-2026-12-24/launch-2`): 11 host checks and 24
in the guest. The launched game ran as `atrium-app-50013` in its own jail,
the worker limend started for it as `atrium-app-50014` in another
(`app-org-atrium-ludus-worker--limen-<embed>`, memory ceiling 2 GiB), the
ball ended at x = 2.1927 with 179 commits and 179 shown, the kept screen
has the scene in the game's window (509 colours) under the game's own
line of text, and the second launch began with `restored ball 2.1927`.
Seen and not yet acted on: the launched game's own jail carried no memory
rule on this guest, where the one-shot lane's did (the guest's jaild
policy, not Ludus); and the game said `sound none`, as it has no `audio`
capability here.

The first run of this stage found a race in the older two-game stage of
the gate, not in the product: with no window manager the compositor sends
keys to the topmost window, the one opened last, and a click does not
change that, so which game got the key depended on which opened second.
The supervisor now starts the second game once the first has its window.

**A save.** `ludus::save::Saves` keeps small named files (1 MiB at most)
under `saves/` in the game's own home, which for a launched app is its
lasting data in the person's or persona's key group; a game started on the
one-shot lane has none and plays without. A save is written beside its
name, synced and moved over it, and carries its length and a checksum, so
a reader gets the last whole save or an error, never part of one. The yard
keeps one line, where the ball lay when the play ended, and the next play
puts the ball there at rest (`Game::place`); a save that is damaged or
says a place that is not finite and within a kilometre is said and not
used. Host-checked by the two `save` unit tests and
`the_next_play_starts_where_the_last_one_left_the_ball`; on the guest the
launch stage plays the game twice.

**Sound.** `ludus::sound::Mixer` mixes up to 16 mono clips into one
stream, called once a frame: each clip is read at the output's rate
between its two nearest samples, the sum is held to full scale, and
silence is written when nothing plays, so the stream does not run dry
while the game runs. A clip is decoded samples (`Clip::from_pcm`, refused
when empty, over a minute, or not finite) or a struck tone made in the
game. The output on Atrium is `sound::System`, a `game` stream at Choragus
through `lyra_protocol::client` (lyra-v1.md §5: the game writes a shared
ring and holds no device; its manifest needs `audio`); a game without the
capability or the service says so and plays without sound. The yard's one
sound is a knock when the ball's speed changes by more than a metre a
second in a step. Host-checked by three mixer tests and
`the_ball_landing_is_heard_and_nothing_is_heard_before_it`, which reads
what the game wrote: silence up to the step the ball lands in, then a
knock. On a guest, `test ludus-sound` boots with a sound device
(Vaahana's `--hda none`), runs lyrad as `_lyra` and choragusd as
`_choragus`, gives the launched game `audio`, and judges lyrad's own copy
of what it sent the device (`scripts/ludus-sound-verdict.py`): silence
before the game, then the knock's 180 Hz. The grant there is a file naming
the game's app, not the person's policy. First run, girivs-ubuntu
2026-12-24 at `120c3d0` (evidence
`~/atrium-vm/evidence/ludus-2026-12-24/sound-1`): choragusd knew the game
by its uid (`'org.atrium.ludus.yard-c' (user atriumdev, uid 50013)
connected`, `opened stream 1 (Game, 48000 Hz, 2 ch, "Ludus yard")`), the
game said `sound system` and `knocks 2`, and the device's copy was silent
for the 5 s before the game (peak 0) and then held the knock (peak 27859
of 32767; power at 180 Hz 330 times the most at 60, 500, 1000 and
3000 Hz): `sound ok`. That run's guest gate ended 25 ok, 1 failed: the
in-guest check of the game's own two lines named an awk variable `system`,
which FreeBSD's awk refuses; renamed since. The rerun at `e5f9a1f`
(`sound-2`) passed whole: 12 host checks and 26 in the guest, with the
same figures from the device's copy. Still owed: cooked sound clips: the cooker has no sound
format, so a title's recorded sounds are owed with the content pipeline.

### 9.9 M4, groundwork: what the driver path lacks, and frame times

Checked on 2026-12-24 on a development host with no GPU, so nothing here is
a run on the card.

- **The game's shaders compile for the R9700 with our compiler.** The three
  SPIR-V files went through the frontend (`native_subgroups`,
  `builtin_blocks`), GIR and `atrium-rdna4-compiler`, the vertex stages
  through `vertex_fetch::compile` with the renderer's own layout (position
  `R32G32B32_SFLOAT` at 0, uv `R32G32_SFLOAT` at 12, stride 20): `scene.vert`
  716 bytes of code, `scene.frag` 1924, `shadow.vert` 444.
- **The driver's full graphics profile lists every format the renderer
  asks an adapter for** (`R32G32B32A32_SFLOAT` and `R32G32_UINT` colour
  targets, `D32_SFLOAT` as attachment and sampled, filtered
  `R8G8B8A8_SRGB`). This is from reading the format table in
  `atrium-vk-icd`, not from a run.
- **The driver's CPU backend cannot stand in for the card.**
  `aqueduct-gpu-host --backend tier2` behind `atrium-vk-icd` is refused by
  the renderer at adapter choice ("32-bit float colour target"), because
  that backend does not report the full graphics profile. So the Vulkan
  calls the renderer makes have not been rehearsed against our driver at
  all. Widening the CPU backend is its own piece of work. *Done later the
  same day: the CPU backend now takes the renderer and M1 passes on it,
  §9.4a.*
- **What M4 still needs, in order**: the renderer's reference tests on a
  real R9700 through `atrium-vk-icd` and the RDNA4 backend, as a bare
  process, with fixes for what they hit; the worker jail carrying our
  driver and a per-app GPU worker channel in place of the software
  adapter; Game Mode on; the game.

**Frame times.** The worker keeps the time each of its latest 4,096 frames
took, from taking a scene version to handing the frame over (draw, readback
and the display copy when there is one). A new request, `TIMES` (op 9),
answers the count, the median, the 95th and 99th percentile and the longest,
in microseconds; `ludus_scene::Scene::frame_times` asks it and the yard
prints it as `frame-us` at the end of a play. A percentile is the smallest
kept time that at least that share of frames met. `scripts/ludus-frame-times.sh`
plays the yard at least three times (it refuses fewer) and prints one line a
run. On the software adapter of the check host at 1920x1080 it gave medians
of 94, 94 and 97 ms: a number about that host's CPU, kept only to show the
script works, never to be quoted for the product.

**The first game** (D5, chosen 2026-12-24: a rolling-ball course). The yard
is growing into it. So far, on a development host: `View::looking_at` turns
a view to a target and keeps it level; the yard's `--camera follow` keeps
the camera behind and above the ball, sending a camera edit only when the
ball moved; the level has a `goal` pad (a named node with no body), and a
play is timed in simulation steps from the first step a direction is held
until the ball's middle is within a metre of the goal's over the ground. The
game prints `goal N` or `goal-missed 1`, plays a chime, and keeps the fewest
steps in a second save, `best`, which only a better play replaces.
The level also has a low `wall` across the straight line to the goal and a
tilted `ramp` on the way round it, both fixed boxes; the straight push is
checked to miss and the route round to arrive. The action button (space)
starts the course again: the ball goes back where the level put it, at rest,
and the clock is unstarted; a held button restarts once. With a window, the
heads-up line adds the clock (`time 3.2 s`, then `done 3.7 s`) and the best
time. A play that restarts keeps the best of its attempts.
`scripts/ludus-m2-check.sh` covers all of it (15 checks). The launched
game's manifest carries the Game Mode hint (`[app] category = "game"`).

Guest run on 2026-12-24 at `fd92d53` (`cloud-vm.sh test ludus-sound`, a
disposable amd64 guest on girivs-ubuntu, software adapter): 12 host checks
and 26 in the guest, all ok, with `screen ok`, `launch ok` and `sound ok`.
The wall and the ramp are in the launched window's picture and the heading
read `Ludus yard  ball +2.2 m  time 3.5 s`. The worker's frame times in the
three plays had medians of 16.4, 16.7 and 16.7 ms and a longest frame of
about 2 s each (its first frame, or the scripted pause; not yet told apart).
Those are a software adapter's times in a 4-processor guest on a busy host.
The scripted guest play does not go to the goal, so no guest check covers
reaching it yet; Game Mode itself was not switched on (it needs a window
manager, a full-screen window and the person's consent).

### 9.10 M4: the worker jails on Atrium's own driver

`sh scripts/cloud-vm.sh test ludus-driver` is the guest gate of §9.8 with one
thing changed: the workers draw with Atrium's own Vulkan driver, not the
packaged software one. It needs no GPU, because the executor behind the
driver is its CPU backend (§9.4a); what it proves is the path, not a speed.

- **The worker's bundle** carries the Vulkan loader, `libatrium_vk_icd.so`
  and its manifest file: 3.8 MB, against about 136 MB with the software
  driver and what it loads. The driver needs only the base system's C,
  thread and maths libraries.
- **The worker's manifest** asks for `graphics = "vulkan-socket"`, which
  mounts the driver's socket directory read-only and nothing else. A worker
  has nobody to prompt, so the system grants it
  (`portcullis policy grant --system`).
- **The GPU broker** (`aqueduct-gpu-host --transport broker`) runs as
  `_aqueduct-gpu` and reads nothing from a client: each connection gets an
  executor of its own, a one-shot jail of `org.atrium.aqueduct.gpu` from
  portcullisd running as `_aqueduct-gpu-app`, with the shader compiler
  beside it and no disk cache. So a game's renderer and another game's
  renderer never share an executor.

Run on 2026-12-24 at `4d54d4a`, a disposable amd64 guest on girivs-ubuntu:
12 host checks and 29 in the guest, all ok. All four workers (the supervised
pair and the two that limend started for the launched game) reported the
adapter `atrium-vk-icd (software:2)`; the broker started four executors, two
for uid 65011 and two for the per-instance uid 50014, and each ended cleanly
with its worker. The pictures and the sound verdict are as with the software
driver (`screen ok`, `launch ok`, `sound ok`).

Frame times were a median of about 165 ms and a 95th percentile of about
2.2 s in each play: one run, CPU drawing, a loaded host, so not a
measurement. The 2 s figure is too regular to be load: the software driver
showed the same 2 s once a play (§9.9), and here it is one frame in twenty.
It was the jail's CPU limit. The gate gave every jail `cpu = 100`, one
processor's worth, and the CPU backend draws a frame on every processor.
rctl's `pcpu` limit does not slow a process that is over its share: once a
second the kernel stops it until its average falls back under the limit.
So the executor drew a frame or two and then stood still for a second or
two. The same run without jails on the host had a median of 112 ms and a
longest frame of 134 ms. The gate now gives the jails that draw (the worker
and the executor) the machine's whole share, and games keep `cpu = 100`.

Run again on 2026-12-24 at `7ed0c16`, 12 and 29 checks ok, host load 2.5 to
5.1. To see where a frame's time goes, the worker keeps it in two parts,
the drawing and the handing over to whoever shows it, and a play prints
them as `draw-us` and `show-us` beside `frame-us` (microseconds; frames,
median, 95th, 99th, longest):

| Play | whole | drawing | showing |
|---|---|---|---|
| launched game | 179: 108 285, 116 377, 125 136, 220 559 | 103 507 median | 4 729 median, 6 475 longest |
| launched again | 179: 108 829, 115 699, 122 845, 241 102 | 104 119 median | 4 720 median, 6 640 longest |
| game B beside game A | 221: 108 007, 197 730, 248 277, 260 134 | 103 338 median | 4 700 median, 7 333 longest |

One run on a CPU, so still not a product number. Game B's tail is two
executors sharing four processors.

Lifting the limit is not the answer for a shipped executor, whose manifest
says `cpu = 100` so that one app's drawing cannot take the machine. So the
executor keeps to its share instead (`aqueduct-gpu-host/src/share.rs`): a
jailed worker reads `[resources] cpu` from its own bundle's manifest, which
is its root, and the CPU backend draws with one thread for each whole
processor the share covers, at least one. `--cpu-share PERCENT` states it by
hand. The gate gives the executor `cpu = 200` and the worker `cpu = 100`
again, and checks that every executor said two threads and that no frame of
the launched game took a second.

Run on 2026-12-24 at `fd3948b`: 12 host and 31 guest checks ok, host load
1.1 to 2.9. Every executor said `cpu share 200%: drawing with 2 thread(s)`
under `pcpu:deny=200`; workers and games ran under `pcpu:deny=100`. Frame
medians were 180 ms (two threads, against 108 ms with four), 95th
percentiles 185 to 207 ms, and the longest frame of any play 437 ms. Game B
beside game A no longer has a tail (95th 187 ms): two executors of two
threads fit four processors.

Three things the first runs found, which any bundle of this kind will meet:
Opifex installs no program a manifest does not name (the executor names its
compiler in `[app].commands`); a capability on a one-shot worker needs a
system grant; and a driver cross-linked with a program's start-up object
cannot be opened by the loader, which then reports no driver at all (the
host script now checks the library's shape).

### 9.11 M4: Game Mode switched on for the game

`sh scripts/cloud-vm.sh test ludus-gamemode` is the gate of §9.10 with one
more play of the launched game, this time under the window manager
(`forum-wm`) and the Game Mode daemon (`moderamend`). The game does nothing
for it: its manifest says `category = "game"`, and that is a hint only
([game-mode.md](game-mode.md) §2.3).

The four checks, in order: Game Mode is off with no game on the screen; it
stays off while the game plays in a window; it comes on by itself
(`game-mode active (auto)`) when the game's window is made full screen as
Super+F does; and it goes off when the game ends. The person's consent is
the game's id in `game_mode_consented_hints` in their `forum.toml`.

Run on 2026-12-24 at `7785aae`: 12 host and 35 guest checks ok.
`moderamend` gave the lease to the game's jail and to its scene worker's
jail, the one limend started for it. The play full screen is 1280x720 and
ran at a median of 183 ms a frame on the CPU driver, longest 367 ms.

What the run does not show is the lease doing anything. The guest runs the
stock kernel, so there is no Laminar to take the weights (the gate points
`moderamend` at a path that is not there), and memfed and praecod are not
running; `moderamend` logged each of those as skipped or refused. Frame
times with the lease are the same as without. That part belongs to a
machine with our kernel, with the card run.

Three things a session has that the gate had to supply, each found by a
refused lease: `moderamend` takes a lease only from a peer that the launch
registry lists as the session component `org.atrium.forum-wm` (the gate
writes that line for an account of its own, standing in for portcullisd's
session start); `moderamend` may ask portcullisd which jails run only with
its `services.d` manifest installed; and neither refusal was logged by
anyone. `forum-wm` now says once why a lease was refused.

### 9.12 M4: the game in its jails on a GPU, through our own driver

`sh scripts/cloud-vm.sh test ludus-igpu` is the gate of §9.11 with a GPU in
the guest: the machine's integrated GPU (RDNA2, gfx1036), passed through
with vfio. The guest is the same jail-stack image; after the unjailed
checks it is rebooted once into Atrium's kernel (`ATRIUM-NODEBUG`, with its
modules), Atrium's own kernel driver (`atrium_gpu_amd_rdna2.ko`) takes the
GPU, and the gate runs. There is no Mesa on the path: the worker's Vulkan
calls go through `atrium-vk-icd` to `aqueduct-gpu-host --backend
rdna4-direct`, which compiles the three shaders with our compiler and
draws on the GPU's graphics queue.

Run on 2026-12-25 at `769081f` (the second of two runs): 12 host and 36
guest checks ok. The launched game, in its jail, with its scene worker in a
jail of its own, was drawn on the GPU in all three of its plays (adapter
`atrium-vk-icd (amd:4609)`); the picture, the sound and the save are as on
the CPU backend, and Game Mode came on full screen. Frame times in
microseconds (frames; median, 95th, 99th, longest), host load about 2:

| Play | whole | drawing (median) | showing (median) |
|---|---|---|---|
| launched, 320x180 scene | 175: 13 533, 15 887, 17 322, 23 094 | 8 893 | 4 557 |
| full screen, 1280x720 | 170: 13 408, 17 123, 18 222, 21 597 | 8 846 | 4 569 |
| launched again | 178: 14 426, 17 028, 20 157, 23 697 | 9 670 | 4 636 |

The first run's three plays had medians of 13 091, 13 192 and 13 062. So
six plays in two guests agree on about 13 to 14 ms a frame, with no frame
over 26 ms, against a median of about 180 ms on the CPU backend. The
drawing part includes reading the frame back to the worker, and the
showing part is the copy to the compositor, which composes on the CPU in
this guest; neither is how a shipped frame will travel, so these are not
product numbers either. Game Mode's lease still changes nothing here:
the guest has our kernel now, but the gate does not yet point `moderamend`
at Laminar.

**The executor jailed (run of 2026-12-25 at `df6b9c8`, 12 host and 38 guest
checks ok).** The two stand-ins of the first runs are gone:

- **The GPU executor is a jail.** The iGPU driver has a control node
  (`/dev/atrium-gpu0ctl`), which the broker's own user (`_aqueduct-gpu`)
  owns; the gate gives it with `chown`, where a shipped system has a devfs
  rule. With `AQUEDUCT_GPU_WORKER_DEVICE=minted` the broker mints a device
  descriptor there for each client, accounted to the client's jail (read
  from the socket's peer; a client in no jail gets none), and passes it
  into the executor's jail at fd 3. The executor is the bundle
  `org.atrium.aqueduct.gpu-direct` (entry `aqueduct-gpu-direct-worker`),
  started through Portcullis as `_aqueduct-gpu-app`; it refuses to start
  without the descriptor. Its jail's `/dev` has no GPU node, which the gate
  lists while the game draws. Two generic pieces carry this: a system
  worker rule may say `descriptors = N` (portcullis.md; named system
  callers only, refused together with `caller_apps`), and the system call
  class `gpu-device-executor` (a renderer plus `gpu-client`, the 19 driver
  calls a client makes; both restricted, so the bundle has the system's
  grant).
- **The CPU executor has its own class.** `gpu-executor` (a renderer that
  may start a child) replaces `terminal`; the pair of the first stage draws
  under it with no denial.

Frame times of that run, microseconds (frames; median, 95th, 99th,
longest), with the host loaded by other work (load 3 to 9), so one run and
not a measurement:

| Play | whole | drawing (median) | showing (median) |
|---|---|---|---|
| launched | 175: 18 032, 18 860, 19 531, 27 696 | 11 207 | 6 759 |
| full screen, Game Mode | 166: 18 795, 39 481, 47 698, 52 744 | 11 898 | 6 701 |
| launched again | 175: 13 646, 15 315, 16 600, 21 635 | 9 004 | 4 580 |

**Which driver module those runs loaded is not known exactly.** Until
`b47404b` the guest script also copied every module of the kernel's build
tree into the guest, and that tree holds a GPU driver module of its own,
whatever was last built there; it replaced the module the run named. So
the runs of this section up to here drew on our driver, with a control
node from the third on, but none is tied to one build of it. From
`b47404b` the named module is the only GPU driver staged, the guest
reports its checksum, and `LUDUS_IGPU_KMOD_MD5` pins it.

**A run tied to one driver build (2026-12-25 at `36db2a4`, 12 host and 40
guest checks ok).** The rdna2 module was pinned (`LUDUS_IGPU_KMOD_MD5`),
and the guest read back md5 `5c89b79a45cfec9f5c27e541e87cfdbc`, the build
of main's `41593ae4f`. Every mint asked for the broker's limits and was
accounted to the client's jail (jails 8, 11 and 14). After the plays,
`si_quota` on a descriptor minted the same way stopped at 2 address
spaces, 4 queues and 16 buffers of 64 MiB with EDQUOT, and `si_privreg`
passed both its cases: neither the client's own register write nor the
one from a nested buffer claiming privilege landed. Frame times, host
load about 3 (frames; median, 95th, 99th, longest, in microseconds):

| Play | whole | drawing (median) | showing (median) |
|---|---|---|---|
| launched | 176: 13 754, 14 709, 14 916, 22 764 | 9 073 | 4 662 |
| full screen, Game Mode | 167: 13 829, 14 843, 17 266, 22 711 | 9 111 | 4 664 |
| launched again | 174: 13 730, 14 554, 15 742, 22 156 | 9 102 | 4 604 |

So the jailed executor costs nothing measurable against the first runs
(about 13 to 14 ms a frame), in one run.

What is still not as it will ship:

- **Minted mode is for the gate only, for now.** Each minted descriptor
  has limits the broker states (1 GiB of buffers, 4 queues, 2 address
  spaces, 4096 objects). The broker mints for the client's jail and uid
  together, and refuses to mint unless the driver reports that it charges
  a reset to the client that caused it and keeps one account per client
  jail (`FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`). An executor whose
  submission the driver holds back (`EBUSY`) waits and tries again for up
  to 70 s; a mint that is held back is refused with that reason. The gate
  checks that the driver stops at the limits (`si_quota`), that a client's
  command buffer cannot write a privileged register, and that the reset
  this costs is charged to that client, whose next queue is refused
  (`si_privreg` on a minted descriptor: one pass, then `Device busy`).
  The broker asks the control node for the driver's features before it
  mints, so a driver that lacks them, or does not answer, is never asked
  for a client; a client that is root, or whose uid cannot be read, gets
  none either. Run at `c9dd578` on the driver of `6c2585ee0` (module md5
  `a09c7c6b…`, read inside the guest): 13 host checks, 42 in the guest.
  In that run a reset was caused on a playing game's own account
  (`gpu-mint-exec JAIL:UID si-privreg` during a play that keeps the ball
  rolling): the driver charged the game's jail and person, the executor
  said it was held back, the game stood still for 60.02 s and then drew
  to its end with all 2401 frames shown; a new client for that person was
  refused meanwhile and another person's was not. After the gate an older
  module (md5 `5c89b79a…`) was loaded and refused a mint by name. At
  that time no shipped service used the minted device; the next item is
  how it became the default.
- **A game outlasts the driver's hold.** After a reset charged to a
  game, the driver answers its executor's `QUEUE_SUBMIT` with `EBUSY`
  for up to 60 s. Every limit on the way from the game to that call is
  either longer than the hold or does not run during it:

  | Where | Limit | During a hold |
  |---|---|---|
  | Game, waiting for its worker (`ludus-scene` `STALL`) | 90 s | waits; was 30 s, and the game ended (guest run igpu-13) |
  | Worker, reading the game (`ludus-render` worker `STALL`) | 10 s per record begun | not running: the worker is in a draw |
  | Worker, one pass (`PASS_TIMEOUT_NS`) | 30 s | not counted: the fence is asked for after the submit returns, and the executor answers at once |
  | Vulkan client to executor (`aqueduct-gpu-client`) | none on the socket | blocks until the executor answers |
  | Executor, a held submission (`wait_out_busy`) | 70 s, tries every 0.5 s | waits, then submits |
  | Executor, a submission's fence (`WAIT_TIMEOUT_MS`) | 5 s | starts only once the submission is taken |
  | Worker to compositor (`display` `WAIT`) | 10 s per exchange | no exchange in progress |
  | limend, its scene worker | no heartbeat | nothing to miss |

  The Vulkan client's 5 s waits are for binary semaphores and presenting,
  which the worker does not use. A worker or executor that has really
  gone closes its socket, and that ends the game at once whatever the
  limit: on a build host the game ended 28 ms after its worker was killed.
  A hold that a further charged reset lengthens past the executor's 70 s
  ends the submission with the driver's refusal, and one that outlasts
  the game's 90 s ends the play: accepted, since by then the game has
  cost two resets within a minute and a half.
- **The GPU by default, where it is proven.** The broker decides once,
  at start, and no service file sets anything. It asks the control node
  what the card is; a card in its list of proven ones (`PROVEN_GPUS`: the
  Ryzen iGPU, family 4 device `0x1036`, alone) whose driver has both
  isolation features gets device executors, and every other card, or no
  card, gets the CPU executor with the reason logged. The R9700 is not in
  the list: its `QUERY_CAPS` and reset accounting have never run. The
  choice and its reason are in the file `drawing` beside the socket and
  printed by `aqueduct-gpu-host --drawing`. `--worker-device minted|cpu`
  (or `AQUEDUCT_GPU_WORKER_DEVICE`) overrides for a check; `minted` on an
  unproven card is still refused by the feature test.
- **Who is shown the control node.** devfs ruleset 38
  (`atrium_gpu_broker`) shows `atrium-gpu0ctl`, mode 0600 owned by
  `_aqueduct-gpu`, and nothing else of the GPU. jaild's policy pins it to
  the jail `atrium-aqueduct-gpu`, its program and uid 65014; no other
  ruleset reaches the node, and nothing in that jail runs as root.
- **Doors: whose jail a client is.** A jailed broker cannot read a
  client's jail from its pid, so it is not asked to. When Portcullis makes
  a jail whose manifest has `graphics = "vulkan-socket"` or `"vulkan"`,
  it makes a listening socket of that jail's own first, at
  `/var/run/atrium-doors/aqueduct-gpu/<jail name>/aqueduct-gpu.sock`
  (0600, the jail's exec uid; directories root's, checked to be real and
  not writable by others), and the jail mounts that directory read-only at
  `/atrium/sockets/aqueduct-gpu`. jaild accepts such a mount only for the
  jail of that name (`own_door_dirs`; refusal `mount.source.door`), and
  no other allowed source contains the doors. The broker dials
  Portcullis (`Request::Doors`), which serves only `_aqueduct-gpu` from
  the jail jaild reports as `atrium-aqueduct-gpu`, one subscriber at a
  time, never the host; it is sent each door's listener with the jail's
  id and uid, and later each new door and each revocation. A client's
  jail and person are those of the door it connected through, and its
  peer uid must equal the door's; a device is minted only for a door,
  never for jail 0 or uid 0. The broker's shared socket is 0600 and gives
  no device. A door closes before its jail is removed, and its executors
  end with it.
  Limits: a new subscription replaces the old set, so after Portcullis
  restarts, jails started before it lose their GPU sessions; the broker
  is written to under the doors' lock with a 2 s limit, so a stalled
  broker can delay a launch by 2 s; a restarted broker is sent every
  door again.
  A door not yet bound to a jail holds its name for at most 60 s, so a
  launch that failed without closing it cannot block the app for good.
  jaild answers jail id 0 for a jail it starts a program in, so the door
  is bound to the kernel's id for the jail's name; once jaild answers the
  real id the two must agree (owed).
- **Caches.** The broker also requires `FEAT_CACHE_ISOLATED` (bit 7, the
  required set is `0xe0`): the driver lets no data cross between clients
  through the GPU's caches. Only the rdna2 module with the cache upkeep
  sets it. The driver's own checks have no negative control that fails
  on a module without the upkeep; the broker's refusal of such a module
  by its feature bits is what the gate shows.
- **As run, the shipped configuration** (2026-12-25, `65764e0`, guest
  run igpu-17 on rdna2 md5 `0166eaea…`, read in the guest): 13 host
  checks, 52 in the guest. The broker was started by the service
  supervisor from the shipped service file with nothing set, in its jail
  as uid 65014, and said it draws on the GPU. Only its jail was shown
  the control node, also during a play. An app's door was its uid's
  alone and read-only in its jail; root at that door was refused with
  the owner named; a host asker and a second asker were refused the
  doors; a restarted broker was sent the door again within 2 s and
  served it; jaild refused a jail of another name that mounted the door
  (`mount.source.door`); the door went with its jail and the broker
  closed it. Four plays each got an executor on a device minted for the
  worker's jail through its door, and each door closed with its jail.
  The reset charged to a playing game held it 60.4 s and it drew to its
  end. The previous module (md5 `e0d212cb…`, features `0x60`) was
  refused for lacking isolated caches. Frame medians 13.5 to 13.9 ms
  (one run; not a measurement). Evidence on girivs-ubuntu:
  `~/atrium-vm/evidence/ludus-2026-12-25/igpu-17/`; the two runs before
  it (igpu-15, igpu-16) found the door faults fixed here.
- **What is read back.** The scene pass has a third colour target,
  8-bit UNORM, which the fragment shader writes with the colour as it is
  shown: clamped, sRGB-encoded, opaque. The encoding is the shader's so
  that it does not depend on a driver's store to an sRGB target or on a
  converting blit (on Atrium's driver the first was not encoded on the
  CPU backend and the second was refused by the GPU executor when this
  was tried). A frame that is only shown is read back from that target
  alone (`Readback::Shown`): a quarter of the colour's bytes and no
  visibility. A worker asked for a dump (`--dump-last`), and every check
  against the reference, keeps `Readback::Check`: colour as drawn and
  visibility. The M1 check holds the shown bytes to the host's encoding
  of the drawn colour within one step, on the software driver and on
  Atrium's driver's CPU backend.
  Timed on the iGPU (2026-12-25, `f49c8b4`, guest run igpu-19, rdna2 md5
  `0166eaea…`, 13 host and 52 guest checks) with both readbacks by turns
  of 30 frames inside each play (`LUDUS_READBACK_COMPARE=1`; three frames
  after each switch left out), as the time of one frame's drawing with
  its readback, in ms as p10 / median / p90:

  | Play | Frames (check, shown) | As for a check | As shown |
  |---|---|---|---|
  | launch | 81, 74 | 9.6 / 10.0 / 10.5 | 6.1 / 6.3 / 6.5 |
  | launch again | 81, 73 | 9.6 / 10.0 / 10.4 | 6.1 / 6.3 / 6.5 |
  | Game Mode | 81, 61 | 9.8 / 10.3 / 10.8 | 6.1 / 6.3 / 6.6 |
  | reset play (2401 commits) | 1078, 1053 | 5.8 / 6.4 / 10.2 | 2.4 / 2.6 / 6.4 |

  So a shown frame's drawing is about 3.8 ms shorter in every play, well
  outside the spread. One guest, one run, on a host at load 16 from
  other work: a difference under equal load, not product numbers.
  The 5.5 ms a frame that "showing" cost until then was not the
  hand-over: it was the host's sRGB encoding of the float colour, which
  the shader now does. With frames read back as shown only (guest run
  igpu-20, `0320e1c`, `LUDUS_READBACK_COMPARE=2`, 13 host and 52 guest
  checks, host at load 16), the hand-over of a 320 by 180 frame is, as
  medians over the four GPU plays: copies 12 to 23 µs, the write to the
  compositor 108 to 145 µs, the wait for it to have taken the frame 246
  to 381 µs; showing as a whole 0.6 to 0.8 ms in three plays (2.6 ms in
  the first, run while the host was busiest), and whole frames 7.6 to
  8.3 ms in those three against 13.5 to 13.9 ms before the change
  (igpu-17). The copies and the write grow with the frame's size; these
  are for 57,600 pixels.
  For a larger frame the same run can play the game once more in a
  window of a given size (`LUDUS_BIG_PLAY=1920x1080`, after every counted
  play; not a check), and with the measurement on the worker also times
  the shadow pass, the scene pass, the scene pass's copies and the read
  of the shown bytes (`parts-us`). To time the copies it submits them
  apart from their pass, which it does only while measuring, so a timed
  frame carries one submission more than a frame that ships. The
  compositor in these runs is headless and composes on the CPU, so the
  wait says nothing about a real display. A frame goes to the compositor
  as one region update, and one message holds at most 16 MiB: frames up
  to 2560 by 1440 fit, and 3840 by 2160 would have to go in bands or by
  shared memory.
- **The shadow pass.** Timed in its parts (guest run igpu-22, `3a28dc3`,
  320 by 180, three GPU plays, medians): the shadow pass 4.9 to 5.0 ms,
  the scene pass 0.4 ms, the copy 0.15 ms, the read of the shown bytes
  0.8 ms, of frames of 6.6 to 6.9 ms. The renderer keeps the map while
  the pass would read the same (each draw's buffers, index count and
  constants, which carry the sun's view and the placement; buffers are
  never rewritten and ids never reused), so a frame in which only the
  eye moved draws no shadow pass; the worker's measurement says how many
  passes were drawn and how many kept (`shadow-map side N drawn D kept
  K`). A smaller map is not the default: the share of pixels whose
  lighting is off depends on the size of a texel on the ground, that is
  on the level's extent over the map's side, and not on the frame's
  size. Measured on llvmpipe with the M1 scenes (tolerance 0.5%): side
  4096, 2048, 1024 give at worst 0.09%, 0.19%, 0.37% at 1280 by 720 and
  0.10%, -, 0.36% at 320 by 180; with a ground of 10, 40 and 100 metres
  added under them, side 4096 gives 0.20%, 0.78% and 1.87%. So one map
  fitted to everything placed is too coarse for a level of some tens of
  metres.
- **The map follows the eye in a wide level.** Shadows reach a *shadow
  distance* from the eye (20 m unless the worker is told otherwise with
  `--shadow-distance METRES|none`). The renderer takes the smallest
  sphere that holds everything the eye can see within that distance; it
  depends on the lens and the distance alone. Its radius is taken up
  to a ladder of sixteen steps to a doubling and then held while it
  still holds the sphere and is within a step and a half of it (a lens
  is 32-bit floats relative to the eye, so the raw radius wavers), so
  the map keeps its size as the eye turns and travels. When everything placed is no wider than the sphere the
  map holds everything, as before. Otherwise the map is a square window
  around the sphere with eight texels free at each edge, placed on whole
  texels across and on steps of an eighth of the radius in depth, so
  shadow edges do not crawl as the eye moves and a move of less than a
  texel keeps the map (the rule above). Into it go the placements whose
  boxes overlap the window across and are not wholly beyond its far
  end, and the window's near end goes out to the nearest the sun of
  them, so a caster out of sight still casts and a triangle that runs
  from far towards the sun into the window keeps its true depth (a
  vertex flattened onto the near end would bend it and let light
  through). Depth is a 32-bit float across the span: a caster a
  kilometre off leaves steps well under a millimetre. The span stops
  64 radii of the window towards the sun (`SHADOW_REACH`): the part of
  a caster beyond that is clipped and casts nothing, and the renderer
  says on its log how many casters that happened to. Over the last tenth of the distance a
  shadow fades out linearly, and beyond it a surface facing the sun is
  lit; the reference has no such end, so a test compares only what is
  nearer than nine tenths of the distance. A turning sun turns the
  map's axes, and nothing holds its edges still then. A level a little
  wider than the sphere changes between the two kinds of map when its
  extent crosses the sphere's width; there is no hysteresis there.
  Measured on llvmpipe at 1280 by 720, the M1 spheres before a wall 100
  m across with a sheet 30 m towards the sun, out of sight: 0.15% of
  pixels off at side 4096 (0.69% with everything in one map), 0.30% at
  2048, 0.58% at 1024 (over the 0.5% tolerance); with a strip slanting
  in from 60 m towards the sun as well, 0.27% at 4096 (1.23%). Not done: several maps
  by distance, which a long view wants, and a map of what stands still
  kept apart from what moves.
- **One graphics queue.** The iGPU driver gives out one at a time, so the
  first stage's two games still draw on the CPU backend, and the launched
  game's plays follow one another on the GPU.

### 9.13 M5: characters and effects, the design

Accepted 2026-12-26 (D9 to D11). Nothing here is built until a step's
as-built section says so. The game still holds no GPU object: a crowd is
a batch record, a character is a model with a skin and a pose the game
edits, an effect is an emitter described by numbers, a custom look is a
validated stage from the signed bundle.

- **Instance batches.** A `BATCH` record names a model and carries rows
  of placement and tint (12 floats and 4 bytes, 52 bytes a row) in the
  bounded data chunks; the game edits a range of rows. One instanced draw
  per batch in the scene pass and one in the shadow pass, rows in a
  device buffer patched in place. A batch casts as one box. The oracle
  expands a batch into its instances. Fixture: 10,000 crates against the
  reference, and the same scene as 10,000 models gives the same picture.
- **Skins and poses.** Geometry blob version 2 adds four joint numbers
  and four weights a vertex (weights are bytes that sum to 255). A skin
  blob holds the joint count, parents and inverse binds. A model may name
  a skin; a `POSE` record carries its joint transforms, 48 bytes a joint.
  Linear blend skinning in the vertex shader of both passes; the oracle
  skins on the CPU by the same rule. A pose is read by the shadow pass,
  so the kept map's key takes the pose's version. Fixture: a jointed arm
  in three poses, one with a joint turned 170°.
- **Animation (D9, D10).** The cooker writes clips: per joint, keyed
  translation, rotation and scale, step or linear; cubic-spline tracks
  are resampled at cook time and the cooker says so. `ludus` plays a
  clip, blends clips by weight and cross-fades, on the fixed step, with
  normalised quaternion interpolation. Fixture: two clips blended at
  fixed times against values worked by hand, then frames against the
  reference.
- **Particles.** An `EMITTER` record: place, rate, lifetime, a cone of
  starting velocities, gravity, size and colour at birth and death, a
  texture, a blend mode, a seed, a ceiling on live particles. A
  particle's place is a closed formula of its seed and age, so the worker
  keeps no particle state and the oracle evaluates the same formula.
  Camera-facing quads, one instanced draw an emitter, depth-tested and
  not depth-written, after the opaque scene; additive first, alpha
  sorted within one emitter. No collision, lighting or shadows from
  particles. Fixture: a fountain at three times.
- **A game's own surface stage.** SPIR-V in the bundle with a declared
  interface (base colour, normal, UV, arriving light, time, up to 16
  floats of its own) and one colour out; a material names it by hash.
  Admitted under the extension policy
  ([which games may activate an extension](fresco-rendering-stack.md#which-games-may-activate-an-extension));
  refused whole for a loop without a constant bound, a write to memory
  or a resource the interface does not name. It cannot move vertices or
  write depth. Its judge is the same SPIR-V on the CPU backend. Fixture:
  a toon ramp on the yard's ball.
- **Device interface.** It gains instanced draws with per-instance rows,
  buffers changed in place (the kept map's rule that a buffer never
  changes gets a version for these), a table of joint transforms the
  vertex shader reads, and blending with depth test without depth write.
  Step 1 checks each on the CPU backend and the iGPU.
- **Limits.** At most 256 joints a skin; joint numbers checked against
  the skin at load; a pose carries exactly the skin's joint count; every
  float finite and in range; rows, poses and live particles charged to
  the grant with negotiated ceilings; pose and row bytes a commit
  bounded; a custom stage that fails a check is refused by name.
- **Met when** all five fixtures pass in the jailed iGPU gate and the
  yard plays there with a batch, an animated figure and an emitter, with
  the frame time measured three times beside M4's.
- **Not in M5:** morph targets, inverse kinematics, ragdolls, cloth,
  per-instance culling and level of detail, skinning in a compute pass,
  animation sampled in the worker, custom vertex or post stages, the
  full material model, point and spot lights, cascaded shadows.

### 9.14 After M5: where each thing left out of it lands

Written at Shankar's word, 2026-12-26. M5.1 and M5.2 are milestones in
the table above; the rest are follow-ups with the measurement that
starts them. Nothing here is ruled out except where it says so.

| Left out of M5 | Lands in | What starts it |
|---|---|---|
| Full material model: metallic, roughness, normal maps, occlusion, emission, alpha modes (§4.2) | **M5.1** | Next after M5: real game art needs it before anything else here |
| Point and spot lights, with range and cone (§4.2) | **M5.1** | With the material model: clustered lights, per §5.2 |
| Shadows past the shadow distance (cascades, or a second coarser map) | **M5.1** | A level that needs shadows beyond the fitted map's 20 m |
| Morph targets | **M5.2** | Built: §9.44 |
| Inverse kinematics | **M5.2** | Built: §9.45 |
| Ragdolls | **M5.2** | Built: §9.46 |
| Per-instance culling and level of detail on the GPU | The scene kernel, §5.5 stage 1 (D8) | A scene where drawing every row of a batch costs measured frame time |
| Skinning in one compute pass for both passes | A follow-up to M5's skins | A timing in which skinning twice (scene and shadow) shows |
| Animation sampled in the worker (clip, time, weights on the wire) | A follow-up to M5's animation (D9) | A game near a hundred animated characters, where pose bytes a frame matter |
| Custom vertex and post-processing stages | After M5's surface stage | The surface stage's admission checks proven on a guest; a vertex stage also needs the shadow pass to run it |
| Cloth | Not planned | Only if a game asks: costly and rarely essential |

M5.1's parts are each judged by the reference renderer, which already
traces the full material and any light; M5.2's by fixtures worked by
hand (a morph at three weights, a two-bone reach, a chain at rest).

### 9.15 M5, step 1 as built: what batches need of a device

The device interface (`ludus-render/src/device.rs`) has what a batch
draws with, and the Vulkan backend implements it:

- **Rows.** A `BufferUse::Rows` buffer holds 52-byte rows: three rows of
  four floats that place the mesh, then a four-byte tint. A pipeline made
  with `rows: true` reads one row an instance (locations 2 to 5, a second
  vertex binding at instance rate), and a draw names `Rows { buffer,
  first, count }`. A draw is checked before anything is recorded: rows
  only for a pipeline that takes them, the range inside the buffer, at
  least one row.
- **Rewriting.** `write_buffer` replaces bytes of a rows buffer in place,
  inside its bounds, and of no other kind of buffer. Vertex and index
  buffers still never change, which the kept shadow map relies on;
  whoever keeps something drawn from rows counts their writes.
- **Two pipelines in a pass.** A draw may name its own pipeline, of the
  pass's kind, so models and batches share one scene pass and one shadow
  pass.
- **Shaders.** The batch stages are the model stages compiled with
  `-DROWS` (`scene.rows.vert`, `scene.rows.frag`, `shadow.rows.vert`): the
  row places the vertex in the batch's space, which the draw's constants
  then treat as a mesh's; the tint multiplies the reflectance; the
  visibility number is the draw's plus the instance's.

`tests/rows.rs` draws a ground, a raised square that shadows it and four
small squares twice, as one instanced draw and one placement at a time,
and requires the same colour and the same visibility number at every
pixel; then part of the rows, a row rewritten, and both kinds of pipeline
in one pass; a second test tries each refusal. `ludus-m1-check.sh` counts
both.

| Driver | Result |
|---|---|
| llvmpipe (cloud container) | Both pass |
| Atrium's own, CPU backend | Refusals pass. The picture test fails: colours and positions agree, but 1,305 of 65,536 pixels carry the visibility number of the row before or after. Row zero is never wrong and the error is always one, which is what interpolating an integer's bits as a float would give: the backend does not seem to honour `flat` on a varying. With the driver's thread. |
| Atrium's own, iGPU | Not yet run |

### 9.16 M5, step 2 as built: batches

A batch is one geometry with one material, drawn once for each of its
rows. It is one node of the scene, so ten thousand crates cost one of the
260 nodes a scene may hold, where ten thousand models could not exist.

- **The record** (`fresco-3d`). `BATCH` (0x1014) names a geometry, a
  material and a number of rows, 1 to 65,536, fixed for the batch's life.
  Its rows arrive in `DATA` records (stream 0), 52 bytes each: twelve
  floats that place the mesh in the world, then a four-byte tint that
  multiplies the material's colour. A row is checked as a model's
  placement is (finite, bounded, not flattened), and a batch is complete
  only with all its rows. The new operation `ROWS` (10: node, first row,
  whole rows) replaces rows the batch already has, in a staged copy the
  commit publishes; it cannot add rows or reach past the end. A batch is
  charged 128 bytes and 52 a row against the scene's grant, and every row
  counts its mesh's triangles against the triangle limit.
- **What it means.** A snapshot holds a batch as its rows, one placement
  each, in row order, where the batch's node stands among the models.
  The reference renderers therefore need nothing new, and a batch is by
  definition the picture of as many models.
- **The renderer** (`ludus-render/src/scene.rs`). The rows of one batch
  are one draw in the scene pass and one in the shadow pass, with the
  `-DROWS` stages and a rows buffer on the device. The buffer is created
  when the batch first appears or its length changes; after that only the
  span from the first changed row to the last is written. The kept shadow
  map's key holds, for each batch draw, the rows buffer, their count and a
  version that every write changes, since rows are the one thing a device
  rewrites. For the sun's view a batch is one box, the union of its rows'
  boxes, so a batch that reaches into the view is drawn whole into the
  shadow map. The visibility number of row *i* is the batch's first
  placement number plus *i*, as if the rows were models.
- **The game side.** `ludus_scene::Scene::batch`, `set_rows` and
  `remove_batch`; in the runtime `Game::batch(like, rows, body)` makes one
  entity a row with a `Transform`, a `Row` (batch, row number, tint) and
  a body if asked, and the draw step sends each run of neighbouring rows
  that changed as one `ROWS` record, counted in `Link::rows`. The yard
  takes `--crates N` and drops a pile of N small crates, each a falling
  body, as one batch.

What was measured, on llvmpipe in the cloud container (the driver in the
table is what matters; times there are not product numbers):

| Check | Result |
|---|---|
| 576 blocks in one batch against the reference, 1280x720, sunlit | 565 in view; 35 pixels differ in what is seen (0.004%), 0.39% in light (drawn one model at a time: the same count) |
| The same frame from models and from the batch | Same placement at every pixel within the visibility tolerance |
| A row moved inside the batch's box | 52 bytes to the device; the frame equals a fresh renderer's (with the rows version left out of the shadow key: 275 pixels lit by a row that had gone) |
| 10,000 crates in one batch against the reference | 9,668 in view; 104 of 921,600 pixels differ (0.011%, tolerance 0.02%); 520,000 bytes of rows; one crate moved: 52 bytes |
| 10,000 crates through the game runtime and the wire | 520,000 bytes of rows and under 3% of headers; one moved crate 52 bytes and its header; three neighbours and one apart: two records |
| 196 crates as a batch and as 196 models, through the runtime | Same picture within one pixel in 5,000 |
| The yard with `--crates 200` | Every crate falls and is sent as rows only; the level's own placements and the ball's path are those of a play without the pile |

`ludus-m1-check.sh` had 16 items and `ludus-m2-check.sh` 16 at this step;
both passed on llvmpipe.

Limits of this step, on purpose:

- A batch's rows are written to the device as one span, first changed row
  to last. Two crates far apart in a large batch rewrite what lies
  between. Runs, as the wire already sends, are the change to make if a
  measurement asks for it.
- New rows for a committed batch are staged in a copy of the whole
  batch, made at the first `ROWS` record of a commit: 52 bytes a row, so
  3.4 MB for a batch of 65,536. It is charged to the grant like any
  staged edit and is within the budget, but rewriting a few rows of a
  very large batch every frame is not free on the worker's side.
- A batch casts and is culled as one box. Per-row culling is the scene
  kernel's (§9.14).
- A row cannot be removed, only moved or the whole batch replaced.
- A batch has no texture coordinates of its own per row and one material.
- On Atrium's own driver both have run it: the iGPU below, and the CPU
  backend once it honoured `flat` on a varying (main `b7433b634`;
  `ludus-cpu-driver-check.sh` 6 of 6 on 2026-12-26, with M1 18 of 18 and
  M2 18 of 18 on `atrium-vk-icd (software:2)`).

On the iGPU through our own driver (guest run igpu-29, 2026-12-26, branch
`8f19127`, rdna2 module md5 `c14c773889d61f5c592ae2479007e193`): the
jailed gate passed, 53 guest checks, with the big play at 1920 by 1080
dropping a pile of 500 crates (`LUDUS_BIG_CRATES=500`): one batch, 56,000
rows sent over 601 commits, every commit shown, the play's exit 0. Frames
in that play had a median of 50.2 ms, of which drawing 38.3 ms and
showing 11.8 ms. That is one play with the direct host mapping off, where
reading a 1080p frame back was measured at about 27 ms (§9.12), so it is
not a measurement of batches; the play without a pile was not run beside
it. The host side printed 12 of 13 because it still expected 52 guest
checks; it now counts the pile's check when the big play has one.

### 9.17 M5, step 3 as built: skins and poses

A skinned model is a mesh whose vertices each follow up to four joints.
The joints of one character are a pose: a table of placements that the
game rewrites and the renderer reads in its vertex stage. Posing a
character sends its joints, 48 bytes each, and never a vertex.

- **The rule.** A vertex with joints *j0..j3* and weights *w0..w3*
  (bytes that sum to 255) is drawn at the sum of *w/255* times joint
  *j*'s three rows applied to its position. A joint's rows are its
  final placement in the mesh's space: where the joint is, through its
  parents, times its inverse bind. The scene contract knows nothing of
  skeletons; whoever writes the pose has already multiplied them out.
  `fresco_3d::Geometry::posed` is the rule in code, and the reference
  renderers draw a skinned model by it.
- **The records** (`fresco-3d`). A geometry may carry a skin stream
  (`HAS_SKIN`, stream 4: eight bytes a vertex); cooked, such a mesh is
  geometry format 2, which a reader of format 1 refuses. `POSE` (0x1015)
  declares 1 to 256 joints, which arrive by `DATA` and are rewritten in
  place by `ROWS`, as a batch's rows are. `SKINNED` (0x1016) names a
  geometry, a material, a pose and a placement for the whole. A geometry
  with a skin can be drawn only by `SKINNED`, and its pose must have
  every joint the skin names with a weight. Joints are checked as
  numbers (finite, within a million), not as placements: a joint may
  flatten or mirror what it holds. A mesh's positions are held to a
  million either way too, when they are cooked and when they are loaded,
  so a posed vertex is at most a few times 10^12 from the origin and a
  placed one 10^19: far inside a float, which is why neither the rule nor
  the box the renderer fits to a pose can reach infinity.
- **The device** (`ludus-render`). A buffer use `Joints` (a uniform
  block of 256 joints at set 2, always its full size on the device and
  zero past the pose's own joints), a pipeline flag for the skin's two
  vertex attributes, and a joints buffer named by a draw. The scene and
  shadow vertex stages are built a third time with `-DSKIN`.
- **The renderer.** A mesh with a skin is held as 28-byte vertices. A
  pose is one buffer for every model drawn under it, written from the
  first joint that differs to the last. The kept shadow map's key holds
  each skinned draw's joints buffer and a version every write changes.
  For the sun's view a skinned model's box is the union, over the joints
  its skin names, of where each joint puts the mesh's own box: a vertex
  is a weighted mean of those, so it lies inside.
- **The cooker.** A glTF node with a skin cooks to a model under that
  skin. The mesh's `JOINTS_0` and `WEIGHTS_0` become the skin stream,
  the weights brought to bytes that sum to 255 by largest remainder; the
  skin becomes joints in the scene index (format 2, written only for a
  scene with a skin): name, parent, rest placement relative to the
  parent, inverse bind. Joints are put in an order where every parent
  comes first, and the vertices renumbered to match. Nodes between two
  joints, or above the first, are folded into the joint below them. As
  glTF has it, the mesh node's own placement counts for nothing. A joint
  placement that shears, a vertex held by no joint, a body on a skinned
  model and more than 256 joints are refused; influences past four a
  vertex are left out and named in the report.
- **The game side.** `ludus_scene::Scene::pose`, `set_joints`,
  `skinned`, `place_skinned`. In the runtime a model under a skin is an
  entity with a `Transform` for the whole and a `Rig`: one `Transform`
  for each joint, relative to its parent, at rest when the level opens.
  A game's system (and, from step 4, an animation) sets them; the draw
  step multiplies them out and sends each run of neighbouring joints
  whose rows changed, counted in `Link::joints`.

Two departures from the design in §9.13. The skin is not a blob of its
own: only the game reads a skeleton, so it is in the scene index, and the
worker never sees one. And a pose need not have exactly the skin's joint
count: it must have every joint the skin names with a weight, so one pose
can serve meshes bound to parts of one skeleton.

What was measured, on llvmpipe in the cloud container:

| Check | Result |
|---|---|
| A skinned strip on the device against the same strip moved on the CPU and drawn plain | No pixel differs in three poses, one a turn of 170° |
| Two arms under one pose against the reference, 1280x720, sunlit: at rest, bent 60°, folded 170°, the hand alone put back, carried 1.6 m towards the sun by the pose | At most 1 pixel differs in what is seen; 0.01% to 0.09% in light (tolerance 0.5%) |
| A pose rewritten | 48 bytes a joint that changed to the device, nothing of the mesh |
| Joints changed with every draw's constants the same | The frame equals a fresh renderer's; with the joints left out of the shadow key, or their version not bumped, 37,640 pixels are lit by a pose that had gone |
| The rest box used for the sun's view | 0.57% of pixels differ in light on the carried pose, which fails |
| The arm fixture through the cooker | Joints in parent-first order from a child-first skin, the two nodes that are no joints folded in, the mesh at rest where it was drawn, a quarter turn of the elbow puts the hand end where the arithmetic says |
| A rig posed through the runtime and the wire against the mesh bent by hand and drawn plain | 0 of 1,217 arm pixels differ (left straight: 1,153 differ); the elbow turned costs two joints in one record, the hand one, a turn set again nothing |

`ludus-m1-check.sh` has 18 items and `ludus-m2-check.sh` 17; both pass on
llvmpipe.

Limits of this step, on purpose:

- Skinning is linear blend in the vertex stage, so a joint turned far
  pinches the mesh at the blend (the folded arm does, and matches the
  reference doing the same). Dual quaternions are not planned.
- A model has one pose and a pose at most 256 joints. Many characters in
  one draw, and skinning in a compute pass, are M5.2's (§9.14).
- A skinned model has no body, and its joints do not collide. Ragdolls
  are M5.2's.
- Normals are not skinned because nothing reads vertex normals yet; the
  lighting is from the drawn surface.
- A skinned mesh is not a batch: one draw a character.
- On Atrium's own driver it has run on the CPU backend only
  (`ludus-cpu-driver-check.sh` 6 of 6 on 2026-12-26, the skinned strip
  and the jointed arm among M1's 18 items), after that backend learned
  to tell uniform blocks apart by set (main `b7433b634`; before, the
  joints at set 2 replaced the fragment stage's block at set 0 and the
  strip came out the wrong colour). The iGPU has not been tried.

### 9.18 M5, step 4 as built: animation

An animation is sampled in the game's process (D9) by Ludus's own code
(D10). The worker and the wire know nothing of it: what leaves the game
is the pose of §9.17, the joints that moved.

- **The clip** (`ludus_scene::clip`, magic `LUDUSCLP`). A cooked blob
  named by its hash, like a mesh, but read by the game and never by the
  worker. It holds the number of joints of the skin it moves, a duration
  and tracks: for one joint, its translation, rotation or scale as keys,
  stepped or straight between keys. A rotation between two keys goes the
  shorter way, as the mean of the two quaternions brought back to length
  one. It is read as hostile bytes: counts are bounded by the bytes left
  before anything is allocated, times must rise within the duration,
  rotations must be unit, scales not flat, tracks in order with none
  twice, and nothing may be left over. The scene index names each clip
  with its skin and hash (format 2, §9.17).
- **The cooker.** A glTF animation becomes one clip for each cooked skin
  it moves a joint of. Tracks are keyed by the cooked joint numbers and
  relative to the cooked parents: where nodes were folded into a joint
  (§9.17), their placement is applied to the joint's keys, and a joint
  under a node scaled unevenly is refused because keys cannot hold that.
  Cubic-spline channels are sampled 60 times a second into straight
  runs, and the report says so. A channel that moves a node that is no
  joint of a cooked skin is left out and named (weights: §9.44).
- **Playing** (`ludus::anim`). `Clips::load` reads a level's clips
  through a function the game gives it, and takes a clip only if its
  bytes hash to its name and it was cooked for a skin of that size. An
  `Animator` beside a `Rig` holds up to eight layers, each a clip with a
  time, a speed, a weight, whether it loops, and a fade. `play` starts
  one clip alone; `cross_fade` brings one in over a time while the rest
  go out; a game may also set layers and weights itself. The system in
  `Simulate::Animate`, between the game's own systems and physics, moves
  every layer on by the fixed step and sets the rig's joints. A rig
  whose animator plays nothing is left for the game to pose.
- **A pose the worker would refuse.** The worker refuses a joint that
  is no number or is past a million, and a refused edit ends the scene.
  Keys that are each in range can multiply out of it down a chain of
  joints, and a game can set a joint to anything. The draw step
  therefore checks the rows it is about to send: a pose that does not
  fit is not sent, the skin is drawn at rest, the game is told once on
  its standard error, and the pose is taken again when it fits. A step
  that is no length of time moves no layer, and a layer's time and
  weight are never left as a number that is none.
- **The blend.** For layers with weights that sum to *W*, each joint's
  translation and scale are the mean weighted by *w/W* of where each
  layer puts it (its track's value, or the joint's rest where the clip
  has no track), and its rotation is the same mean of quaternions, each
  taken on the side of the sphere the first layer's is on, at length
  one. With no weight the skin rests. This is a mean, not a chain of
  slerps: it does not depend on the order of the layers.

What was measured, on llvmpipe in the cloud container:

| Check | Result |
|---|---|
| A track's value between keys | Step holds; a rotation half way to a quarter turn is an eighth exactly, a quarter of the way the angle of the mean (not a sixteenth); a key written on the sphere's far side is no turn |
| The arm fixture's two animations through the cooker | `bend`: the elbow's keys as written, as joint 1. `wave`: four tracks in order; the spline 31 keys over half a second with 5/32 of the rise at a quarter of the time; the rig's metre and the spacer's 1.2 m in the keys below them |
| Two clips blended 3 to 1 | The elbow at (1.2, 0.05, 0) and turned 0.37696 rad, the values worked by hand; 0.3 to 0.1 gives the same |
| A cross-fade of half a second on the fixed step | Even at a quarter second, the old clip gone and the new whole at the end |
| A clip played 30 steps through the runtime and the wire, against the arm bent an eighth turn by hand and drawn plain | 0 of 1,367 arm pixels differ; against the arm a tenth of a second behind, 388; two joints sent a step, 60 in all, and no placement |

`ludus-m2-check.sh` has 18 items; `ludus-cpu-driver-check.sh` passes 6 of
6 with them on Atrium's own driver with its CPU backend.

Limits of this step, on purpose:

- A clip started in a step is first seen one step in: the layers move
  on, then pose.
- Rotations between keys are the normalised mean, not a slerp, so a
  turn between two keys far apart is not at constant speed. Cooked
  splines are 60 keys a second, where it cannot be seen.
- No events on a clip's timeline, no additive layers, no masks that
  give a layer some joints only, no root motion. A game that wants them
  sets layers and joints itself.
- Clips are not compressed: 16 or 20 bytes a key.
- The yard has a figure for guest runs: the fixture written with
  `--figure` adds a waver, a reed of three joints swayed by a looping
  clip, which the yard plays whenever its level has one (it reads the
  clip from its bundle's assets and prints `waver 1` and the joints it
  sent). On the host a play of 300 steps sends 600 joints, 96 bytes a
  drawn frame to the device, and no placement the plain yard does not
  send.

On the iGPU through our own driver (guest run igpu-30, 2026-12-26,
commit `b6c1488`, rdna2 module md5 `c14c773889d61f5c592ae2479007e193`,
direct host mapping on): the jailed gate passed, 13 host and 54 guest
checks, with `LUDUS_BIG_FIGURE=1` beside the pile of 500 crates in the
big play at 1920 by 1080. It is the first run of a skin and of a cooked
clip on the GPU: the waver swayed for the play's 600 steps, 1,200
joints sent, 601 commits, every one shown, exit 0. Frames in that play
had a median of 23.0 ms (drawing 11.4, showing 11.6), where igpu-29's
same play without the waver and with the mapping off had 50.2 ms. That
is one play each, so it says the mapping matters and is not a
measurement.

### 9.19 M5, step 5 as built: particles

An effect is an emitter: about a hundred bytes of numbers. Where each of
its particles is at a given age is a closed formula of those numbers, so
nobody keeps a particle. The game sends the emitter, and sends it again
as it ages; the worker and the reference each call the same function
and draw what it returns.

**The record.** `EMITTER` (0x1017) carries `EmitterParams`: where
particles are born, the emitter's age in seconds, how many are born a
second, how long one lives, the axis and half angle of the cone of
starting velocities, the least and greatest starting speed, gravity,
side and colour with alpha at birth and at death, a texture or none,
adding or covering, soft or square, a seed, and a ceiling on live
particles. Setting the record again with a later age is how particles
move. Every number is checked when the record arrives (finite, in
range, `ceil(rate * lifetime)` no more than the ceiling, the ceiling no
more than 4,096); the product is of the two floats as they are, so 150
a second for 1.2 seconds needs a ceiling of 181. A node is charged 128
bytes and a row of 52 for each particle of its ceiling, whatever its
age, and a scene may hold 65,536 particles in all or the commit is
refused for capacity.

**The formula** (`fresco_3d::EmitterParams::live`). Particle `i` is born
at `i / rate` and lives while `0 <= age - i / rate < lifetime`. Three
numbers in [0, 1) come from a hash of the seed and `i`: one places its
starting direction evenly over the cone's cap by the cosine of its angle
from the axis, one turns it about the axis, one picks its speed. Its
centre is the origin plus velocity times its age plus half gravity times
its age squared; its side and its colour go straight from the birth
values to the death values over its life; the colour is held to bytes,
as a renderer holds it. The function returns at most the ceiling's
particles, the newest if floats would make more. `drawn` gives them in
the order they are drawn: as born for an adding emitter, the farthest in
front of the eye first for a covering one.

**What it may cost to fill.** The count of particles is bounded by the
record; the pixels they cover are bounded when they are drawn, since a
scene may ask for thousands of particles each larger than the view and
the GPU that blends them is shared. A particle is drawn no larger than a
quarter of the view's longer edge where it is (`MAX_PARTICLE_VIEW`), and
not at all at or behind the eye. The particles of a scene together cover
at most eight views (`MAX_SCENE_FILL`, counting each square whole,
whether or not it is in the picture): beyond that the farthest from the
eye are left out, whichever emitter's they are. Both are part of the
formula's side (`drawn`, and `fresco_3d::sprayed` for a scene), so the
reference and every renderer leave out and shrink the same particles.

**What is drawn.** Each particle is a square of its side across the
eye's line of sight, centred on it. Particles are drawn after everything
opaque, emitters in the order of their node ids: hidden by anything
nearer along the pixel's ray, hiding nothing, unlit, casting no shadow,
and not a placement (the visibility a frame reports is the scene's
without them). An adding particle's colour times its amount is added to
what is behind it; a covering one is that plus what is behind times one
less its amount. The amount is its alpha, which for a soft particle
falls off as one less the squared distance from its centre, to nothing
at the inscribed circle. A texture multiplies the colour (its top left
at the square's top left as seen) and not the amount.

**The device** gains blending pipelines (`PipelineDesc::blend`: add, or
premultiplied over), which test depth and do not write it and leave the
visibility and shown targets alone, and a show pass (`Pass::show`). The
shown bytes are encoded by the scene's fragment stage, so nothing can be
blended into them; a frame that particles were blended into is shown by
one more draw that samples the finished colour and writes the shown
bytes again. A device that cannot sample its colour target has no show
pipeline: a frame read for a check has its particles there, a frame
read as shown is the scene's without them, the renderer counts such
frames (`Renderer::unshown`) and the worker says so once in its log.

**The renderer** computes each emitter's rows on the CPU from `sprayed`
(a row's three vectors are the square's side along the picture's right
and up, and its centre relative to the eye; its tint is the particle's)
into a rows buffer that always has the ceiling's rows, and draws the
live ones as one instanced draw of a unit square. Only rows that differ
are sent to the device. The particle pipelines and the two small meshes
are made when a scene first has an emitter, so a device that cannot
blend still draws every scene without one.

**The game.** `ludus_scene::Scene::emitter`, `set_emitter`,
`remove_emitter`. In the runtime an entity with a `Spray` is a source
of particles: its `Transform` says where and turns the cone's axis, a
running one ages a step each simulation step, and the draw step sends
the emitter when its numbers differ from the worker's (`Link::sprays`
counts them). `Game::emitter` makes one. The yard sprays from a model
named `fountain` (`make-yard.py --fountain`; the yard without it is
unchanged byte for byte).

Departures from §9.13 as proposed:

- The scene has no clock of its own: the age is in the record and the
  game sends it. A game that stops committing has still particles.
- The worker evaluates the formula on the CPU and sends rows, not in a
  vertex shader: it reuses the batch path already proven on the iGPU
  and needs no integer hashing of our shader compilers. What it costs
  the worker a frame has not been measured.
- The show pass was not in the proposal; it follows from the shown
  bytes being encoded in the shader (§9.12).

Checks (llvmpipe; `ludus-m1-check.sh` 20 items, `ludus-m2-check.sh` 19):

- The formula against values worked by hand (a jet's heights, sides and
  tints at four ages), a spray of 800 inside its cone and speeds and
  the same every time, the drawing order, 14 kinds of bad record.
- The bound: 4,000 particles a kilometre across are each drawn a quarter
  of the view's width where they are and cover a ninth of it; of
  sixteen such emitters (64,000 particles) 71 or 72 are drawn, the
  nearest, covering eight views and no more; a small particle keeps
  its size, a scene under the bound loses nothing, nothing behind the
  eye is drawn. Planted, no shrinking, no budget, keeping the farthest
  and drawing behind the eye each fail it. On a device, a cloud of a
  thousand such particles in the fountain's scene: 104 of 1,164 drawn,
  the widest 1.33 m, 195,537 pixels touched, 0 of 921,600 differ from
  the reference.
- What choosing costs: for the most a scene may hold (sixteen emitters
  at their ceiling, 64,000 particles alive, all far too large), 5.2,
  4.5 and 4.8 ms in a cloud container with other work running, of which
  about 3.1 ms is the formula itself and 0.6 ms the shrinking; only the
  nearest particles the budget can take are sorted. That is over the
  2 ms the reviewer asked for, and the formula is the floor: fewer
  particles a scene, or the formula in a vertex stage, would lower it.
  The fountain's 210 are a few microseconds by the same rate.
- A device that cannot sample its colour target (a stand-in): read for
  a check the emitter is drawn; read as shown the pass has no particle
  draw and no show draw, and the frame is counted.
- The record through a session: its charge, its capture, moved by
  setting it again, refused for a small ceiling, a bad number, a
  texture that is none, and for the scene's 65,537th particle.
- The reference against values worked by hand: added to a surface and
  to the environment, hidden behind a surface, over once and twice,
  soft at its middle and near its edge.
- The device (`tests/blend.rs`) against values worked by hand, and the
  show pass's bytes against the encoded colour; planted, a blending
  pipeline that writes depth, one that writes visibility and one that
  does not test depth each fail it. Passes on Atrium's own driver with
  its CPU backend as well.
- The fixture: a soft adding fountain partly behind a card and textured
  covering smoke beside it, at 0.3, 1 and 5 seconds, at 1280 by 720: 0
  of 921,600 pixels differ from the reference, with 7,938, 32,597 and
  69,537 touched by a particle; also on Atrium's own driver with its
  CPU backend. Missing particles, and particles a twentieth of a second
  late, are each noticed; planted, a texture upside down, soft drawn
  square, covering particles in order of birth and a covering emitter
  that adds each fail it. The same frame again uploads nothing.
- A spray run by the game for 30 steps against its emitter set by hand
  at half a second: 0 of 420 touched pixels differ (a twentieth of a
  second behind, 447 do); 30 emitters sent, no placement and no commit
  more; a stopped spray is not sent; a bad one ends the game by the
  worker's refusal.
- The yard's fountain over 300 steps: 300 emitters sent, 151 bytes a
  step on the channel, no placement more, every commit shown.

Limits of this step, on purpose:

- **As run on the iGPU** (2026-12-26, module md5 `c14c7738…`, direct
  map on, the gate with `LUDUS_BIG_PLAY=1920x1080 LUDUS_BIG_CRATES=500
  LUDUS_BIG_FIGURE=1 LUDUS_FIXTURES=1`). `LUDUS_FIXTURES=1` cross-builds
  the renderer's four files of device tests (`reference`, `blend`,
  `rows`, `skin`) and the gate runs each as a jailed app of its own,
  launched by a person, drawing through its door, one check a file; the
  tests run one at a time and say their adapter. Run igpu-32 (branch
  `3bde936`; evidence `~/atrium-vm/evidence/ludus-2026-12-26/igpu-32`
  on girivs-ubuntu): 12 of 13 host and 59 of 60 guest checks. The
  fountain at its three ages differs from the reference in 0 of 921,600
  pixels (7,938, 32,597 and 69,537 touched), the cloud of oversized
  particles in 0 (195,537 touched), choosing what a scene of 64,000
  particles draws took 2.75, 2.50 and 2.47 ms on the guest, and the
  1080p play with 500 crates, the waver, the fountain and the toon ball
  showed every frame (median 25.2 ms a frame, one run).
- Owed: choosing what a full scene draws costs about 2.5 ms for 64,000
  live particles, over the 2 ms asked of it. It is the worst case, and
  about 3 ms of the host's 4.7 is the formula itself run for every live
  particle. The follow-up is to leave out particles outside the view
  before any are ranked, and to rank only as far as the budget reaches.
- **Found by that run, and fixed in the driver: batches on the iGPU.**
  The one failed check was the `reference` file, 14 of 16: the two batch
  tests, with whole crates missing in scattered groups (885 pixels of
  the 10,000 crates, 102 to 1,118 of the 576) where llvmpipe and our
  driver's CPU backend show about 104 and 35. It was not the directly
  mapped memory, primitive binning, tiled colour or depth: the GPU
  driver thread ran each off and the tests failed alike. The cause was
  the GPU reusing shared vertices across the boundary between two
  instances of one draw; a crate is 8 corners under 36 indices, so
  nearly every vertex is shared. The executor now draws with vertex
  reuse off (main `4b4797904`, about 1% on a mesh that shares heavily).
  The test `a_batch_with_parts_left_out_is_seen_as_the_reference_sees_it`
  is what narrowed it and stays: by `LUDUS_PROBE_*` in the environment
  it draws the first N rows only, without the sun, without the wall, one
  draw an instance or each row as a model of its own, and counts apart
  the pixels that are only an outline's edge rule ("wrong off
  outlines": 0 on a correct device up to 1,024 rows, 1 at 4,096 and 2 at
  10,000 of the far crates, on llvmpipe and on the fixed iGPU alike).
  The tests were not changed to pass.
- Run igpu-31 before it failed for a reason of the tests' own: one
  opened a second device with its first still open, and the iGPU gives
  its one graphics queue to one client at a time (the second waited out
  `EBUSY` for 70 s and was lost). Tests now close a device before they
  open another; two games drawing at once on this GPU is not possible
  until the driver shares the queue.
- The reference's `shaded_at` tries every particle at every pixel. It
  is for checks; a service that drew a client's scene with it would
  need the same budget on that work.
- A covering emitter sorts its own particles; two emitters are drawn in
  node order whatever their depths.
- Colours are bytes: a particle cannot be brighter than one.
- A texture gives colour and no alpha; the cooker makes no emitters
  from a scene file, a game makes them.
- An emitter stops ageing at a million seconds.

### 9.20 M5, step 6 as built: a game's own surface stage

A title may say how one of its materials answers light. It writes one
GLSL function; the cooker compiles it into the system's own fragment
stage and puts the result in the title's bundle; the worker admits the
module by reading every instruction of it, and draws the models of that
material with it. Nothing else of the frame is the title's: the vertex
stage, the shadow pass, depth, visibility and the picture's encoding
stay the system's.

**What the title writes.** A file beside its scene with

```glsl
vec3 surface(Surface s, vec4 own[4]);
```

where `Surface` is `{ vec3 base; vec3 normal; vec2 uv; vec3 light; }`:
the material's colour times its texture, the unit normal in the scene,
the texture coordinate, and the light arriving at the point (the sun
where the shadow map lets it through, and the environment). It returns
the colour leaving towards the eye, in the scene's linear units. `own`
is sixteen numbers of the title's choosing. There is no time among the
inputs (the design had one): a game that wants a clock puts it in one
of its numbers. A material names the function in the scene file, as
`"extras": {"ludus": {"stage": "toon.surface.glsl", "own": [3, 1.2]}}`
on the glTF material (numbers left out are zero).

**The cooker** (`ludus-cook`) appends the function to the system's
`scene.frag`, which it carries, and runs `glslangValidator` on the two
with `-DSURFACE` (`Options::glslang` names the compiler; what it says of
the title's lines it says by their own line numbers). It then runs the
worker's admission check on the result, so that a function no worker
would run is refused at cook time with the check's own name, stores the
module in `assets/` by its SHA-256, and writes a look into the index:
`Look { material, stage, own }`. The index says it has looks by a flag
(4) and holds them after the models; an index without looks is written
as it was, and a reader from before looks refuses the flag. A function
may be 64 KiB of source. A material under a skin cannot have a look.

**Admission** (`fresco_3d::admit_stage`; the worker runs it on the
bytes it read from the title's own store, by hash, before any driver
sees them). The module is SPIR-V 1.0, at most 64 KiB, one fragment
entry point, GLSL.std.450 the only instruction set. Every instruction
is on a list (arithmetic, comparisons, selects, vectors, matrices,
composites, the sampling of the two textures the system binds,
forward branches, calls, loads, stores); what is not on it refuses the
module: discard, integer division, built-in variables and any branch
that goes back are among what is refused. The
only variables outside a function are the interface's, each checked by
location or set and binding, type and size: the frame's block (at most
128 bytes), the draw's constants (at most 128), the stage's own block
(64 bytes, set 3 binding 0), the two inputs, the three outputs (all
required), and the two samplers. A store goes only to a function's own
variable or an output; an access chain is indexed by constants within
its type and keeps its storage class; a pointer passed to a function
points into the caller's own memory. There is no loop of any kind
(the design allowed one with a constant bound; none is simpler to
check, and `MAX_STAGE_WORK` then bounds the work exactly): every branch
goes forward, no function calls itself by any path, and the
instructions one pixel can run, calls counted through, are at most
4,096 in at most 32 functions. A refusal travels to the game as the
check's name ("stage: a loop").

**Which titles.** The stage is title-private: it is read from the
bundle the title was installed and signed with, and no title can name
another's. The design said "admitted under the extension policy"; no
policy is asked, and none is needed for safety, for this reason: the
module goes to the driver by `vkCreateShaderModule` in the title's own
worker, whose GPU session and jailed executor serve that title alone,
through the host's shader validator, which is the path any app's
SPIR-V already takes. A stage is therefore no wider than the Vulkan an
app may send today; the admission check only narrows it, so that the
system's passes around the call keep their meaning. This holds while a
stage is never compiled in a renderer shared between titles: one that
did share would need operand types and structured control flow checked
too, or a jail of its own.

**The scene.** `STAGE_ASSET` (0x1018) `{ hash, interface }` names a
module; `interface` is the number of the system stage it was built
into (`STAGE_INTERFACE`, 1 today), and a worker whose own differs
refuses it as "stage: cooked for another interface", so a change to
what `scene.frag` shares with a stage means cooking again. `STAGED`
(0x1019) is a material: base colour, texture or none, a stage, and the
sixteen numbers. Only a `MODEL` may name it; a batch or a skinned model
that does is refused as unsupported. A scene holds at most 16 stages.
Setting a `STAGED` record again with other numbers is how a look
changes: 64 bytes to the device and no pipeline made.

**The renderer** makes one pipeline a module (the system's vertex stage
with the title's fragment stage; at most 64 kept), one 64-byte uniform
buffer a staged material bound at set 3, and draws a staged model as it
draws any model. The shadow pass, the visibility target and the shown
target are written by the system's code around the call, which the
title's function cannot reach.

**The reference** cannot run SPIR-V. `shaded_at` answers "unsupported"
for a scene with a staged placement; `shaded_as` takes a Rust closure
that stands for the stage and is given the same four inputs. A test
writes the stage twice, in GLSL and in Rust, and compares. `frame_at`
(visibility) ignores stages, as they cannot change what is seen.

**The game** (`ludus`). A level's looks become staged materials when it
opens, and each model of such a material gets a `Look` component whose
`own` numbers a system may change; a frame in which they changed sends
them and nothing else. `Game::restage(entity, hash, base, own)` puts a
stage on a drawn model at run time. A stage the title's store lacks, or
one the worker does not admit, ends the game at its next frame with the
refusal's name. Models that share a level material share its look.

**Checks.** `ludus-m1-check.sh` item "a game's own surface stage is
admitted only within its interface, and a ball drawn by a toon stage is
the stage written again" (22 items): hand-assembled modules for each
refusal, the real toon module admitted (1,732 words), the system's
particle stage and a vertex stage refused, one small function called
2,000 times refused for its work (each call counted); a lit, shadowed ball drawn
by the toon stage against its Rust twin, 1 of 78,896 ball pixels
differing on llvmpipe, the wall beside it identical to the frame
without a stage, the same frame again uploading nothing and other
numbers uploading 64 bytes; two plants in the renderer (numbers
shifted by one; the system's stage used) each fail it.
`ludus-m2-check.sh` item "a material's surface function cooks to a
stage a worker admits, a look set by the game is the stage set by
hand, and the yard's toon ball costs no step a byte" (20 items): the
cooker's refusals by name (a mistake reported at its own line, a loop,
a discard, a sampler of its own, seventeen numbers, a path outside the
scene's directory, no compiler), and a branching function built with
glslang's optimiser admitted as the plain build is; a look set through the game against
the stage set by hand, 0 pixels differing, a frame with new numbers
under 300 bytes on the channel; the yard cooked with `--toon` playing
the same play as the plain yard with the same bytes a step.

**Limits, said plainly.**

- No loops, no discard, no textures of its own, no vertex movement, no
  depth, no transparency.
- Plain models only: not a batch's rows, not a skinned model.
- A stage is compiled by the driver when its first frame is drawn, so
  that frame is late by a shader compile.
- The cooker's copy of `scene.frag` and the worker's must be of one
  interface number; nothing but that number ties them.
- **As run.** On our driver's CPU backend
  (`ludus-cpu-driver-check.sh`): M1 22 of 22 and M2 20 of 20, the toon
  ball and the look tests among them. On the iGPU in the jailed gate
  (igpu-32, `3bde936`): the toon ball differs from its Rust twin in 1
  of 78,896 pixels, and the yard cooked with `--toon` played its 600
  steps at 1080p with every frame shown (check "the yard's ball is
  drawn by the yard's own surface stage on the GPU").

### 9.21 M5 met: the closing run

M5's "met when" (§9.13) was run on 2026-12-26 at `4c987529` on the
iGPU, module md5 `3f6e8532cbe55ecd62d3d156ab052241` as read in the
guest (main `1969434d9`, with the batch fix of §9.19), executor and
driver built by the gate from the same tree, the hardened default path,
direct host mapping on. Evidence is
`~/atrium-vm/evidence/ludus-2026-12-26/igpu-33`, `-34` and `-35` on
girivs-ubuntu.

- **Every fixture passes in the jailed gate** (igpu-33, with
  `LUDUS_FIXTURES=1`): 13 host and 60 guest checks, none failed. The
  `reference` file passes 17 of 17 on `atrium-vk-icd (amd:4150)`, and
  `blend`, `rows` and `skin` 2 of 2 each. The batch of 576 differs from
  the reference in 35 pixels and the 10,000 crates in 102, the numbers
  llvmpipe gives; the toon ball in 1 of 78,896; the fountain at its
  three ages and the cloud of oversized particles in 0 of 921,600.
  Choosing what 64,000 particles draw took 2.64, 2.47 and 2.42 ms.
- **The yard plays there** at 1920 by 1080 with 500 crates in one
  batch, the animated figure, the fountain and the ball under the
  yard's own surface stage (`looks 1`), every frame shown.
- **Frame time, three boots** (igpu-33, -34, -35; the same play, about
  475 frames each; microseconds):

  | Run | whole: median, 95th, 99th, longest | drawing (median) | showing (median) |
  |---|---|---|---|
  | igpu-33 | 24 858, 26 778, 28 707, 69 143 | 13 370 | 11 445 |
  | igpu-34 | 24 941, 27 348, 30 529, 69 938 | 13 408 | 11 518 |
  | igpu-35 | 24 796, 26 905, 28 776, 68 688 | 13 305 | 11 491 |

  Beside M4's, exactly: these are three boots of M5's play against
  M4's small-window plays, medians of 13.1 to 13.9 ms (§9.12), and one
  earlier 1080p run before particles and the surface stage (crates and
  figure, igpu-30) at 23.0 ms. It is not three 1080p runs on each side:
  M4's own game was not timed at 1080p three times, and that is owed
  (HANDOFF) before the two are compared as measurements. M5's content
  at 1080p costs about 25 ms a frame on this GPU, of which showing
  (the frame read back and handed to the compositor) is 11.5 ms that
  the shared surface of the GPU work removes, and the longest frame of
  each play, about 69 ms, is its first.
- Owed still: choosing a full scene of particles under 2 ms (§9.19).

### 9.22 M5.1: renderer breadth, the design

Chosen by Shankar as the next milestone on 2026-12-26, and D12 to D14
accepted by him the same day as recommended. Built step by step below.

**Where it starts.** A surface today is one colour and one texture,
shaded flat (the triangle's own normal) under a uniform environment and
one sun with one shadow map fitted to 20 m around the eye. Cooked
geometry already carries normals; no renderer reads them. The
reference (`fresco_3d::shaded_at`) shades the same way, so §9.14's "the
reference already traces the full material and any light" is not yet
true: each step below adds the formula to the reference first and to
the device second, as M5 did.

**What a game gains.**

- **Materials** (the glTF metallic-roughness model, §4.2): smooth
  normals from the mesh, a normal map, metallic and roughness (numbers
  and one texture), occlusion, emission, and the alpha modes opaque,
  cut-out and blended; one-sided surfaces. Textures gain smaller levels
  (made by the cooker) so that a detailed surface does not shimmer.
- **Point and spot lights**, by emitted power in watts with a range
  and, for a spot, a cone; up to 256 in a scene. Spots may cast
  shadows (up to four at once); point lights do not in M5.1.
- **Sun shadows to 200 m** in place of 20 m.

**The surface formula** is the one every glTF viewer uses, so cooked
art looks as its author saw it: a diffuse term and a GGX specular term
with Schlick's Fresnel and Smith's height-correlated visibility, per
light, plus the environment. It is written once in Rust in `fresco-3d`
(the contract) and once in GLSL; fixtures compare the two within the
published tolerance, per light kind and at grazing angles.

The formula is not exact about energy, and that is kept on purpose. glTF
weighs the scattered part by one less the Fresnel term at the half way
vector, which leaves it nearly whole while the mirrored lobe is added: a
white dielectric returns up to 1.08 of the light reaching it at 80
degrees from its normal at roughness 0.5 and 1.22 at roughness 0.3 (a
white metal never more than 1). `fresco_3d::shade`'s tests pin those
figures. With one pass and no light fed back the gain is bounded and
harmless; **a step that follows light past its first bounce (reflections,
global illumination) must revisit it**, since a surface returning more
than it receives makes light there.

**The three choices.**

- **D12, the environment's part in a shiny surface.** With only a
  uniform environment a metal has nothing to mirror and reads as flat
  grey. (a) *Recommended:* keep the uniform environment in M5.1 and
  give it the standard analytic term (the environment's colour times a
  fitted function of roughness and angle), so metals look plausible
  under a plain sky, and leave an environment image to a follow-up
  with its own cooked format and limits. (b) An environment image now
  (a cooked, pre-blurred cube): the best-looking, and about a third
  more work in this milestone, with a new asset kind to bound and
  check. (c) Nothing: metals stay dull until the image exists.
- **D13, how many lights reach a pixel.** (a) *Recommended:* clustered
  lights: the worker sorts the scene's lights into a coarse grid of the
  view each frame on the CPU (16 by 9 by 24 cells, at most 32 lights a
  cell, cells and lists in two small buffers; as built the lists are a
  small texture, §9.26, which replaces this), and a pixel looks only
  at its cell. It is what §5.2 planned, costs the same for a batch of
  10,000 as for one model, and is bounded whatever the scene says.
  (b) A list of up to eight lights per drawn object, chosen on the CPU:
  simpler, but a batch is one object, so a street of lamps over a
  field of batched crates would light all or none of them.
- **D14, long sun shadows.** (a) *Recommended:* three cascades of the
  sun's map, each fitted to a slice of the view (to about 20, 60 and
  200 m), in one 4096 by 4096 atlas of 2048 squares, blended across
  their seams; the nearest slice keeps today's sharpness.
  (b) One second, coarser map of everything beyond 20 m: half the
  work, visibly blocky shadows at middle distance.

**Order of work**, each step reviewed, run on llvmpipe, on our
driver's CPU backend and on the iGPU, and put to Shankar for main:

1. Smooth normals and tangents: the mesh's own normals reach the
   shader; the cooker writes tangents; the reference interpolates
   them. Flat shading stays for a mesh without normals.
2. The material record grown (metallic, roughness, emission,
   occlusion, their textures, the normal map), the formula under the
   sun and the environment (D12), texture levels in the cooker.
3. Alpha modes: cut-out in both passes; blended surfaces drawn after
   the opaque ones, farthest first, casting no shadow.
4. Point and spot lights: the `LIGHT` record, the clusters (D13).
5. Spot shadows, in the shadow atlas.
6. Sun cascades (D14).
7. The closing run: the yard relit (a metal ball, a lamp over the
   ramp, a spot through the fountain) in the jailed iGPU gate, frame
   time in three boots beside M5's 24.9 ms at 1080p and beside M4's
   game measured the same way (owed from §9.21).

**Limits a hostile game meets:** every new number finite and in range
(roughness and metallic in 0..=1, power and range bounded, a cone
inside a half turn); lights a scene, lights a cell, shadowed spots and
texture levels counted against negotiated ceilings; a light list is
built by the worker and never taken from the game; a blended scene's
sort is bounded as the particles' is.

**From the reviewer's read of this design** (2026-12-26), taken in:

- Clusters: each light's bounding sphere is projected to a range of
  cells and only those are visited; the worst case (256 lights over
  every cell) gets one timed number on the guest. A cell's 33rd light:
  the 32 strongest at the cell's centre are kept (power over distance
  squared, nothing past the range), ties by light number; the
  reference makes the same cut; lights dropped are counted a frame and
  said once.
- Blended surfaces are sorted by object, never by triangle, and at
  most 4,096 a frame are drawn (the farthest left out, counted);
  blending inside one mesh is not sorted.
- Cut-out surfaces are drawn after the opaque ones: on the iGPU a
  shader that discards loses early depth rejection.
- (Replaced as built, §9.24: levels are made from the image by a
  published rule and are not cooked.) Texture levels are a new version of the cooked texture, not a flag:
  an old reader refuses it by name. Levels are at most
  floor(log2(longest side)) + 1, each level's size follows from the
  header, and the blob's length must match exactly.
- Every field of a light is bounded where emitters' are (finite; power
  and range under fixed maxima; a cone in (0, a quarter turn]).
- The shadow atlas is one fixed size a scene, never sized by the game.
- Tangents come from the mesh or from the cooker; a tangent crate and
  any new glTF feature pass the licence audit first.

**Met when** every fixture (one per material term, per light kind, per
alpha mode, per cascade seam) passes in the jailed iGPU gate within
the published tolerance, and the relit yard plays there with its frame
time measured in three boots.

**Not in M5.1:** an environment image and mirror reflections (unless
D12 b), point-light shadows, area lights, global illumination, fog,
order-independent transparency, refraction, clear-coat and the other
glTF extensions, anti-aliasing beyond what the device gives, tone
mapping beyond today's clamp, lights or materials from a game's own
stage (the surface stage of §9.20 keeps its interface; a second
interface that hands it the new inputs is a follow-up).

### 9.23 M5.1, step 1 as built: a mesh's own normals

A surface is lit by its mesh's normals, blended across each triangle,
and no longer by the triangle's own alone. Tangents moved to step 2,
where the normal map that needs them arrives.

- **The rule** (`fresco_3d::render`, and the same in
  `ludus-render/shaders/scene.vert` and `scene.frag`):
  - A normal is moved by a placement's rows, a batch row or a joint's
    rows by the cofactors of their turning and scaling part
    (`moved_normal`), so it stays square to the surface under any
    stretch. A skinned vertex's normal is the weighted sum of its
    joints' moved normals (`Geometry::posed_normal`), then moved by the
    placement. In world space it is brought to length one at each
    corner, and blended between the corners.
  - At a pixel the blended normal is brought to length one again and
    turned to the side the triangle faces the eye from. Where the mesh
    gives no normals (all zeros in the vertex), or the blend's length
    is not between a half and two, the triangle's own normal is used:
    flat, as before. A moved normal whose length is not between 1e-18
    and 1e18 counts as none. Both tests are ranges, so a length that is
    not a number fails them and nothing not finite reaches a colour.
  - A normal's parts are finite and at most 1,000 either way, checked
    by the cooker and again when the worker loads the mesh
    (`MAX_NORMAL`).
  - The sun reaches a point only where it is in front of the triangle
    itself as well as of that normal, and the shadow lookup steps off
    the surface along the triangle's normal. So a rounded mesh has no
    light leaking round its dark side, and both renderers agree where.
- **On the wire and in the device:** nothing new on the wire; cooked
  geometry already carried normals (`HAS_NORMALS`). A vertex is now 32
  bytes (position, texture coordinate, normal) and 40 with a skin;
  `PipelineDesc::normal_offset` names the normal for the scene
  pipelines (location 8); shadow pipelines do not read it.
- **A game's surface stage** is given that normal (`Surface.normal`),
  and the stage's interface has one more input, so `STAGE_INTERFACE`
  is 2: a stage cooked for 1 is refused by name and must be cooked
  again.
- **Checked** by `meshes_with_normals_are_lit_by_them_blended_as_the_reference_lights_them`
  (five coarse balls under stretching and shearing rows, a batch of 36
  blocks, two bent arms under a pose): lighting within the published
  tolerance of the reference (164, 305 and 109 pixels of 247,050,
  921,587 and 749,516 on llvmpipe), and tens of thousands of pixels
  unlike the same meshes without normals. With the placement's rows
  applied to the normal as to a direction, the plant, 36,174 pixels of
  the balls differ and the test fails.
- The reference's path tracer (`frame_at`) still lights by the
  triangle's own normal: it and `shaded_at` are not to be compared on
  a mesh with normals.
- **As run** (2026-12-26, `922b8c75`, which holds main `9df2db0c5`):
  on llvmpipe the M1 gate passes 22 of 22 and M2 20 of 20; on our
  driver's CPU backend `ludus-cpu-driver-check.sh` passes the same
  counts; on the iGPU the jailed gate passes in full (igpu-37, module
  md5 `3f6e8532…`: 13 host and 60 guest checks, `reference` 19 of 19
  with llvmpipe's numbers, `blend`, `rows` and `skin` 2 of 2 each), and
  the 1080p play had a median frame of 26.8 ms against 24.9 before the
  normals (one run, so not a measurement: the vertex is 12 bytes
  larger and the vertex stage moves a normal).
- **Found on the way** (igpu-36, the run before):
  - our driver's CPU backend could not compile the skinned scene
    vertex stage, drew a value equal at a triangle's three corners as
    not quite constant, and read stray bytes for a vertex input a
    pipeline did not name. All three were faults of the driver, fixed
    there (main `9df2db0c5`), not worked round here.
  - the device tests `blend`, `rows` and `skin` made scene pipelines
    without the normal their vertex stage reads. llvmpipe drew them;
    our driver refused them on the iGPU, rightly: Vulkan leaves such an
    input undefined. The tests now give the normal, and the renderer's
    own scene pipelines always name it.

### 9.24 M5.1, step 2 as built: a material with a finish

On main since 2026-12-26, reviewed. Built: the contract, the reference, the device
renderer, the cooker, the game API and texture levels.

- **The record.** `FINISH` (`0x101a`, `FinishParams`) is a material of
  glTF's metallic-roughness model: base colour and its texture, metal
  and roughness and the texture that multiplies them (roughness in
  green, metal in blue), a normal texture and its scale (within 16
  either way), an occlusion texture (red) and its strength, and what
  the surface sends of itself with its texture. A model, a batch and a
  skinned model may name one where they would name a `MATERIAL`; a
  surface stage draws no finish. **`MATERIAL` is unchanged**, the plain
  scattering surface, so every scene made before keeps its pixels.
  Every number is bounded at the record; a texture named needs a mesh
  with texture coordinates, as the base colour's always did.
- **How it is lit** (`fresco_3d::render::shaded_at`, and
  `shaders/scene.frag` built with `FINISH`): by `shade::Matter` (§9.22):
  the environment's part by `under_sky`, dimmed by the occlusion
  texture; the sun's by `lit` where the sun is in front of the triangle
  and unshadowed; the glow added. The eye's direction is the pixel's
  own ray. The measures, the normal and the occlusion are read as plain
  numbers (a byte over 255), the base colour and the glow as colour.
- **The normal texture's frame is the triangle's own**, and this
  departs from §9.22's "the cooker writes tangents". The two directions
  in which u and v grow across a triangle follow from its corners and
  their coordinates; the reference solves for them from the triangle,
  and the fragment stage solves the same pair from how position and
  coordinates change across the screen, which is the same pair exactly,
  since on a flat triangle position is a linear function of the
  coordinates. Red leans the normal along growing u (made square to the
  lit normal), green towards *shrinking* v, which is up the image, blue
  along the lit normal. No tangent stream, no larger vertex, nothing
  for a cooker to get wrong, and mirrored coordinates need no sign. The
  cost: the frame turns at each triangle's edge instead of being
  blended, which shows only on coarse curved meshes with strong normal
  textures. **A texture with no frame is left out, by one test in both
  renderers** (`TEXTURE_FRAME`): the two directions must each be of
  some length, the shorter no less than a hundredth of the longer, and
  the sine of the angle between them no less than a hundredth. A
  texture stretched to a line across a triangle, or nearly, keeps the
  lit normal; a fixture draws one exactly so and one a ten-millionth
  off (before the test, 42,832 pixels of it differed from the
  reference; with it, 69, the same as with no normal texture).
- **On a device.** Per-draw constants are full at 128 bytes and Vulkan
  promises four descriptor sets, so: the draw's texture set names five
  images (a lone texture is the first, with white in the rest; no place
  of a bound set is ever unwritten, the show pass's included), a
  finish's five are a *group* made once (`Device::create_texture_group`)
  and named as the draw's texture; plain-number textures are images of
  their own (`create_texture_plain`), so one image used both ways is
  held twice; a finish's numbers are sixteen floats in the uniform
  block at set 3, kept by their bits and shared by every placement
  with the same finish. Three pipelines (alone, batch, skin) are made
  when a scene first has a finish.
- **As run on llvmpipe**: a wall and a floor with all five textures,
  balls of chalk, plastic, gold and steel and one fully textured ball:
  136 of 322,536 pixels differ from the reference by more than the
  stated error; a batch of blocks and two skinned arms in steel, 301 of
  921,587 and 107 of 749,516. The comparison is shown to see each part:
  a reference without the finish, with green the other way up, without
  the normal texture, the measures, the occlusion or the glow, with
  half the roughness or the metal swapped differs in 87,000 to 265,000
  pixels. Not yet run on our driver's CPU backend or the iGPU.
- **From a glTF file to a game.** The cooker gives **every material a
  finish, by glTF's own defaults** where the file says nothing (all
  metal, all rough), except a material a surface stage draws. This is
  a choice: a file that left metal unsaid was drawn matt before and is
  now drawn as glTF says, as its author's tools show it. The file is
  not trusted to keep glTF's ranges: a number that is not finite or a
  normal scale past 16 is refused, the others are brought into range,
  a texture on a second set of coordinates is refused, and a mesh with
  any texture of a finish needs coordinates. Emissive is clamped to
  one a channel: `KHR_materials_emissive_strength` is not read. One
  cooked image serves as colour or as plain numbers: which it is is
  decided by what names it, never by the cooked header, and an image
  named both ways (glTF allows it) is held on the device once for
  each reading; a fixture names one image as base colour and as
  measures and shows that either wrong reading would be seen. The
  scene index carries finishes after the looks under a flag of their
  own (48 bytes each; a reader from before refuses the flag), bounded
  on reading as the rest is; `Scene::finish` makes one by hand, and a
  level's loader makes each material with its finish. A game's check:
  a level whose ball is polished metal plays the same picture as the
  finish set by hand (0 pixels differ) and not the plain material's
  (484 differ).
- **Texture levels.** A departure from §9.22, which put levels in the
  cooked texture: a file names the image alone, and the levels are
  made from it by a published rule (`Texture::levels`), so no file can
  carry a level that is not its image's, the cooked format and its
  readers stay as they are, and every renderer of a scene holds the
  same texels. The rule: each level is half the one before in width
  and in height, rounded down and no less than one, down to a single
  texel; a texel is the mean of the two by two under it (the last row
  or column of an odd side is left out); plain numbers and alpha are
  averaged as bytes, a half rounded up; colour is averaged as light
  (the four added in reading order) and the texel is the byte whose
  light is nearest the mean, the darker of two as near, so the rule
  has no power function to round differently on two machines. An image held in both readings has a
  set of levels for each. Only a finish reads levels: a plain
  material, a stage and a particle read the image alone as before, so
  no earlier picture moves. The level read (`Levels::level`) is the
  base-two logarithm of the longer of the two changes of the texture
  coordinates to the next pixel, across the screen and down it,
  counted in the image's texels; zero under one texel; no more than
  the last level; and a reading between two levels is each level's
  four-texel blend, blended by the level's part. The shader takes the
  two changes from the screen derivatives and names the level itself
  (`textureLod`), leaving nothing to a device's own choice of level;
  the reference takes them from the pixel's partners in its two by two
  block, on the triangle's plane, which is what a derivative is. There
  is no anisotropic reading: a floor seen along itself blurs across as
  well as along. Cost: a third more texture memory for a finish's
  images, counted in the bytes a frame reports as sent and against a
  budget: a device holds at most 1 GiB of texels, every level of every
  texture counted, and refuses the texture that would pass it
  (`Vulkan::limit_texture_bytes` lowers the budget). The levels are
  made by the worker when a commit first names the image, which for a
  level is its load: a 4,096 texel square, the largest, took 0.10 s on
  four cores of the build container (rows shared among at most eight
  threads) and smaller images in proportion. An image first named in
  the middle of play costs that once, beside its upload. Owed if it
  shows: make the levels off the frame's path and draw the image alone
  until they are ready, at the price of frames that the reference does
  not describe. The shader names a level from 0 to 12 whatever the
  derivatives are (no number that is not one reaches `textureLod`).
  The normal read from a smaller level is shorter than one and is made
  one again after it is turned, as at level zero. Roughness is averaged
  as it is, so a rough and smooth pattern far off is a little shinier
  than its texels are together (Toksvig's or a like correction is not
  made). `Device::create_texture_levels`
  refuses levels that are not the image's halves, more than halve the
  longer side to one, or of the wrong length. On llvmpipe a wall and a
  floor under images 256 texels a side, four across each card, with
  every texture of a finish alternating texel by texel: 312,016
  pixels compared, 0 differ; against a reference that reads the images
  alone 304,297 differ (the reference itself differs from that one in
  304,154), so the picture is the levels'.
- **As run** (2026-12-26). On Atrium's own driver with its CPU
  backend `sh scripts/ludus-cpu-driver-check.sh` passes 6 of 6 at
  `a655df99` (M1 23 of 23, M2 20 of 20), after two faults of that
  backend that these tests found were fixed there: sampled images told
  apart by binding without their set (main `fbd69daf5`), and a sampler
  that read between levels as the nearest one and read level zero past
  the last (main `178aa463b`). On the iGPU in the jailed gate, igpu-39
  at `a655df99` with `LUDUS_FIXTURES=1`: 13 host and 60 guest checks,
  `reference` 25 of 25; the finishes 70 of 322,536 pixels off the
  reference, the far-off textures 0 of 312,016 (304,238 off a reference
  without levels), one image both ways 0, the batch 302 of 921,588 and
  the bent arms 107 of 749,516. That run was on main's driver module
  built for the guest's kernel (md5 `58d04f00…`, with the wipe between
  owners) and with the compiler's fix for `textureSize` on gfx1036
  (branch `rdna2-texsize`, which this test is the hardware check of;
  before it sizes came out wrong there). igpu-38 before it tested
  nothing: its module was built for a debug kernel and did not load.
  **Frame time:** the 1080p play (500 crates, figure, fountain, toon
  ball) had a median frame of 32.5 ms, drawing 21.0 and showing 11.5,
  against 24.9, 13.4 and 11.5 at M5's close: drawing costs 7.6 ms
  more. One run, and two things changed at once (every material of
  the yard is now lit by the full formula with five texture reads, and
  the driver module is a newer one), so the share of each is not
  known; step 7's closing run measures it in three boots, and an
  opaque finish with no textures could take a shorter shader if the
  formula is the cost.
- **A finish with no texture** (after the run above, for its frame
  time) is drawn by fragment stages of its own
  (`scene.finish.bare.frag.spv` and its batch form, 16 shader files in
  all) that read no texture and work out no level: each of the five
  would have read white. The picture is the same: the fixture's
  surfaces without textures and with a white texel in every place are
  0 pixels apart on llvmpipe, 65 of 322,536 off the reference either
  way. Not yet timed on the iGPU.
- **Not held to the formula:** the path tracer (`frame_at`, the picture
  of a worker without a device) traces a finish as the plain surface of
  its base colour.

### 9.25 M5.1, step 3 as built: alpha modes

Built 2026-12-26 on the branch; not yet reviewed, run on the CPU
backend or on the iGPU.

- **The record.** `FinishParams` gains `alpha` (how much of the surface
  is there, 0 to 1), `alpha_mode` (`ALPHA_OPAQUE` 0, `ALPHA_CUT` 1,
  `ALPHA_BLENDED` 2) and `alpha_cutoff` (0 to 1); anything else is
  refused at the record. How much of a surface is there at a point is
  that alpha times its base colour texture's alpha there. A plain
  `MATERIAL` has no alpha, and an opaque finish reads none: its
  texture's alpha changes nothing, as glTF says.
- **Cut-out.** The surface is absent where its alpha is under the
  cutoff: not seen (the visibility pass shows what is behind), not lit,
  and no shadow cast from there. The test reads the image itself, never
  a smaller level, in both passes, so a surface and its shadow are cut
  alike at any distance; where it is there it is lit as an opaque
  finish, its colour read by its footprint as before. On a device the
  scene pass draws it with the finish stage built with `CUT` (a
  `discard`), after the opaque surfaces; the shadow pass draws it with
  a pipeline that has a fragment stage (`PipelineDesc::cut`,
  `shaders/cut.frag`: the same test, from the base texture and two
  numbers in the draw's constants). A cut-out with no texture has one
  alpha: it is drawn as an opaque finish or, under its cutoff, not at
  all.
- **Blended.** The surface's colour, lit as a finish, times how much of
  it is there, over what is behind it times the rest. It is nobody's
  nearest surface (visibility never names it), casts no shadow, hides
  nothing and is hidden by nearer opaque and cut-out surfaces. Its
  alpha for the mix is read by its footprint with its colour.
  **Order** (`fresco_3d::blended_objects`, the one rule for the
  reference and the device): objects from the farthest, an object being
  a model placement or all the rows of a batch; the distance is from
  the eye to the centre of the mesh's box where the placement puts it
  (a pose is not looked at), for a batch to the centre of the box about
  its rows' centres; equal distances go by placement number. Within an
  object nothing is sorted: rows in row order, triangles in the mesh's
  order, back faces and front faces alike. At most `MAX_BLENDED`
  (4,096) objects a frame; of more, the farthest are left out, the
  renderer says so when the count changes. Blended surfaces are drawn
  after the cut-outs and before the particles, with depth tested and
  not written, by finish pipelines that blend (`Blend::Over`, stage
  built with `SHEER`, which hands on its colour times its alpha); a
  frame they were blended into is shown by the show pass, as one with
  particles is. A device that cannot sample its colour target cannot
  show such a frame, and the renderer refuses the scene by that name
  (`Unsupported`, "showing a frame with blended surfaces") at its first
  frame with one: a surface is never left out of what a person sees. (A
  check's readback needs no show pass and draws them.) The shadow map
  is still fitted round blended objects' boxes though they cast
  nothing: resolution spent, nothing wrong.
- **What this is not.** Two blended objects that pass through each
  other, or a blended mesh whose own triangles overlap on screen out of
  mesh order, are mixed in draw order, not by depth: sorted
  transparency by object is what §9.22 accepted, and order-independent
  transparency stays out (§9.14). Particles are drawn after every
  blended surface, wherever they are. A blended surface is not in the
  path tracer's picture; a cut-out is cut there too.
- **The index and the cooker.** The scene index carries alpha in a
  section of its own after the finishes (flag 16: a count, then for
  each finish that says anything of alpha its material, alpha, mode and
  cutoff, 16 bytes); a finish that is all there and opaque is written
  as before, so every index cooked before reads unchanged, and an alpha
  that names no finish, names one twice or says nothing is refused. The
  cooker reads glTF's `alphaMode` (`OPAQUE`, `MASK`, `BLEND`),
  `alphaCutoff` (a half where the file gives none) and the base colour
  factor's alpha; the cook's report no longer says transparency is
  drawn opaque. A game sets `ludus_scene::Finish::{opacity, alpha}`.
- **Device contract.** `PipelineDesc::cut` (above), refused without a
  fragment stage or texture coordinates, or with a blend, a show, own
  numbers or a finish; a finish's pipeline may blend. The kept shadow
  map's key names each draw's pipeline with its texture and constants. The finish's own numbers carry alpha and cutoff in their
  third vector. Twenty-six shader files (`ShaderFiles`), ten of them
  for alpha (`Shaders::alpha`).
- **As run (llvmpipe, 1280x720).** `reference`'s
  `cut_out_and_blended_surfaces_are_seen_lit_and_shadowed_as_the_reference_draws_them`
  (the finish fixture with a fence cut by its texture, a pane of glass
  with a fading texture, a bubble with none behind it, and two cut-out
  balls without textures): 66 of 921,600 pixels see another surface,
  none off an outline; the fence is seen in 40,900 of the 81,796 pixels
  it would cover whole; 177 of 921,534 pixels differ in colour, 175,066
  from the scene with every alpha unread; of 19,664 pixels the fence's
  holes let the sun reach, 28 are wrong; of 98,501 pixels the blended
  two change, 24 are wrong, 19,535 of them under both; the blended two
  swapped in the scene give the same frame; the shown bytes are the
  colour encoded; the ball with too little of it there would shade
  12,769 pixels and 12 of them are off. A batch and a skinned mesh, cut out, blended with a
  texture and blended with none: at most 9 pixels see another surface;
  2 to 190 of 921,600 differ in colour, and 2,138 for the batch cut
  out. Those are its shadows' edges, many and small, along the map's
  texels: with the sun off the same six scenes differ in 0, 9, 9, 0, 1
  and 1 pixels, which the test asserts. M1 24/24, M2 20/20.

### 9.26 M5.1, step 4 as built: point lights and spots

On the branch; not yet read by the reviewer, nor run on our driver's CPU
backend or the iGPU. Lights cast no shadow until step 5.

- **The record.** `LIGHT` (0x101b), `fresco_3d::LightParams`: a place,
  power in watts a colour channel (to 1e9), a range (to 10 km), and for
  a spot the way it points and its cone's two angles (the outer at most
  a quarter turn). A scene holds at most 256 (`MAX_LIGHTS`): a cell
  names a light by one byte. One more refuses the commit ("capacity"),
  as a number out of range does.
- **The formula** (`LightParams::reaching`). A surface facing the light
  at distance `d` receives `power / (4 pi d^2)` a channel, times the
  window `clamp(1 - (d / range)^4, 0, 1)^2` (nothing at the range or
  beyond), times for a spot the square of where the angle from its axis
  lies between the outer cosine (0) and the inner (1). A spot is a point
  light masked by its cone, as in glTF: narrowing it does not brighten
  it. A plain surface adds `E cos / pi` of its colour, a finish adds
  `Matter::lit` times `E`, and only for a light before the triangle's
  facing side.
- **The cells** (D13; `fresco_3d::clusters`, one rule for the reference
  and the device). The view is cut 16 by 9 by 24, the slices equal steps
  of the depth's logarithm from 0.1 m to 1 km. A light is in every cell
  of the box of cells its sphere of reach is seen in (conservative: a
  test places 60,000 points and finds each light that reaches one in
  that point's cell). A cell with more than 32 keeps the 32 strongest at
  its centre (summed power over squared distance; of equals, the
  earlier), so a big lamp never loses its place to a small one. The
  rest are counted: the worker says the count when it changes, a
  frame carries it (`Frame::lights_left_out`) and a game asks for it
  (`Scene::stats`, with the blended objects left out beside it). The
  most work, 256 lights each over all 3,456 cells, sorts in 9.1 to
  9.9 ms (three runs, a cloud core); a scene's usual lights cost
  microseconds, and the renderer keeps the cells while the camera and
  the lights are as they were, so only a frame that moves one of them
  sorts.
- **The device.** A scene pass names its lights (`Pass::lights`): a
  table in a uniform block (three `vec4` a light, 12,288 bytes, set 0
  binding 2) and the cells' lists. **Departure from §9.22's "two small
  buffers":** the lists are a plain RGBA8 texture, 9 texels by 3,456
  rows (a count, then 32 numbers), at set 0 binding 3 and read at the
  nearest texel: the lists are 114 KB and our driver caps a uniform
  block at 16,384 bytes. The texture is made again only when its bytes
  change (a still camera and still lights send nothing); a texture
  written in place is owed. `scene.frag` finds the pixel's cell from its
  place on the picture and its depth along the view, and adds each of
  the cell's lights, eight groups of four with an early end.
- **A game's own surface stage is not lit by lights** (reference and
  device alike): stage admission (§9.20) allows no loop and no new
  binding. It is lit by the sun and the environment as before.
- **Files and the game.** The index's `FLAG_LIGHTS` (32) section holds
  1 to 256 lights of 52 bytes, each held to the record's limits and a
  spot's direction to length one; a file's numbers are at most 1e6, so
  a cooked light's power is: the cooker holds a stronger one to 1e6 W
  and says so in its report, so what it writes always loads. The cooker
  reads `KHR_lights_punctual`
  point lights and spots: candela over 683 times 4 pi is our watts; a
  light with no range ends where it would give a facing surface
  0.002 W/m² (0.5 to 200 m), noted in the report; lights past 256 are
  left out by name. `Scene::light` and `Scene::set_light`
  (`ludus_scene::Light`, `Lamp`); a level's lights are set at load.
- **As run (llvmpipe, 1280x720).**
  `point_lights_and_spots_light_plain_and_finished_surfaces_as_the_reference_lights_them`
  (two point lights and two spots): plain surfaces differ in 2 of
  921,600 pixels; finishes under the sun in 1,730, with cut-out and
  blended surfaces 1,752, without the sun 2,428 (0.26%, limit 0.5%).
  Those are the two placements with a normal texture: a highlight's edge
  moves with the texture's filtering; the others agree.
  `a_scene_full_of_lights_is_lit_cell_by_cell_as_the_reference_lights_it`:
  256 lamps over a batch differ in 304 of 921,587 pixels (fullest cell
  32, 3,070 left out); forty in one place, 304. A toon ball under a
  lamp is the stage's picture (1 of 78,896 pixels) while the wall
  behind it is brighter in 182,115.

### 9.27 M5.1, step 5 as built: spots that cast shadows

On the branch; not yet read by the reviewer, nor run on our driver's CPU
backend or the iGPU.

- **The record.** `LightParams::shadow`: 1 for a spot whose light
  reaches a surface only with nothing solid between them. Only a spot,
  with a cone of at most 1.2 radians from its axis (`MAX_SHADOW_CONE`:
  its whole cone goes into one square map), and at most four a scene
  (`MAX_SHADOWED`); a fifth refuses the commit ("capacity"). A point
  light casts none.
- **The reference.** A ray from the lit point, stepped 0.2 mm off its
  surface as for the sun, to the light: anything solid nearer than the
  light hides it. A cut-out hides where it is there, a blended surface
  nowhere, as under the sun.
- **The device.** **Departure from §9.22's "in the shadow atlas":** each
  such spot has a depth target of its own, 1,024 texels square
  (`SPOT_SHADOW_SIDE`), made when first needed: a pass draws to a whole
  target, and the sun's atlas comes with step 6. The spot's map is a
  perspective view along its axis, to 1.05 times its outer angle and a
  little more, from 5 cm to its range; the scene's shadow pipelines draw
  it unchanged (plain, rows, skin, and the cut-out ones). A map is drawn
  again only when the draws it would hold are not the ones it holds, as
  the sun's. A scene pass samples the four at set 0 bindings 4 to 7
  (`Lights::shadows`); the light table ends with each map's matrix from
  eye-relative space, the number of its light and the width of its
  texel a metre along the axis (12,576 bytes in all). `scene.frag`
  steps the point a texel and a half of the map off its surface, turns
  the sampled depth back into metres along the axis and compares with
  as much again of bias. One sample, no filtering: a shadow's edge is a
  texel's stair, as the sun's is.
  A lookup that falls outside the map counts as lit: that is safe only
  because the cone's limit keeps the whole cone inside the map (a wider
  spot is refused, not drawn). Nothing nearer the spot than 5 cm along
  its axis is in its map, so a caster right at the lamp, such as its
  own fitting, casts nothing. Every draw into a map carries the map's
  matrix, so a spot that moves, turns, widens or reaches further has
  its map drawn again; the map's side is fixed.
- **Files and the game.** A light in the index is 56 bytes, the last
  four its shadow flag; a file with a fifth shadowed spot, or the flag
  on anything but a narrow enough spot, is refused. The cooker takes
  `{"ludus": {"shadow": true}}` in a spot's node extras (glTF has no
  such field); a fifth is cooked casting none and named in the report;
  a wide spot or a light that is no spot with the flag is refused.
  `ludus_scene::Light::shadow`.
- **As run (llvmpipe, 1280x720).**
  `spots_that_cast_shadows_are_kept_from_what_is_hidden_as_the_reference_keeps_them`
  (two spots that cast and a lamp that does not, over the finish
  fixture): under the sun 1,128 of 921,530 pixels differ, with cut-out
  and blended surfaces 1,463, without the sun 1,510 (0.16%, limit
  0.5%), where 57,451 to 85,291 differ from the scene lit through
  everything. The same frame again draws no map; one spot moved draws
  one.

### 9.28 M5.1, step 6 as built: the sun's further maps

On the branch; not yet read by the reviewer, nor run on our driver's CPU
backend or the iGPU.

- **Three maps of the sun** (D14). The first is the map of §9.12,
  fitted to what the eye sees within the shadow distance (20 m). While
  a map fades out short of something the eye sees, the renderer fits one
  more the same way to what the eye sees three times, then ten times
  that far (`FAR_MAPS`): to 60 m and to 200 m. A level small enough for
  one map has one, as before, and `set_shadow_distance(None)` still
  puts everything in one.
- **Departure from D14's "one 4096 atlas of 2048 squares":** each map is
  a depth target of its own, of the renderer's shadow side, for the
  reason §9.27 gives; the two further ones are made ahead of their
  first use (§9.33) and sampled at set 0 bindings 8 and 9 (`Pass::far_shadows`). Each is
  drawn again only when its draws change, and its window moves by whole
  texels, as the first's.
- **The hand-over.** Over the last tenth of a map's reach (its fade,
  as before) a pixel's sunlight goes from that map's word to the next
  map's, and the last fades to the sun's plain light: shadows end at
  ten times the shadow distance. The frame block grows to 320 bytes
  (two more matrices and their bias numbers; `MAX_FRAME_CONSTANTS` is
  512).
- **A game's own surface stage reads the first map alone**: its
  interface (§9.20) has one shadow map. Past the shadow distance it is
  in the sun's plain light, as it was.
- **Cost, not yet measured on a GPU:** a frame in which things move
  draws up to three sun maps where it drew one. The closing run's
  frame times say what that is on the iGPU.
- **As run (llvmpipe, 1280x720).**
  `boards_far_down_a_long_floor_cast_the_references_shadows_by_the_suns_further_maps`
  (a floor 400 m long, nine boards from 6 m to 170 m off): of the
  floor's pixels within the first map 97 of 213,523 differ from the
  reference, within the second 126 of 158,284, within the third 138 of
  44,511 (0.31%), where the boards' shadows are 21,159, 14,779 and
  3,756 pixels; with a shadow distance of 2 m every shadow past the
  maps is missing, which the test asserts. Every map is held to the
  same half a percent: against the reference with the sun a few
  degrees round (shadows where a slightly wrong map matrix would put
  them) 5,185, 3,341 and 1,077 pixels differ, which the test asserts
  is over three times what it allows. (A wider allowance for the
  further maps, as first written, would nearly have passed that in the
  third.) Still to measure: what three sun passes cost in a frame that
  moves, three runs, on the iGPU (step 7).
  `a_wide_level_is_shadowed_as_finely_as_a_small_one_near_the_eye`:
  with 6 m of shadow distance the wall 7 m off is in the second map,
  1,303 of 638,339 pixels differ, 63,455 of them in a shadow; with half
  a metre it is past the last and evenly lit.

### 9.29 M5.1, step 7: the closing run, as prepared

Not yet run: it needs the iGPU.

- **The yard relit.** `make-yard.py --lit` adds a polished steel orb, a
  warm 300 W lamp over the ramp and a cool 500 W spot straight down
  over the fountain that casts shadows. The yard prints `lights` and
  `shadowed`; its host test (`the_lit_yard_has_its_lamp_…`, in the M2
  gate, 22 items) holds that lights standing still cost a step no byte.
- **In the jailed iGPU gate.** `LUDUS_BIG_LIT=1` beside
  `LUDUS_BIG_FIGURE=1` lights the big play's yard and adds one counted
  check (the lamp and the shadowed spot in the level, every frame
  shown): 61 in the guest where there were 60. Without it the big play
  is M5's, so its frame time stays comparable with M5's 24.9 ms.
- **No network in a guest run.** A boot on 27 December tested nothing:
  the guest could not resolve names and so could not install its
  software Vulkan. `scripts/ludus-guest-pkgs.py fetch DIR` now keeps
  those packages on the host (43 files, each checked against FreeBSD's
  index, then listed with SHA-256 sums); `cloud-vm.sh test ludus*`
  refuses to boot unless `LUDUS_GUEST_PKGS` names a set whose every sum
  is right (or says `network`), and the guest adds them from the files
  alone. The guest half is not yet run.
- **Steps 3 to 6 on the iGPU: refused by its compiler (igpu-41, 27
  December, 496cfc62, 10 of 13 and 37 of 60).** Network and packages
  were fine. Every scene fragment shader was refused at pipeline
  creation, so nothing drew and nothing of these steps is measured
  there. Two limits of the executor's compiler, both the compiler's to
  lift and neither worked round in the shader:
  a `return` from inside a loop in a called function (GIR: "block
  reached on two structured paths"; `unhidden` in `scene.frag`, step 5),
  and an array read by a computed index where it starts past the 12-bit
  offset range of its uniform block (gfx1036: "GLOBAL_LOAD_B128 offset
  12288"; the spot maps' transforms after the light rows, step 5).
  Reproducers: `ludus-render/examples/igpu-repro/`. Nothing else is
  refused once those two are out of the way (tried on a scratch copy).
- **Steps 3 to 7 on the iGPU, with the compiler fixed (igpu-42, 27
  December, f44d9d71 with `gir-loop-return`, module 58d04f00): 12 of 13
  and 60 of 61.** All 27 shaders compile and run. The reference
  program passes 32 of its 34 tests there (blend, rows, skin 2 of 2):
  lights, spots that cast shadows, the sun's further maps and
  single-mesh cut-outs and blends all agree with the reference. The lit
  yard's big play ran with its lamp and its shadowed spot, every frame
  shown; median frame 40.4 ms (draw 28.8, show 11.5), one run, lit, so
  not comparable with M5's 24.9 ms. Two cases fail, both cut-outs
  under a shadow map, both passing on llvmpipe and the CPU backend:
  a batch of cut-out blocks under the sun (seen right, 6 px off
  without the sun, 17,233 of 921,551 off with it: the batch's cut
  shadow), and the cut-out finishes after their spot turns and its map
  is drawn again (14,088 px). Cause not yet known; the failing
  assertions now say which way and where the light is off.

- **The cut-out test that missed it, tightened.** igpu-42's two failures
  were cut-outs casting whole shadows (a shadow shader that never
  discards gives the same counts on llvmpipe), yet the single-mesh test
  `cut_out_and_blended_surfaces_are_seen_lit_and_shadowed_…` passed with
  such a shader: its fence's shadow falls behind the fence, out of view.
  The test now also draws the scene with the sun from a side and counts
  the pixels that see the same surface whether the fence is whole or
  not and are lit only through its holes: 4,705, of which 27 are wrong
  on llvmpipe and 4,703 with the shader that never discards, against 2%
  allowed. For the comparison of a driver fix on and off,
  `LUDUS_ONLY_TESTS=a,b LUDUS_ONLY_RUNS=3 LUDUS_ONLY_EXPECT=pass|fail`
  (with `LUDUS_FIXTURES=1`) runs only the named reference tests, that
  many times, through `examples/fixture_only.rs` as the jailed app's
  entry, and `LUDUS_NO_KILL_EXPORT=1` puts the file `no-kill-export` in
  the executor's bundle for the arm that must fail; the gate then also
  checks the executor's own line for which arm it ran. Written and
  tried on llvmpipe outside a jail (3 runs, 6 passes counted); not run
  in a guest.

- **Steps 3 to 7 whole on the iGPU (igpu-43, 27 Dec, 09:50 to 10:05
  UTC, `794f058e` = main with the driver's kill-export fix `41fca9790`,
  module `58d04f00`).** 13 host checks and 61 in the guest, none failed:
  the reference tests 34 of 34 (the three cut-out ones among them, which
  the driver side's own boot showed fail without that fix and pass with
  it, three times each way), blend, rows and skin 2 of 2 each. The lit
  big play at 1920x1080 with 500 crates: lights 2, shadowed 1, 473
  frames, frame median 40.0 ms (95th percentile 42.5, with draw 29.9
  and show 13.1; 99th 45.2); by the worker's own parts, the scene pass 23.5 ms and a shadow
  pass 0.97 ms (p90 1.6), 1,027 passes in 473 frames, so a little over
  two a frame and about 2 ms a frame for all shadows; copy 2.2 ms, read
  0.9 ms. One run, so not yet a measurement: step 7's closing boots
  repeat it and add the unlit play. That module lacks the driver's
  later handover wipe and address-range limit; the run says nothing of
  those.
- **A refused shader no longer reaches a boot.**
  `ludus-render/examples/igpu_shaders.rs` puts every shader through that
  compiler on the host (front end, GIR, passes, and the gfx1036 back
  end for fragment shaders; necessary, not sufficient), and
  `cloud-vm.sh test ludus-igpu` runs it before it boots a guest. Today
  it says 27 shaders, 12 refused.
- **To run, in three boots:** the fixtures stage once (the reference
  program's 34 tests on the iGPU), and the 1080p big play with and
  without `LUDUS_BIG_LIT`, three frame-time medians each; M4's game at
  1080p the same way is still owed (§9.21).

### 9.30 M5.1 closed: the closing runs

Six boots of the jailed gate on the iGPU on 27 December 2026, all at
`794f058e` (main with the driver's kill-export fix), module `58d04f00`,
the big play at 1920x1080 with 500 crates, the waver, the fountain and
the toon ball, frames read back as shown and the worker timing its
parts (`LUDUS_READBACK_COMPARE=2`). Every boot passed every check (13
on the host; 61, 57 or 56 in the guest by what was on). Times in
milliseconds, of about 470 frames a play; evidence
`~/atrium-vm/evidence/ludus-2026-12-27/igpu-43` to `igpu-48`, each with
its command and, from igpu-46 on, the host's load every ten seconds.

| Boot | Yard | Frame, median (95th, 99th) | Draw, 95th | Show, 95th | Scene pass | Shadow pass, passes | Counts |
|---|---|---|---|---|---|---|---|
| igpu-43 | lit | 40.0 (42.5, 45.2) | 29.9 | 13.1 | 23.5 | 0.97, 1,027 | yes |
| igpu-44 | lit | 40.1 (42.5, 52.2) | 29.8 | 13.3 | 23.5 | 0.97, 1,023 | yes |
| igpu-45 | lit | 42.0 (44.0, 53.2) | 31.5 | 12.8 | 24.8 | 1.10, 1,023 | no |
| igpu-46 | unlit | 32.3 (34.2, 37.2) | 21.9 | 12.7 | 15.9 | 1.61, 547 | yes |
| igpu-47 | unlit | 32.2 (34.1, 35.4) | 22.1 | 12.5 | 16.0 | 1.63, 558 | yes |
| igpu-48 | unlit | 32.3 (34.0, 35.8) | 21.7 | 12.8 | 16.0 | 1.61, 557 | yes |

**Corrected on 28 December 2026.** Until then this section and §9.31
gave the 95th percentile of a frame, of its drawing and of its showing as
their medians, and the median and 99th as the 10th and 90th: the play's
`frame-us`, `draw-us` and `show-us` lines are count, median, 95th, 99th,
longest, and were read as the worker's own lines are, 10th, median, 90th.
Both sides of each comparison here were read alike, so the differences
stand within about a millisecond; the comparison with M5's 24.9 ms, a true
median, was 2 ms too unkind. The scene and shadow passes were read right.

- **igpu-45 is not counted, by a rule set after it ran.** Its result
  is in the table in full, for a reader who would rule otherwise.
  Another job was using the machine (the host's 1-minute load was 1.97
  just before the boot, with a compile and a file copy during it) and
  every part is about 5% slower together. The rule, written after
  seeing that run and applied from igpu-46 on by the boot itself: a
  run whose host load is above 1.0 just before the boot is not made,
  or not counted. The lit arm so has two clean runs, which agree to
  0.04 ms, and not the three the rule on timings asks for.
- **The host's load.** Not recorded for igpu-43; 0.25 before the boot
  only for igpu-44; 1.97 before igpu-45; from igpu-46 on sampled every
  ten seconds through the run (0.45, 0.30 and 0.44 before the boots,
  1.1 to 1.8 during the big plays, where only the guest itself was
  above 20% of a processor).
- **What the lights cost.** The lamp and the spot that casts shadows
  add about 7.8 ms a frame at 1080p: the difference between the
  medians of two lit runs and of three unlit ones. Roughly 7.5 ms of
  it is in the scene pass, which reads the clusters and the spot's map
  for every pixel, and the rest in the spot's shadow pass, about one
  more pass a frame; that split is from the medians of the parts,
  which are not summed frame by frame, so it is approximate.
- **What the shadows cost.** Unlit, 1.2 shadow passes a frame at 1.6 ms
  each, so about 1.9 ms a frame; lit, 2.2 passes a frame, about 2.3 ms.
  The yard is a small level: nearly every frame draws the sun's first
  map alone, so these runs do not show what three sun passes cost in a
  frame that moves through a wide level. That cost is not measured:
  it is estimated at about 5 ms or less from one pass's time here, and
  the measurement is owed (§9.28); it needs a level with all three
  maps active.
- **Beside M5.** M5 closed at 24.9 ms for this play unlit. It is 32.3
  now: the finish every material became in step 2 is most of it (32 ms
  measured then), and the wider light block and the sun's further maps
  the rest. A cheaper finish shader is the first thing owed after
  M5.1; the scene pass, 16 ms unlit and 23.5 lit, is where the time
  is.
- **Showing a frame** costs about 11.4 ms in every run (13 at the 95th
  percentile), lit or not:
  2.2 ms to copy, 0.9 to read, 5.2 to write to the compositor and 4.9
  waiting for its answer. That is M5's shared-surface work, not M5.1's.
- **Still owed from §9.22's list:** M4's play at 1080p three times;
  three sun passes in a wide level; `fresco_3d::sprayed` under 2 ms; a
  notice when another app holds the GPU; the package index's signature
  for `ludus-guest-pkgs.py`; `LUDUS_ONLY_TESTS` run once in a guest.
  The module of these runs lacks the driver's later handover wipe and
  address-range limit: they say nothing about isolation, and since
  those add work when the GPU changes hands, the times may be slightly
  higher on today's driver. They were not rerun on it.

### 9.31 After M5.1: a cheaper scene pass

M5.1 left the scene pass at 16 ms unlit and 23.5 ms lit at 1080p on the
iGPU (§9.30). What is cut, in the order done; each cut leaves the
picture as it was, which the reference tests hold it to.

- **A finish reads only the textures it names.** The stage for a
  finish with any texture read all of base colour, measures, occlusion
  and glow at the level each asked for, and a texture the finish does
  not name is the one white texel: three reads, three sizes and three
  logarithms a pixel for the yard's ground, which names a base colour
  alone and covers most of the screen. The finish's numbers now say
  which it names (the block's fourth row), and the stage reads no
  other; white times anything is the same number, so not a pixel
  changes. Finishes alike in everything but which textures they name
  no longer share their sixty-four bytes. llvmpipe: M1 27 of 27, M2 22
  of 22. Not yet timed on the iGPU.
- **A probe, to find where the time goes.** The iGPU has no profiler:
  a boot can time a pass and nothing finer (the driver side's word).
  So a renderer told to probe (`Renderer::probe`, `PROBES`) draws runs
  of twenty frames, each run with one of eight sets of fragment
  stages, and keeps every scene pass's time: the whole stage; without
  the sun's shadow maps; without the lights; without the spots' shadow
  maps; with plain diffuse in place of a finish's formula; without a
  finish's textures; without the encoding of the shown colour; and
  with nothing but one colour written. The differences from the whole
  are what each part costs. The formula is worked for the sun, the sky
  and every light, so its figure is read beside the lights'.
  - *The game pays nothing for it.* A part is left out when the stage
    is compiled (`LEFT_OUT` in `scene.frag`), not by a branch: the
    whole arm is the shipping stages themselves, all 27 of them byte
    for byte what they were before there was a probe, so there is no
    overhead to measure. The others are made by `PROBE=1
    shaders/build.sh` alone, into `shaders/probe/1` to `7`; any other
    build removes them, and a worker told to probe without them ends.
  - *One still view.* The first scene drawn once the probe begins (the
    151st in a worker) is the one drawn from then on, whatever the game
    sends, so every arm shades the same pixels.
  - *Settling is measured.* The worker prints all twenty times of every
    run (`probe-run N ARM us ...`), and `scripts/ludus-probe-report.py`
    finds from which frame on a run is typically within 3% of its
    settled time, and leaves out what comes before.
  - *No arm is favoured by when it runs.* Every other round of the
    eight goes backwards (`probe_arm`), so a machine that warms through
    the play adds alike to all; the report reads whole pairs of rounds
    only, refuses fewer than four rounds, and prints the whole stage's
    time round by round.
  - *What it does not time.* A still scene uploads nothing after its
    first frame; the figures are the scene pass's alone.
  - *Only a gate's switch starts it.* `LUDUS_SCENE_PROBE=1` (with the
    big play and `LUDUS_READBACK_COMPARE=2`) puts the stages and the
    big play's extent, as `scene-probe`, in the worker's bundle, and
    the play lasts 1,800 steps in place of 600. Only a worker of that
    extent probes, so the gate's other plays are as ever. The M1 check
    holds that no other script writes that file. A probing play's
    pictures are wrong on purpose.
  - The test
    `a_probing_renderer_leaves_each_part_out_in_turn_and_no_other_renderer_does`
    holds the whole arm's frames to the usual frame bit for bit, before
    and after every other arm (two rounds, there and back), each other arm to changing at least 500
    pixels of a scene that has that part, and the view to standing
    still while the scene it is given moves.
- **What the probe found** (igpu-49, 2026-12-27, `ff54b00a`, 13 host and
  57 guest checks; the lit yard at 1080p, eight runs of each part, the
  runs of a part within 0.15 ms of each other, no settling; module
  58d04f00, which is not main's driver). The scene pass, 22.8 ms:

  | Left out | Costs |
  |---|---|
  | the lights (a lamp and a spot) | 8.5 ms |
  | of that, the spot's shadow map | 3.0 ms |
  | everything but one colour written | 17.1 ms, so 5.7 ms remain |
  | the finish's formula, for every light, the sun and the sky | 3.7 ms |
  | the sun's shadow maps | 1.5 ms |
  | the encoding of the shown colour | 1.5 ms |
  | a finish's textures | 0.9 ms |

- **A light that sends nothing is passed over first.** A pixel outside
  a spot's cone, or turned from a light, still looked the spot's shadow
  map up and worked the whole formula, to add zero. It is now asked
  first whether anything arrives, then whether the surface faces it, and
  last whether something hides it. The cells' table is read as packed
  bytes, its first texel the count and three numbers, so a cell of up to
  three lights is one read where it was two. Each light is added
  straight into the pixel's sum.
- **A frame that is only shown keeps one target of three.** The pass
  cleared and wrote the colour (16 bytes a pixel), the visibility (8)
  and the shown colour (4), and a shown frame reads one of them: the
  shown colour, or the colour where a show pass follows for something
  blended. The other two are now neither cleared, written nor stored
  (`Kept` in `vulkan.rs`: two more render passes that differ in what
  they load and store alone, and pipelines with the other targets
  masked, each made when first drawn with). And where a show pass
  follows, the scene's stages leave the encoding to it (the fourth
  number of the frame's `forward`). A check still keeps all three.
  `every_kind_of_surface_is_shown_as_a_check_draws_it` holds each kind
  of surface to the frame a check draws, within a rounding step.
  Masking targets unlike each other is Vulkan's `independentBlend`,
  which the renderer now asks for; the validation layer found that its
  blended pipelines had needed it all along. A device without it keeps
  all three targets (our CPU backend does not name it, so its shown
  frames are drawn as before). The show pass is refused if its set names
  a target such a pass does not keep. A game's own stage has no part in
  leaving the encoding out: its block does not hold the number.
- Registers a pixel on the iGPU after both: a finish with textures 112
  (126 before), without 100 (124), a plain surface 84 (108); fewer
  registers let it shade more pixels at once.
- **Timed on the iGPU** (27 December 2026, `bcabfc8e`, all three cuts;
  the play, module, host and command of §9.30; evidence `igpu-50` to
  `igpu-54`). Every boot passed every check, and in igpu-50 all 36
  reference tests ran on the iGPU, the first time cuts two and three
  drew there. Milliseconds, of about 475 frames a play:

  | Boot | Yard | Frame, median (95th, 99th) | Draw, 95th | Show, 95th | Scene pass | Shadow pass, passes |
  |---|---|---|---|---|---|---|
  | igpu-50 | lit | 33.9 (36.2, 45.3) | 23.5 | 12.9 | 17.0 | 1.03, 1,036 |
  | igpu-51 | lit | 33.0 (34.7, 36.3) | 22.4 | 12.7 | 16.2 | 0.97, 1,030 |
  | igpu-52 | lit | 33.0 (34.7, 37.3) | 22.5 | 12.8 | 16.2 | 0.96, 1,045 |
  | igpu-53 | unlit | 28.4 (30.2, 32.4) | 18.0 | 12.6 | 12.1 | 1.63, 552 |
  | igpu-54 | unlit | 28.4 (30.6, 34.6) | 18.0 | 12.7 | 12.1 | 1.63, 553 |

  Lit, a median frame went from 40.0 to 33.0 ms and the scene pass from
  23.5 to 16.2; unlit, from 32.3 to 28.4 and from 16.0 to 12.1. The lights
  now add about 4.6 ms a frame where they added 7.8. What each cut gave is
  not told apart: they were timed together, as what a player gets.
- **What the timing lacks.** The unlit arm has two runs, not three:
  igpu-55 was not booted, since the host's load stayed above 1.0. That
  was another job, a compile test of at most about one core, which ran
  beside igpu-51 to igpu-54 as well (the load was at most 1.0 before
  each boot, so by §9.30's rule they count). Such company makes a frame
  slower, not faster; runs of one kind agree to 0.3 ms. The big play
  saves no picture: that a lit frame is right rests on the reference
  tests, not on this play. The module is not main's driver.
- **One frame got worse.** The longest frame of a play is 718 to 739 ms
  where it was 543 to 563 (igpu-44, igpu-46 to 48), all of it in the
  draw. igpu-56 to 59 (§9.32) name it with the worker's `longest-draws`
  line: a play's first frame takes 694 to 704 ms and makes 12 pipelines,
  and its second 120 to 126 ms and makes the 9 that keep one target; no
  later frame makes any (§9.33).
- **Where the time is now.** Of 28.4 ms unlit: the scene pass 12.1, the
  shadow passes about 1.9, and showing the frame 11.3, which no shader
  touches (§9.32).
- `LUDUS_SHADERS_SIZES=1` with `examples/igpu_shaders.rs` prints each
  fragment shader's machine code size and registers a pixel for the
  iGPU: `scene.frag` 2,710 words and 108 registers, a finish with no
  texture 3,574 and 124, with textures 5,499 and 126. Size is not time,
  but 124 registers a pixel is worth the driver side's eye. With a part
  left out, the finish with textures comes to: no lights 3,535 words and
  86 registers; no spots' shadow maps 4,669 and 94; no formula 4,487 and
  116; no encoding 5,235 and 116; no sun maps 4,981 and 124; no textures
  4,384 and 124. All 111 stages, the probe's 84 among them, are taken by
  the iGPU's compiler.

### 9.32 Showing a frame through shared memory

Of 28.4 ms a frame unlit at 1080p on the iGPU, 11.3 went to handing it to
the compositor: 1.1 copying the 8.3 MB twice in the worker, 5.2 writing
them down the socket, 4.9 waiting for the compositor to have taken them.
The end of this road is the shared GPU surface
([igpu-frame-readback.md](../design/igpu-frame-readback.md), Option A),
where no pixel crosses the processor. It needs work in the executor, the
driver's client library and `frescod`, and `frescod` drawing on the same
GPU. This step needs none of that, helps on every device, and is the
path a game falls back to where a surface cannot be shared.

- **The worker** (`ludus-render::shared`, `display`) makes two memory
  objects of a frame's size, sealed against shrinking, growing and any
  further seal (not against writing: they are written again), and maps
  each once. A frame is written into the one the compositor does not
  have, and its number, not its bytes, goes down the socket
  (`OP_SLOT_SET_SHM`). The worker then draws the next frame at once. It
  waits only when both objects are out, at most `WAIT` (10 s), and then
  gives the window up. Never more than two frames are on their way, so a
  slow compositor still slows the worker.
- **One copy is left in the worker**, from the device's read into the
  object. Writing the read straight there would save about half a
  millisecond and needs `Device::read_shown` to take a slice.
- **The compositor's answer to the first frame decides the way.** It gives
  the object back before it answers what was sent after it. If it did not,
  or no such memory can be made here, frames go down the socket as they
  did before. The worker's log says once which way it took.
- **`frescod`** checks size and seals as before, copies the frame into its
  own memory, and then gives the object back. If this client already has
  this slot bound in this window with the same size and format, the copy
  replaces the texture's texels (`EnvelopeFrontend::update_whole_slot`):
  no hash and nothing kept. Anything else sets the texture the old way.
  Peregrinus's shared frames
  will gain the same once a runtime turns them on
  (`FrescoBridge::set_shm_slots`; only its tests do today).
- **Nothing is shared by hash after that.** Renderers keep textures by slot
  number and use a hash only to find a blob's bytes at upload, so
  replacing a slot's texels cannot change another slot that was set from
  the same blob. A build that records (`fenestra-record`) sends every
  shared frame the old way, so a recording holds all of them.
- **Slot numbers are one client's.** Below the frontend a texture is known
  by its slot number alone, without a window. The shipped `frescod` gives
  each client connection a renderer, and so a frontend, of its own
  ([fresco-f4-split.md](fresco-f4-split.md)), so one client's numbers never
  meet another's. They do meet between clients drawn in `frescod` itself:
  every client in the development modes a shipped `frescod` refuses, and
  those on the window manager's own socket. Two windows of one client share
  its numbers.
- **Only the newest waits.** A whole texture drops the updates of its slot
  not yet drawn, and `FRESCOD_FRAME_STATS` counts them (`passed-over`).
  Setting a texture now drops them too: before, an update sent before a
  new texture was drawn over it.
- **What a jailed worker may do** does not change: `shm_open2` is in the
  base system-call class and descriptors already cross this connection.
- **Held to:** a frame is never written into an object the compositor has
  not given back; giving back a frame never sent, twice, or for another
  slot ends the window; so does a compositor that gives none back; memory
  of the wrong size or without its seals is refused, for the first frame
  and for later ones. The jailed gate has a check that both launched plays
  used shared memory (one more than before: 57 in the guest unlit, 58 lit,
  without the reference tests).
- **Timed on the iGPU** (28 December 2026, `82eddd25`; the play, module,
  host and command of §9.31; evidence
  `~/atrium-vm/evidence/ludus-2026-12-28/igpu-56` to `igpu-59`). Every boot
  passed every check, 13 on the host and 58 lit or 57 unlit in the guest,
  and every worker used shared memory. The host's load before a boot was
  0.30 to 0.66. Milliseconds, of about 475 frames a play:

  | Boot | Yard | Frame, median (95th, 99th) | Draw, median | Show, median (95th) | Scene pass |
  |---|---|---|---|---|---|
  | igpu-51, before | lit | 33.0 (34.7, 36.3) | 21.5 | 11.4 (12.7) | 16.2 |
  | igpu-56 | lit | 22.2 (23.5, 24.3) | 21.7 | 0.35 (1.8) | 16.4 |
  | igpu-57 | lit | 22.4 (23.7, 24.3) | 21.9 | 0.35 (1.8) | 16.4 |
  | igpu-53, before | unlit | 28.4 (30.2, 32.4) | 17.0 | 11.3 (12.6) | 12.1 |
  | igpu-58 | unlit | 18.0 (19.6, 20.8) | 17.5 | 0.35 (1.8) | 12.3 |
  | igpu-59 | unlit | 18.5 (19.7, 20.4) | 18.1 | 0.35 (1.9) | 12.8 |

  The worker's frame time is 10 to 11 ms less, lit or not, and under M5's
  24.9 ms in both yards. That is not like for like with M5: its time held
  the wait for `frescod` to take the frame, and these no longer hold any of
  `frescod`'s work. What is on screen depends on `frescod` keeping up, and
  how long a frame takes from the worker to the screen was not measured.
  That it keeps up is likely: the worker's own `hand-over-us` line, which
  gives the 10th percentile, median and 90th (the play's lines give the
  median, 95th and 99th), has a wait of 0 for a free object at all three.
  The same line gives a copy of 0.31 ms and messages of 0.015, both
  medians; the messages take 1.4 at the 90th percentile. Two runs an arm,
  not three. The commit also holds main's newer shader compiler, and
  drawing is 0.2 to 1 ms slower than before, not told apart: the next
  timing boot should run one arm with the old compiler.

### 9.33 A level is on show before its first step

The first frame of a play on the iGPU took 0.7 s and its second 0.12 s,
because the device's pipelines were made in them (§9.31). Making one
compiles its shaders for the GPU, 20 to 55 ms for a scene's fragment stage
on the build host. The yard waited for its level's first frame before it
began, so the 0.7 s was a longer start and not a stutter; the 0.12 s was
in the play. A game that did not wait had both in its play.

- **A pipeline is made when it is first drawn with.** `create_pipeline`
  checks the description and makes the shader modules, and a device that
  will not take a stage's SPIR-V refuses there. `Vulkan` makes the
  pipeline itself
  when a pass first uses it, for the targets that pass keeps. Before, each
  was made at once for a check's targets, and again for a shown frame's; a
  shown play drew with none of the first. A renderer that has drawn
  nothing has made nothing. So a device that cannot compile a stage now
  says so when the stage is first drawn with, and never for one no level
  uses. That ends the worker, and its log says what was to be drawn with
  it and, for a game's own stage, the stage's hash. `igpu_shaders` compiles
  every one of the renderer's before a boot.
- **A scene's first frame makes what its later frames need.**
  `Device::make_ready` names what the frame itself may not draw with: each
  emitter's blending before its first particle, and the shadow pipeline of
  each thing that casts, though it stands outside the map today.
- **A scene with an emitter always ends in the show pass**, with a live
  particle or without. Before, the first particle changed which targets
  the pass keeps, and so every pipeline in the scene. A frame with no
  particle now pays for one full-screen triangle; its bytes differ from
  the scene's without the emitter by at most one step of 255. The
  reference tests compare the colour the show pass reads, which does not
  change, and hold the shown bytes to that one step.
- **`SETTLE`** (op 11) asks the worker to draw the newest accepted version
  if it has not, and answers the version on show.
  `ludus::Game::settle` sends what is staged and waits for that answer; no
  step runs. The channel is its one owner's, as for every request. The
  game waits at most 75 s: less than the 90 s after which a worker counts
  as gone, and more than the 60 s the driver holds a client back after a
  reset; the two change together. Then it ends, saying that the scene was
  never shown. A frame the
  renderer refuses is not waited for: the last one stays, the worker's log
  says why, and the jailed gate fails on that line. The first
  `Game::frame` does it unasked, so what a game adds
  to its level between `open` and its first frame is on show before the
  first step. That costs 10 bytes, and one version if anything was added.
  A game that builds a second level calls it again.
- **Still made in a frame**: what a play adds that its level had none of,
  such as a first finish, a new stage, or the first emitter, which also
  changes the targets kept. A game puts one in its level, or calls
  `settle` where a pause does no harm.
- **Held to**: a renderer test counts pipelines (none before a frame, two
  for a plain scene, none for the first particles); a game test sees, in
  the first step, the level and what was added to it on show.
- **Timed on the iGPU** (28 December 2026, `14e0b34e1`; the play, module,
  host and command of §9.32; evidence
  `~/atrium-vm/evidence/ludus-2026-12-28/igpu-60` and `igpu-61`). Both
  boots passed every check, 13 on the host and 58 lit or 57 unlit in the
  guest. The host's load before a boot was 0.89 and 0.74. The guest ran
  FreeBSD's ULE scheduler, not Laminar. One run an arm. Milliseconds, with
  the pipelines made in the frame:

  | Play | Runs | First frame | Second frame |
  |---|---|---|---|
  | big, before | igpu-56 to 59 | 694 to 704, 12 | 120 to 126, 9 |
  | big, lit | igpu-60 | 382, 6 | 150, 8 |
  | big, unlit | igpu-61 | 374, 6 | 145, 8 |
  | small, launched, before | igpu-56 to 59 | 637 to 666, 9 | about 2, 0 |
  | small, launched | igpu-60, 61 | 278 to 312, 3 | about 2, 0 |

  The big play settles twice before its first step: once as opened, and
  once with the crates and the fountain the yard adds. So both of its slow
  frames are now part of the start, 0.52 to 0.53 s in all where they took
  0.82, and the second is no longer in the play. A yard that did not ask
  for its device bytes before adding them would settle once. No pipeline
  shows in any later frame listed. The median frame did not change: 21.8 ms
  lit (22.2 and 22.4 before) and 17.6 unlit (18.0 and 18.5).
- **One slow frame was left in the play.** Around frame 400 of the big
  play one frame took 36 to 101 ms, in all six boots (igpu-56 to 61), and
  made no pipeline. By then a thing had fallen so far off the yard that
  one map no longer held everything placed, so the renderer took up the
  sun's second map (§9.28) and made it there and then: in igpu-60 and 61
  the executor makes a second 4096 shadow map at about that time.
- **A further map is made before it is drawn with.** It is made in the
  first frame in which something seen lies past where the map before
  fades out, though that map may still hold all of it; and in a frame
  that brings a mesh to the device, when anything placed does, seen or
  not. It is drawn empty once. A level all within 18 m of the eye still
  has one map, and one that reaches to 54 m has two: 64 MiB each at a
  side of 4096. They count against the worker's device memory: three maps
  and the targets of a 1080p frame are about 260 MiB of the 1 GiB the
  broker mints with. A map is now drawn only where the eye sees something past
  the map before; until now a thing fallen out of sight was enough. Still
  made in the play: a map for what comes into sight at a distance the
  level did not hold when its last mesh came; the worker's log names that
  frame.
  `a_further_map_of_the_sun_is_made_with_the_level_and_not_when_something_falls_away`
  holds it, and fails on the renderer before.
- **Timed on the iGPU** (28 December 2026, `c9228b2ad`; igpu-60's play,
  module, host and command; evidence `igpu-62`; one run, lit). Every
  check passed, 13 on the host and 58 in the guest. The executor makes
  both 4096 maps as the play opens, the worker's log names none made
  later, and the longest frame after the two settled ones takes 24.7 ms
  to draw, against a median of 23.1; it took 63.4 in igpu-60. The start
  costs a little more: the big play's settled frames 0.56 s (0.53 in
  igpu-60), and a small play's first frame 0.35 to 0.47 s (0.28 to 0.31),
  since the small yard reaches past 18 m too.
- **That run was slower throughout, and the second map is not why.** The
  big play's median frame in igpu-62 took 23.6 ms, its scene pass 17.5,
  and the small plays on the iGPU were 4 to 13% slower than in igpu-60.
  Two boots on a quiet host the same day compared the same two builds
  again, 15 minutes apart (igpu-63 with the map made at the start,
  igpu-64 without; both passed every check, 13 and 58). Medians in
  milliseconds, one run each:

  | Run | Build | Frame | Scene pass | Small play, launched | Longest later draw |
  |---|---|---|---|---|---|
  | igpu-60 | before, `14e0b34e1` | 21.8 | 16.2 | 1.75 | 63.4 |
  | igpu-62 | map at the start, `c9228b2ad` | 23.6 | 17.5 | 1.98 | 24.7 |
  | igpu-63 | map at the start, `c9228b2ad` | 22.3 | 16.3 | 1.74 | 23.8 |
  | igpu-64 | before, `14e0b34e1` | 22.2 | 16.3 | 1.74 | 39.7 |

  The build that was slow in igpu-62 ran at the old build's speed in
  igpu-63, so the slowdown belonged to that boot. What slowed it is not
  known: no log records the GPU's clock. The slow frame in the play came
  back with the old build and stayed away with the new one.
- **What the map costs is at the start.** The big play's two settled
  frames take 0.56 s with it (igpu-62 and 63) and 0.53 without (igpu-60
  and 64). The play on the CPU renderer pays more: its first frame took
  0.45 and 0.46 s with it, 0.29 and 0.27 without.

### 9.34 M6: a level editor in Artifex, the design

Accepted by Shankar as recommended on 2026-12-28 (D15 to D18, §11). Today a
level is a whole glTF scene out of Blender, with bodies and looks written
into its extras by hand, and to see a change one exports, cooks and starts
the game again. M6 gives placing, lighting and tuning a home beside the
game's code. It does not replace Blender.

- **A level is a text file** (D15), `level.toml`: pieces of glTF files by
  name, where each stands, its body, its material's changes, lights, the
  view, and values the game's code reads by name. It can be compared and
  merged like code. The cooker turns it into the index of §7, so a game
  runs what it runs today.
- **The Level view is part of Artifex** (D16). It gets its scene from
  limend as a game does, and the scene worker draws it with the game's own
  renderer: what is seen while editing is what the game shows. The view
  cannot draw over the scene's slot, so the handles of a chosen piece are
  drawn by the worker, as part of the scene.
- **Meshes, UVs, skeletons and animation stay in Blender** (D17).
- **Play starts the real game** (D18) as Artifex's Run starts any app, in
  its own jails and window. The editor follows it over the project's
  inspect socket: it shows where things are and sends a changed value.

| Step | What | Its check |
|---|---|---|
| 1 | The mouse and the keys in the 3D view, and what lies under a point (§9.35) | A click in a guest names the right thing; the reference renderer agrees at every point of a grid |
| 2 | The level file (crate `ludus-level`) and named values | A level written by hand cooks to the index the glTF scene of the same level cooks to |
| 3 | `cargo atrium new game`, cooking in the build, Run | A new project runs in a guest from Artifex's Run |
| 4 | The Level view: open a level, look around, choose a piece | The view's picture is the game's |
| 5 | Placing: handles, snapping, undo | Each edit undone gives back the same file, byte for byte |
| 6 | Properties: bodies, materials, lights, values | An edit in the panel is the edit in the text |
| 7 | Live play: values changed in a running game | A changed value is seen in the game in the next frame |

Each step goes to main on Shankar's word.

### 9.35 M6, step 1 as built: the mouse in the 3D view

The scene in a game's window is a window of the scene worker's (§9.7), so
the compositor sends the pointer over it to the worker, and after a click
there the keys too. The worker threw both away: a game had no mouse in its
3D view, and a player who clicked the scene took the keys from the game.
Now the worker passes them on, and answers what lies at a point.

**Telling of input.** Two forms of one record, `INPUT` (op 12):

- An owner asks once, with a reply. The reply is the picture's size in
  pixels. A worker without a window answers `unsupported` and the scene is
  as it was.
- The reply lets the worker send **one** batch: an `INPUT` message without
  flags, 1 to 64 events of 16 bytes. An owner that has taken a batch sends
  an empty one-way `INPUT`, which lets the next one come. So an owner that
  never asked is sent nothing, neither side can fill the other's channel,
  and a batch nobody let come ends the client as a protocol error.
- An event is the pointer's place, a button, the wheel, a key by its HID
  usage, the keys coming to the scene or leaving it, or *lost*. Places are
  in the picture's pixels, whatever the window's size and scale. Dragged out
  of the window with a button held, the pointer has a place outside the
  picture.
- The worker keeps at most 256 events for a slow owner. Moves that follow
  each other are one, the last. When it is full it is emptied and *lost* is
  told first, so that the owner lets go of what it thinks is held.
- **The activation tokens** that come with a press or a key are not passed
  on. They are the worker's window's, and the worker has no use for them:
  a game opens a link or takes a paste from a press in its own window.

What the owner learns is what the player did in a window embedded in its
own, with its keys. It learns nothing of other windows. That holds because a
worker serves one owner for its whole life and opens one window, for that
owner: **a worker must never show a window for another owner.** The
compositor sends a window nothing while the seat is locked; the worker does
not rely on it, and drops what is typed or clicked while its window is
hidden, telling the owner *lost*.

The worker now waits on the compositor's connection as well as the owner's,
so it also follows a new window size while nothing moves. If its window goes
while no frame is due it serves on, and the next frame ends it, as before:
a game closing its window may still leave in order.

**What lies at a point.** `PICK` (op 13) takes a point of the picture and
answers with the scene version, the node there, the row if it is a batch,
and the distance from the eye. It is answered on the CPU from the scene last
accepted, by the ray and the triangle test of the reference renderer
(`Session::pick`), with each mesh's box tested first so that one ray needs
no hierarchy. A cut-out surface is passed through where it is cut away, and
a blended one where it is wholly clear; elsewhere a pane is what is picked,
where `primary_at` looks through it: `primary_at` is what the renderer's
opaque pass is checked against, and a person who clicks a window pane means
the pane. Particles are nothing. On a 4-core cloud host, busy with a
build (not a product number), a pick took 0.7 ms among 10,000 rows of a
batch and 8 ms, 17 at most, with the ray through 917,504 triangles; the
worker draws nothing meanwhile, so `Game::pick` refuses a seventeenth pick
between two frames. A worker whose window has gone answers `unavailable`. A question that cannot be answered
leaves the scene as it was.

**In the runtime.** `Game::listen` asks, `Game::hear` takes what has come
into `Input` (the pointer, its buttons, and the events of the frame), and
`Game::pick` gives the entity: a model, a batch's row or a rig. The yard
listens when it has a window. Its keys work on after a click in the scene,
and it says what was clicked (`clicked X Y NAME`). When the keys leave both
of its windows it lets go of what the player held.

**Limits.** The worker and `ludus-scene` must be of the same build or
later than this step: an older worker takes the question for a damaged
record. The worker reads input between frames, so an event waits for the
frame being drawn. There is no pointer lock (a view turned by the mouse
without end) and no pointer shape; both need the compositor.

**Checked** on 2026-12-28 at `5e2165af6`, on the CPU backend of Atrium's
own driver: M1 33 of 33, M2 23 of 23. The jailed game in a guest
(`cloud-vm.sh test ludus-show`) passed whole at `ac27a621f`, which has step
2 in it too: 16 checks in the guest, 10 in all. The second game was told
`crate-a` for a click in its scene, then the key after it. That guest was on
software Vaahana in a cloud container, drawn by llvmpipe. No guest on a
machine with KVM or a GPU has run this step.

**A guest in the cloud** needs four things a ready one has had since
earlier: the platform (`cloud-vm.sh setup`), `allow_rctl = true` under
`[resource_control]` in its `/etc/atrium/jaild.policy.toml`, the interface
fonts (`scripts/vm-fonts.sh`), and `VAAHANA_EXTRA="--cpu max,-avx2"` until
Vaahana's software processor has the gather instructions llvmpipe uses. The
jail gate names the second and the third when they are missing. A run takes
about six minutes on four cores, the platform's build before it ten.

### 9.36 M6, step 2 as built: the level file

A level is `level.toml`, read by the crate `ludus-level` and cooked by
`ludus-cook LEVEL.toml OUT` into the bundle of §4.4. The crate's own page
shows every key. The yard is written as one in
`ludus-cook/fixtures/yard.toml`.

- **A piece** has a name, a glTF file beside the level, and a node of it.
  The node keeps the turn and the size it has in its file, so it looks as it
  does in Blender; the level's `scale`, then its `turn`, are done to that,
  and its origin is put at `at`. Where it stood in its file counts for
  nothing, so a file can hold a shelf of parts. Without a node the piece is
  the file's whole scene. The game finds the piece by its name; what stands
  under the node is `piece/its own name`.
- **Bodies** come from the file's extras unless the level says one, or
  `body = "none"`. **Materials** are changed by their names in the file,
  for one piece; pieces with the same change share the material.
- **A skeleton** is placed with its piece: each piece of a rig has a skin
  of its own, and its clips are cooked for where it stands. The skeleton and
  its mesh must be under the node named, as Blender's armature has them.
- **The view, the sky and the sun are the level's.** A camera or a sun in a
  piece's file is left out, and the report says so. A lamp in a piece comes
  with it.
- **Angles are degrees, light is watts,** lengths are metres. A turn is
  about z first, then x, then y: tilt, then heading.
- **`[values]`** are numbers, true or false, text, or two to four numbers.
  They go into the index after the lights (flag 64), and the game reads them
  by name and kind: `game.values().number("push")`. One that is missing or of
  another kind is an error that says which, never a number made up.
- **What is refused:** a key that is not known (a slip in a name would
  otherwise do nothing), a path that climbs out of the level's directory, two
  things of one name, a change to a material the piece does not have, more lights than
  a scene holds. A mistake in the text is told with its line, one of sense
  with the name of the piece.

**Whose level.** The cooker trusts the level's author with the files it
runs beside: a symbolic link in the level's directory is followed wherever it
leads. Before it cooks a level from anyone but the game's author (a mod), it
must open each file without following links.

**Checked.** The yard written by hand has the same models, meshes,
materials and stages as its glTF scene, and the same placements, view, sun
and lights to rounding; played, the ball ends in the same place and no pixel
of the last frame differs (llvmpipe). A glTF scene cooks to the same bytes
as before this step (four fixtures). No game links the level's reader (M2
gate, 24 items).

**Not in it.** A piece cannot stand in another piece, and there are no
values for one piece alone; both can be added to the format when the editor
(steps 4 to 6) or a game needs them. `cargo atrium` does not cook a level
yet: step 3.

### 9.37 M6, step 3: a new game from a template (as built)

`cargo atrium new my-game --template game` makes a project that Artifex's
Run starts as it is: a floor, a ball, three crates, the arrow keys.

**The game's shell is the engine's** (`ludus::play`). `play(&Settings,
rules)` reads the level at `assets/level` in the bundle, opens the window,
asks limend for the scene, gives `rules` the opened `Game` to add its
systems to, and runs by the wall clock until the player closes the window.
The scene fills the window and follows its size. `Window` and `Player` are
public beside it: the yard, whose gates need scripts of input, holds and
dumps, runs its own loop on them and keeps only those. `Player` holds one
rule worth stating: a button held at the window stays held when a click
moves the keys to the scene, and is let go when the keys are at neither.

**The template** (`sdk/templates/game/`): `level.toml`, `art/pieces.gltf`
(text, written by `sdk/templates/make-game-pieces.py`), `src/main.rs`,
`src/rules.rs`, and an `atrium.toml` with a window, the `scene` embed and
nothing else. A game that derives `Resource` or `Component` names
`bevy_ecs` in its own `Cargo.toml`, because the derive writes its code for
the crate the game depends on; the version must be the engine's.

**Cooking** (`cargo-atrium`, `level.rs`). A project with a `level.toml`
beside its `atrium.toml` has it cooked by `run` and by `bundle` into
`assets/level/`, which a bundle carries like any asset. The cooker is its
own program, `ludus-cook`, taken from `$LUDUS_COOK`, else from beside
`cargo-atrium`, else from `PATH`; the Rust layer ships it there. It cooks
into `assets/.level.new`, which takes the old level's place when it is
whole. A level that does not cook fails the build in the cooker's own words
and leaves the last good one.

**Run** (`portcullisd`, `dev.rs`). Run used to take a project's manifest,
its programs and their libraries, and no other file, so a game would have
started without its level. It now takes the project's `assets/` by the rule
`bundle` has (`portcullis_toml::assets`: plain files, no links, plain names,
4,096 files, 512 folders, 256 MB; names that start with a dot stay behind).
This is for every app, not games alone. Each thing is opened once, beneath
the folder before it, and judged by its descriptor, since the workspace can
change it meanwhile. No open waits any more: a named pipe where a file
belongs used to hold the Run until someone wrote to it. One Run is read and
installed at a time, because each holds its project's files in memory.

The SDK registry offers `ludus`; what it reaches comes along.

**Checks.** On the host, in the M2 gate (26 items): the template's level
cooks without a remark and its rules, played by script, roll the ball off
the edge and put it back; and a project is made, built, cooked and handed to
a stand-in for `atrium-run` by `cargo-atrium` alone. `cargo-atrium`'s own
tests cover a refused level and a link in place of `assets/`. In a guest,
`cloud-vm.sh test ludus-launch` puts such a project in a workspace, Runs it
from the person's command line, and judges the screen: passed 2026-12-28 in
a cloud guest at `67c20b78d`, 32 checks in the guest and 12 around it. The
game and its worker each had a jail and a user of their own, limend gave the
`dev.` app its scene without more being asked, and the ball rolled off the
far edge and came back while the up arrow was held.

**Left out**: the press that Artifex's Run asks for is not in that check.
`recipes/org.atrium.system.sdk-tools` builds `ludus-cook` beside
`cargo-atrium`; the recipe is checked, and no package has been built by it.

### 9.38 M6, step 4: the Level view in Artifex (as built)

A project with a `level.toml` has a **Level** entry in Artifex's strip: its
pieces and lights in a list, its picture beside it, and what the file says
of the chosen one with a button to its line. It showed and did not change until steps 5 and 6 (§9.39, §9.40).

**The picture is the game's.** The crate `ludus-edit` opens the cooked level
with `ludus::Game` as a game does and then never runs a step: `Game::show`
sends what changed and calls no system of the game's or the simulation's,
so a ball that hangs over the floor stays there. `Editor` holds an eye that
turns about a point (right drag turns, middle or Shift with right slides,
the wheel comes nearer, F looks at the whole of what is chosen, Home goes
back to the level's own view) and what is chosen, by a click (the worker's
PICK) or by name; Escape chooses nothing. A piece is chosen whole: a model
belongs to the longest piece name that is its name or stands before a slash
in it. The chosen one has the twelve edges of its box in glowing bars, which
are blended so that they cast no shadow, and which a click passes over. When
nothing is chosen the marks leave no pixel behind.

**What crosses from the workspace.** The workspace is not trusted, and its
programs may change the cooked level while it is read. `ludus_edit::take`
copies it into a folder of Artifex's own: every file opened beneath the
folder that is open already, one name at a time, so that no link leads
anywhere, no pipe waited for, sizes bounded by the index's and the scene's own limits, every file held
to the hash that names it. The scene worker is given that folder and never
the workspace's. Artifex parses `level.toml` and the scene index; no model
or picture format, which are the cooker's, in the workspace, and the
worker's, in its jail.

**In Artifex** (`artifex/app/src/level.rs`). Opening the view, or *Cook
again*, runs `cargo atrium level --json` in the workspace: the cook that
`run` and `bundle` do, by itself. Cooks take turns by a lock on `assets/`,
since a Run may cook at the same moment, and one that waits a minute for its
turn says so and gives up. A level that does not cook is told
in the cooker's words and the last picture stays. A thread of its own holds
a second limend connection and the `Editor`, because the scene's channel is
spoken to with waits that a window's loop cannot have; the window hands it
the slot's place and the person's choices. Every answer bears the number of
the request it is for, and the window drops those of a picture it has left.
The picture is made for the
place's size (at most 1920 by 1200) and keeps its pixels when the window
changes; the view follows the new shape, so nothing looks squeezed. The
picture ends when the view is left; the eye comes back with it. Anything of
Artifex's own that covers the view, like the palette, takes the picture away
while it is up, since a slot lies over its window. The manifest gained the
`scene` embed.

**Checks.** M2 gate, 28 items: the editor's picture equals the game's in
every pixel, and stays so while a game would have let the ball fall; clicks
choose the ball, two crates and the floor; the marks go without a trace; the
eye moves as said and comes home to the same pixels; a link, a pipe, a
folder, changed bytes and too much are refused by `take`. Artifex's own
tests cover the list, the engine's side and the slot.
In a guest (`cloud-vm.sh test ludus-launch`, jails 39 of 39 with seven new
checks, and a new judge of the pictures): Artifex, installed and jailed like
any app, offers the level of a new game's project, cooks it in the project's
workspace and shows it by a worker in a jail and as a user of its own; a
click on the ball in the picture chooses it and the bars round it are all
that changes in the picture; a level gone wrong is told in the cooker's words
over the picture that was there; with Artifex gone the worker goes too. That
run was in the cloud, on an emulated processor without a GPU, so it says
nothing of times; the first mark took it 7 s, for the shader that blended
things need is built then. Pressing Allow, by which a person gives Artifex a
workspace, is not part of it.

**Left out**: a change made to `level.toml` by another program is seen when
the view is opened or *Cook again* pressed. While the picture has the keys,
Artifex's own shortcuts do not hear them, as with a plugin's panel. A level
of thousands of pieces is listed without a search.

### 9.39 M6, step 5: placing (as built)

What is chosen in the Level view has handles, and dragging one changes the
piece's or light's `at`, `turn` or `scale` in `level.toml`.

**The text is the truth.** `ludus_level::place(text, name, placing)` answers
the edits, as ranges of bytes, that make the text say that placing. Only the
numbers that differ are written again, or a missing line added under the
name; comments, order and spacing stay. What the edits give is read again and
must differ from the level before in that one placing and in nothing else, or
the edit is refused. Artifex makes them as one change of its own open buffer
of the file, which it opens for this if need be, behind the view. So the
Level view and the code share one history, one drag is one step to undo, and
the file is written by a save and never by a drag. A file that another
program changed is read again while nothing here is unsaved; if something is,
a save is refused once with that said, and the person either saves again,
over the other's, or takes the file's text (*Read the file again* in the
palette), which Undo gives back. That holds for every file open in Artifex;
closing or running with such a file stops there too.

**The handles** (`ludus-edit/src/hand.rs`) are drawn by the worker like the
marks: glowing, blended, without a shadow, and the same size in the picture at any
distance. *Move* (W) has an arrow along each of the level's axes, *Turn* (E)
a ring about each, *Size* (R) a cube along each of the thing's own axes and
one for all three. The nearest handle under the pointer is taken before
what lies behind it. A drag goes in steps of 0.25 m, 15 degrees and 0.05 of
size; Ctrl held goes without them. Escape gives a drag back. An axis that
points at the eye can't be dragged along, since a pixel there is any
distance. A light can only be moved; a piece whose body is a ball keeps its
three sizes equal, as the cooker demands.

**What is shown.** While a thing is dragged its models are placed anew in
the scene, and nothing is cooked. After it the picture is arranged as the
text says, by the same way for a drag, an undo, a redo and a text the view
finds ahead of the cooked level. A placing that no turn and three sizes can
say (one piece sheared by another's) is refused. Ctrl+S, Ctrl+Z, Ctrl+Y and
Ctrl+Shift+Z work in the picture; the bar over it has the three tools and
undo, redo and save.

**Checks.** `ludus-level`: every placing of the test levels edited and undone
gives the same bytes. `ludus-edit`: a ball, a lamp and a tipped crate
dragged by the pointer are drawn as the same level cooked again from the
edited text draws them (up to 12 pixels of rounding), and undone the
picture is the first one exactly. Artifex: a drag, undo, redo, save and
refused placing through the engine, and a file changed meanwhile by another
program.
In a guest (`cloud-vm.sh test ludus-launch`): the ball dragged up by its
arrow with the seat's pointer stands three steps higher in the picture; saved,
one line of the file differs; undone and saved, the file is the same byte for
byte (jails 42 of 42, guest 13 of 13; in the cloud, on an emulated processor).

**Left out**: a thing dragged by itself instead of its handle, dropping it
onto what lies below, copying and removing (all four since: §9.42). Lights inside
a piece's own glTF file follow it only at the next cook. A handle inside a large thing is
hidden by it from some sides. Another program's change to an open
file is noticed when the file is opened, saved, listed or placed in, not at once.

### 9.40 M6, step 6: properties (as built)

Below the list, the Level view has a panel of what is said of the chosen
piece or light: place, turn, size, body and shape, and each of its materials;
a light's power, reach and cone. With nothing chosen it is the level's: sky,
sun, first view, and the values the game reads.

**An edit in the panel is the edit in the text.** `ludus_level::set(text, of,
changes)` answers the edit that gives keys other values, or takes them away.
Numbers that stay are not written again, and comments, order and spacing
stay. A missing key is added after the last one of its table, in the way the
table is written (an inline table, a table of its own, or dotted keys). The
text that comes of it is read again and must differ in those keys alone, or
it is refused, in the reader's words if it is no level. Keys that only make
sense together, a body and its shape, are one change. In Artifex it goes the
way of a drag (§9.39): the open buffer, one step to undo, the file written by
a save.

**The rows** (`artifex/app/src/properties.rs`). A press on a value makes it a
field. Enter takes what stands there, Escape leaves it, and whatever else is
pressed, in the window or in the picture, takes it first. A value that can't
be taken is told, and stays in the field to be put right; a save does not go
ahead without it. An emptied field takes the key out of the level, so
that the file's own holds again. Vectors and colours are typed as numbers; colours are
linear, as glTF's, with a patch of the colour beside them. Body, shape and
yes-or-no are switches. What the level doesn't say itself is fainter.
Ctrl+S, Ctrl+Z and Ctrl+Y work in the whole view, and in a field undo is the
field's.

**What the pieces' files say.** Artifex reads no glTF. The cook tells it:
`ludus-cook` writes `.surfaces.toml` beside a level's index, with the name of
each piece's materials, their place in the index and the file's own numbers.
A bundle leaves dot files out. `ludus_edit::take` reads it like the rest, as
something the workspace may have written: every name and number is checked, and
at most 4096 materials with names of up to 256 bytes are told of.

**The picture.** `Editor::arrange` shows more than placings now: lights,
sky, sun, first view and finishes, each made of the text as the cook makes them
(`ludus-edit/src/said.rs`). Pieces of one file share a cooked material, so a
piece whose finish differs from its cook gets one of its own the first time
(`Scene::finish`), and after that only its numbers are sent
(`Scene::set_finish`).

**Found on the way.** When the last spot that casts shadows stopped casting,
the renderer kept using its old shadow map: a light table without the part for
shadows left the last frame's part in the buffer. It is now cleared, and
`spots_that_cast_shadows_…` in `ludus-render` holds it. A worker whose game
leaves while an answer to it is under way ends quietly, as when it leaves between two.

**Checks.** `ludus-level`: 22 keys changed in a level written in every
way TOML has, each compared byte for byte with the change made by hand.
`ludus-edit`: a level whose text says other lights, sky, sun and finishes is
drawn as the same text cooked (up to 12 pixels of rounding), and undone is
the first picture exactly. Artifex: the rows, what they take and refuse, and
the field and switches pressed in a drawn window. In a guest
(`cloud-vm.sh test ludus-launch`): the ball's colour typed in the panel with the
seat's pointer and keys is blue in the picture; saved, those three numbers are all that
changed in the file; undone and saved, the file is the same byte for byte
(jails 44 of 44, guest 13 of 13; in the cloud, on an emulated processor).

**Left out.** Adding or removing a value, a sun, a first view, a spot's cone
or a piece (since: §9.42; a piece of new art is still typed in the text). A body, a shape, and the numbers of a surface
the title draws with its own stage are in the text at once and in the picture
after the next cook. Numbers are typed, not dragged, and there is no colour picker.

### 9.41 M6, step 7: live play (as built)

A game that Artifex's Run started is followed by Artifex while it plays: a
value changed in `level.toml` is felt in the game's next frame, and the picture
can show the game's things where they are now.

**The link** is the inspector's (dev-tools.md §3.6): a socket portcullisd puts
at the game's `ATRIUM_INSPECT_FD` for a Run and for nothing else, and frames of
`atrium-inspect`. Three are new for a game. It tells `Game`, its level's values
and the names of its things, when the level is open. It is asked `Value`, a name and
what that is now, and answers `Kept` with a reason only when it doesn't take
it. It is asked `Follow`, and then tells `Places`: all of its things once, and
after that those that moved, at most thirty times a second and never while the
editor has not taken the last telling.

**The game's side** is `ludus::live`, which `ludus::play` runs by itself. Only a
dev build looks for the socket, so a bundled game has no such door. It is read
before each frame. A value must be of the kind the level started with, so that code
that read it once can read it again: a number for a number, as many
numbers, text of a length a level may hold. Another kind, and a name the game
did not start with, wait for the next Run. A frame that can't be read ends the
link and not the game.

**A game reads its values when it needs them**, as `Res<Values>`, and doesn't keep
them; one that keeps a value has the old one until it is started again. The
template's `rules.rs` does so for `push`.

**Artifex's side.** Whatever changes the open `level.toml`, the panel, typing or an
undo, the values that differ from what the game has are sent on the next tick,
saved or not. A text that is no level at that moment sends nothing. What the game
keeps is told in the line of status. *Follow the game*, over the picture while the
game runs, puts each piece where the game has it (`Editor::follow`); nothing
can be dragged then, and what the text says meanwhile shows once the game is
left or ends. Ctrl+R runs the game from the Level view too, in the picture or
beside it, and the view stays: Run's question and output come up under it. While
the question stands the picture is away, because the compositor takes the press
that answers it only from a window that nothing covers, and the picture is a
window of its own. The game is the person's own code and still a peer: names, counts
and places are checked before they are used (`artifex/app/src/live.rs`).

**Checks.** `ludus/tests/template.rs`: the new project's own rules against a real
worker; a frame's push of the ball, the value sent, and the very next frame's push
is that much harder. `ludus-edit`: the followed picture is the game's own,
and left, the level's to the last bit. Artifex: each way to change a value
sends it once. In a guest (`cloud-vm.sh test ludus-launch`) Run is pressed in
Artifex, the ball is seen where the game has let it fall, and with `push` made
negative in the panel the up arrow brings the ball nearer. The display of
that check gives every client a renderer of its own, as an installed system does:
without that, the game's picture was drawn in Artifex's window (§9.32, *Slot
numbers are one client's*). The first run so found that such a system showed no
scene at all: a renderer was not told when its hidden window was bound into a slot
(fixed in the compositor, [fresco-f4-split.md](fresco-f4-split.md)). With
that fixed, 48 jail checks and the pictures' verdicts pass (29 Dec 2026, in the
cloud on an emulated processor, not on a real GPU), and `vm-lock-check.sh` passes
22 of 22: a window shown under the lock waits for its end.

**Left out.** Only values are sent: a changed place, body, light or material is in
the game after the next Run. Things the game makes itself, and those it takes
away, are not told of. A joint of a rig is not either; the rigged thing's place is.

### 9.42 The level editor: whole things (as built)

What §9.39 and §9.40 left to be typed can be done in the Level view.

| What | How |
|---|---|
| Copy the chosen thing | Ctrl+D, or the button at the foot of the panel. The copy stands beside it, one width along x, where nothing stands yet, and is chosen |
| Remove it | Delete, or the button |
| Set it down on what is below | End, or the button |
| Slide it | *Move* (W), and drag the thing itself instead of an arrow: it keeps its height, and the point that was pressed stays under the pointer |
| Rename it | its *Name* in the panel |
| Add a light, a sun, a first view, a value | rows of the level's panel, with nothing chosen. A light starts over what the picture looks at; the first view is the picture's own, with *Make it what is seen* to move it there; a value is typed as `name = value` |
| Take those away | their switch, or an emptied value |

**In the text** (`ludus-level/src/whole.rs`). `copy` writes the piece's own
lines once more after it, with the new name and place, so what the person wrote in
them stays theirs. `remove` takes a table with the comment right above it and
one of the blank lines about it. `add` writes a light after the last one, a sun or a first view before
the first thing, a cone into its light, a value after the others. `free_name` finds `ball-2` for `ball`. Like `set`, each reads the text it
made and refuses if the level differs in anything but the one thing asked for. In
Artifex each is one step to undo.

**In the picture.** Nothing is cooked. A copy is drawn with the meshes and finishes the
scene has already (`Game::twin`), and a removed thing is hidden
(`Game::show_entity`) and comes back with an undo. The arrangement is
declarative: whatever text the view finds is matched, name by name and then by likeness, to
what is drawn, so an undo needs no way of its own.

**Setting down.** The thing's underside and the upward surfaces below its middle are
compared as heights on a grid of 129 by 129 over its footprint, from the cooked
meshes, not the bodies. So a ball rests on a ramp where they touch, and what
overhangs is not taken for a floor. With nothing below, it says so and stays.

**Found on the way.** A level without a `[view]` did not open, in the editor or
in a game: the renderer refuses a scene without a camera. It now opens with a
default one, and the game may still set its own.

**Checks.** `ludus-level`: copies, removals and additions in every way TOML
writes them, compared byte for byte. `ludus-edit`: after each copy, removal, rename,
new light, sun and view the picture is the cooked level's (up to 12 pixels of
rounding), and undone the first one exactly. Artifex: the keys, rows and buttons
pressed in a drawn window. In a guest (`cloud-vm.sh test ludus-launch`): the ball
copied with Ctrl+D and set down with End is seen on the floor and saved as that
piece's lines once more; removed with Delete and saved, the file is the same
byte for byte. (30 Dec 2026, in the cloud on an emulated processor: jails 50 of 50 and
the pictures' verdicts; the script outside still expected 48 and is put right.)

**Left out.** Lights inside a piece's glTF file do not follow a copy or a removal
until the next cook. Placing a new piece from art and choosing several things came with
§9.52. Setting down
can miss a gap narrower than a grid cell.

### 9.43 M5.2: characters, second pass (design)

Shankar's pick, 2026-12-30. Three steps, in this order, each with a fixture worked by
hand. None of them needs a new shader, a new device call or a change to a backend: a
morph is worked out on the worker's CPU before the mesh is uploaded, and the other two
are the game's own work on the joints it already sends (§9.17).

1. **Morph targets** (§9.44): a face that smiles, a chest that breathes.
2. **Inverse kinematics** (§9.45): a limb of two bones put where it should end, and feet
   placed on the ground they stand on.
3. **Ragdolls** (§9.46): a rig handed to the physics, and taken back.

The alternative for morphs, adding targets up in a vertex shader, was not taken: it needs
a storage buffer of deltas read by vertex number on every backend, and the iGPU's
compiler is the one part of the road that keeps refusing things. The CPU's cost is one pass
over the vertices a target moves, only in frames where a weight changed.

### 9.44 M5.2, step 1: morph targets (as built)

**The rule.** Each position is the mesh's plus, over the targets in their order, the
weight times the target's change; each normal likewise. A position's part stays within a
million metres and a normal's within 1,000. A pose moves the result, as it would the mesh.

**In the scene.** Two records. `TARGETS_ASSET` (0x101c) names a blob of the title's store
(`LUDUSMOR`): for each target the vertices it moves, rising, their changes and, if the
mesh has normals, the normals' changes. `MORPH` (0x101d) names a geometry, its targets and how
many weights follow; the weights come and are replaced as a pose's joints are (`DATA`,
`ROWS`). A model, a skinned model or a batch names the morph where it would name the
geometry. 128 targets a mesh, weights up to 16 either way, and 4,194,304 changed vertices
over all morphs of a scene, counted before the first is added up. The mesh a morph makes is
charged to the scene's grant beside the mesh it is made from.

The worker adds the targets up once for each new set of weights and hands the renderer an
ordinary mesh; with every weight at zero that is the mesh itself. So drawing, shadows, picking and
bounds needed no change. The renderer sends a changed mesh to the device whole, triangles too.

**Cooked.** glTF's targets with their position and normal; tangents are left out and named.
Names are the mesh's `extras.targetNames` (Blender writes them). A model starts at its
node's weights, or else its mesh's. An animation of weights is a clip (track path 3, one number
a key) for each part of the mesh. Two nodes of one mesh share its targets, so if one animation
weighs them in two ways the first is kept and the other named. A body's shape is that of the mesh with
no target added.

**In a game.** A model whose mesh has targets has a `Morph`: `weights`, and `weigh("smile",
0.7)`. A `MorphAnimator` plays the level's clips on it, with the layers and fades of an
`Animator`. A frame sends the weights that changed, four bytes each. A weight that is no number
is drawn as none, one out of range as the nearest in range.

**Checks.** By hand at three weights of one target and two of another, with normals, the mesh replaced
under the morph, a pose above it (`fresco-3d`). The renderer's picture and shadow after each change against the
reference and against a renderer that never saw another shape: no pixel differs from
the second. A morphed and bent arm against the same arm changed by hand: 0 of 57,600 pixels
differ; with one target left out, 648 and 117. The fixture is `make-face.py`.

### 9.45 M5.2, step 2: limbs that reach, feet on the ground (as built)

`ludus::limb`. **A reach** bends a limb of two bones. For bones u and l and an end d
away (held between |u − l| and u + l), the middle joint goes (u² + d² − l²) / 2d along
the way there and √(u² − that²) to the side a pole points to. The end keeps its turn or
takes one given. Joints between the three stay on their bones. `Rig::reach` does it for
a game's own ends: a hand on a rail.

**A stance** is a component that names the hips and each leg's hip, knee and ankle, the sole's
height under the ankle, and the way the knees point. Every step, after the clips and the bodies,
a ray goes down past each ankle, half a metre either way of the level ground the pose
was made for (`Physics::ray`, which a game may use too). The foot goes as high over what is
found as the pose has it over level ground, leaning with it, so a foot lifted by a walk stays
lifted. The hips sink or rise until the leg with the farthest to go is as long as the pose
has it; the others bend. New ground is taken to over about a fifteenth of a second. A pose
nobody renews is stood once, not again on top of itself, so standing sends nothing. A foot
that finds no ground is left as posed.

**Checks.** The 3-4-5 triangle, too far, too near; a limb of half-metre bones under turned
hips, by hand in three reaches; a figure turned a quarter on a slope of 3 in 4; the yard's
`walker` (`make-yard.py --walker`) across the ramp, where its ankles are within a millimetre of
where the ramp's own equation puts them, and three hundred steps send its thirteen joints once.

### 9.46 M5.2, step 3: ragdolls (as built)

`ludus::Ragdoll` lists parts: a joint, where its capsule ends, how thick it is and how it bends
(a ball to an angle, a hinge between two, or held to the world). `fall` makes a body for each,
hung from the nearest listed joint above it, in the pose the rig is in and at a speed given, and
returns `Limp` for the entity. Limits count from the way the skin rests. While a rig is limp its
animator and stance leave it alone, the entity's own body is out of the world, and each
step writes the parts' joints from the bodies. Bones keep their lengths: only a part that hangs from
nothing is moved, the rest are turned. Taking `Limp` off, or the entity away, takes the bodies with it.

Parts that are inside one another at the start (two thighs) never meet; all others do. A part
slower than 2 cm a second for two seconds is at rest, and then nothing is sent. The rig's joints must
be scaled evenly; a list that makes no sense is refused with nothing changed.

**Checks.** A chain of three let go sideways hangs straight down from its hook, to 3 cm in 3 m; a
hinge stops at an eighth of a turn; a fall ends on the floor, still, and leaves nothing in the world; crossed parts
with no weight do not move; twelve lists refused; a limp rig taken down in
any order (its entity, a body, the physics or the world first) leaves no body and does not panic. In the yard the ball rolled over the ramp fells the walker,
and the action button stands it up where it was.

**The whole of M5.2, 2026-12-30.** `ludus-m1-check.sh` 33 of 33, `ludus-m2-check.sh` 36 of 36, and
`ludus-launch` on a FreeBSD guest in the cloud (an emulated processor, software Vulkan): 15 of 15, the
walker's fall played there too. Morphs have been drawn on the host only, and none of it on a real GPU.

**Left out.** Getting up is a jump to the next pose: no fade from the pose on the floor. No muscles: a
limp rig does not try to hold a pose. The entity's `Transform` stays where the figure fell; a game that
wants it to walk on from there reads `Limp::body`. Parts are listed in the game's code, not in the level.

### 9.47 M7: Lamplighter, a small complete game (design)

Shankar's choice, 2026-12-30: "a walking character on a level made in the editor, with sound and a goal.
It uses everything built so far and shows what is missing."

**The game.** A small figure crosses an island at dusk, lights five lanterns and goes home through the
gate, against the clock. It walks, jumps and shoves crates out of a gap; there are stepping stones, a
slope boulders roll down, a bridge with a ledge beside it. Who falls in the water or is hit by a boulder
goes limp and stands up again where they lit the last lantern; the clock goes on. The best time is kept.

**What is the engine's and what the game's.** What any game with a figure needs goes in `ludus`: walking,
the line of text, sounds, pads, a level's movements read for it, a level's lights changed while it
plays. The game has its rules, its figure's movements and its numbers. Numbers one may want to try are
the level's values.

**Where it lives.** `lamplighter/`, laid out as `cargo atrium new --template game` lays a project out:
`level.toml`, `art/`, `src/`, `atrium.toml`. Its art is made by `art/make-art.py`, so nothing in it is
anybody else's.

### 9.48 M7: Lamplighter (as built)

**In the engine.**

- `ludus::Walker` (`walk.rs`): an entity that walks. The game writes the way it is to go and a jump; each
  step the walker is moved by rapier's shape casts, carried by the ground under its feet and not by its
  hull, so that a step up to 0.3 m is no wall and a slope down is no hop. It shoves loose bodies by its
  weight, says how fast the fastest loose body came at it (`struck`), jumps up to a tenth of a second
  after it ran off an edge, and is out of the world while its rig is limp. `Stance` leaves a walker in
  the air alone and looks past its body.
- `play`: `Settings { line, sound }`; the resources `Headline` and `Sounds` that systems write; a pad's
  stick and buttons beside the keys (`Input::way`), and `Button::AGAIN` (R, a pad's Start). `play` reads
  the level's movements into `Clips` (`Clips::of_level`), which a game had to do by itself before.
- `Shine`: a level's light is an entity, and a change of its numbers is sent once. `Physics::put` puts a
  body back as it stood, turned as it was.

**The game.** `rules.rs` finds what it needs by name (`lantern-N`, `flame-N`, `crate-N`, `boulder-N`,
`bars`) and refuses a level that lacks it. A lantern's flame and light are put where the lantern is, so
one moved in the editor takes them along. A jump pressed up to 8 steps before the landing is kept for it.
Boulders come only while somebody is on the way up. The view follows at a fixed heading, so that up is
always the way on. Sounds are computed when the game opens; there is no recording. The best time is 4
bytes in the game's saves; one that is no time from a step to a day is not believed.

**What it showed was missing.** The Level view could not open a level with morph targets: it did not
take their files along. Fixed (`ludus-edit/src/take.rs`).
The first film of a play showed the figure running backwards. The level turns the figure half round, that
turn is in its skin, and the game had given `Walker::new` the way it faces from its entity, which knows
nothing of it. `Walker::new` and `Stance::new` now take the facing and the way the knees point as the
figure's first joint has them and turn them as the figure is drawn, so a level's `turn` changes neither.
The play test follows the drawn head and knees on every straight run.
An app that asks for `audio` does not start at all on a system where no audio service ever made
`/atrium/sockets/audio`: its jail has nothing to mount there. An installed system runs the service, so
this is left as it is; the guest check makes the directory where it runs without the service.

**Checks** (`ludus-m2-check.sh`). A pilot with a stick and two buttons plays the cooked level to the gate
in 40 seconds of game time; every lantern lights exactly its own light, the gate stays shut before the
fifth, the time is kept and R brings back the start. The water, twice, a held jump button, a restart from
under water, three damaged best times. The level opens in the editor, and a lantern moved there is drawn
where the level cooked again has it.

In a guest (`cloud-vm.sh test ludus-sound`, 2026-12-30, in the cloud, an emulated processor and no GPU):
57 checks of the jails and 17 of the run, all passed. Lamplighter is Run from its workspace, it and its
worker are in jails of their own, the figure is on the screen and walks on while the up key is held, and
its steps reach the sound device. It has not run on a real GPU.

**Left out.** No menu, no pause (§9.8's window has none). The level was written as text and not
placed by hand in the Level view. The figure does not hold the pole with its hand when limp. Lanterns'
lights cast no shadow. The iron of a lit lantern is so near its light that it is drawn white.

### 9.49 M8: menus, pause and settings

Shankar's choice, 2026-12-30: "Any game gets a title screen, pause, volume and key choices, tried out in
Lamplighter."

**Where it is drawn** (changed by §9.50: the menu now stands over the scene). A window cannot draw over the scene bound into it (limen.md §5.1). A pop-up window
could stand over it, but one opens only from the window that has the keys, and in a game the scene may
have them; it also goes when the keys do. So the menu is a page at the left of the game's own window, and
the scene is made smaller and stands beside it, in the shape it is played in (`menu::layout`). Where there
is no room for both, the scene is hidden while the page is open. Neither the compositor nor limend is asked
for anything new, and the worker draws on at its own size.

**What a game writes.** `Settings { menu: Some(Menu { about, actions }) }`: a line under the title, and
what its player may choose keys for, in the game's words. Without a menu a game starts at once, as before.
A system that tells the player what to press asks `Res<Controls>` for the key's name.

**What the player has.** Play, Settings and Quit on the title page; Continue, Start again (where the game
names `Button::AGAIN`), Settings and Quit in the pause, with the game's own line of text under the title.
Settings has the volume in ten steps and off, and the controls: one is chosen, then a key or a pad's button
is pressed for it. What that key did before is done by the one it replaced, so nothing is left without a
key. Arrows, Enter, space and Escape, a pad's cross, stick, A, B and Start, or the mouse. Those are always
the menu's own, whatever the game's keys are; Escape and Start cannot be chosen. A key held
while the menu closes does nothing in the game until it is pressed again. In a game with a menu a
pad's Start is the menu's and View starts again.

**What stands still.** The game's time (`Game::stand_still`): frames are drawn and no step runs, and the
time is not made up for afterwards. The game's sounds are held where they are; the menu's own tick, for the
volume, is heard. Behind the title page the level first runs for 30 frames, unheard and without the
player's keys, so that things have come to rest and the view is the game's. Whoever goes to another window
finds the game paused: 0.4 seconds and three frames after the keys left, since between the window and its
scene they pass by two ways. A game an editor follows (§9.41) begins at once and is not paused so.

**What is kept.** The volume and the keys, in the game's saves as `settings`: a version, then numbers, all
checked against what a player can choose; anything else is said once and the game's own are used.

**Checks.** `ludus/src/menu.rs` and `play.rs` test it without a window. In the guest gate Lamplighter's
title page and pause must be on the screen beside a scene with the figure in it, two pictures of the pause
five seconds apart must be the same, and Quit in the menu must end the game.

Checked 2026-12-30: the host gate 40 of 40, and a guest in the cloud (software-emulated, no real GPU) 58
and 18 of 18, at 02844731c.

**Left out.** Full screen and the window's size are the window manager's. No choice of picture quality, no
page of the game's own, no second key for one action, and the names of keys are those of a US keyboard.

### 9.50 M9, step 1: text and menus over the scene

Shankar, 2026-12-30, of §9.49's smaller scene beside the menu: "many games draw menus over their 3d
scenes", and to a layer a game may put over its own scene and nothing else: "yes, do it this way".

**The scene goes below the window.** No second window is needed for that layer. limend binds a scene asked
for by `REQUEST_SCENE_UNDER` with the slot kind `UNDER` (limen.md §5.1): placed, sized and clipped as any
slot, and right below the game's window where every other slot is right above. The window is transparent
where the game draws nothing, so there the scene shows and takes the pointer, as frescod does for any
window; where a menu or a word is, the window does. A press gives the keys to what it lands on, so after
one in the open part of the scene they go to the scene, and the game hears them over the scene's channel
like every other input. That is meant: giving them back to the window would cut the game off from them.

**Who may.** Only the role `scene` has the op, so only a game whose manifest embeds one. What such a game
covers is a picture it describes in full itself; a sign-in, a payment, a picker or a web page is still
right above whatever embeds it, and no window can be bound under a slot. Artifex's Level view and the yard
ask as before and have the scene above.

**What it can not be used for.** A press in the scene counts for nothing that asks whether a person saw
what they pressed: frescod never takes a window under its parent for seen. The game's own window is not
covered by the scene below it, so a press on the game's menu is as good as in any app.

**Pictures.** A screenshot of the window or the screen has the scene with the menu over it, wherever the
game's window itself may be shown. A slot above its parent stays grey in a picture, as before, since it is
another program's; so does the scene of a view that has it above, the yard's and Artifex's.

**In the engine.** `play` asks so for every game. The scene fills the window; the game's line is bright
over dark letters at its top; the menu's page is a dark veil over the left of the scene and a lighter one
over the rest, and the scene keeps its size. Until the first picture is on show the window is black, not a
hole. `Settings`, `Menu` and `Headline` are what they were, so no game changes.

**Costs.** The compositor blends the window over the scene in every frame the scene draws, and a scene
under a window is never put on the screen without the compositor. Neither is measured on a real GPU.

### 9.51 M9, step 2: levels one after another

**In a project.** `level.toml` is the first level. Further ones are `levels/NAME.toml`, played in the
order of their names (`2-marsh`, `3-mountain`): 1 to 32 of a-z, 0-9 and `-`, at most 31 of them. Each is a
level as before and names its files from the project's folder. `cargo atrium` cooks them together, to
`assets/level` and `assets/level/more/NAME`; if one is refused, none is replaced. A level's value `title` is
what the player reads; without it, "Level" and its number.

**In a game.** `play` calls the game's rules for each level it opens, so rules that make a level this game
need no change. The resource `Levels` says which is open and asks for another: `go(n)`, `after()`,
`carry(…)` for what the next one is given (a score, what the player holds). A game with a menu has
"Levels" in it as soon as the player has come to a second one; which they came to and where they were last
is kept in the saves. Every level's index is read when the game starts, so a bundle with a broken one says
so then.

**The change.** The game goes on as it is while the next level gets ready beside it: a scene worker of its
own over a limend connection of its own, its models, its rules, its first 30 frames. Its scene is bound
right below the last one's place in the order and is uncovered when its first picture has settled; then the
last level is let go and its worker ends. No frame is black, and the window, the keys and the sound device
stay. For that moment two workers hold a scene each, so a game's two largest neighbours must fit its memory
together. Nothing held is taken along: a key counts in the next level once it is pressed anew. If the next
level does not open, the player reads so for six seconds and goes on in the one they are in; the reason is
on the game's output, and for five seconds `go` asks for none.

**The editor.** Artifex's Level view shows one level of the project; the arrows beside its name go to the
one before and after. Its text, its picture, undo and Save are that level's file. A running game tells which
level it plays (`Tell::Game { level }`), and the picture follows it, and gives it values, only while that is
the one on show. A game started by an editor has every level in its menu.

**Lamplighter** has three. The marsh is crossed on rotten planks: one that is trodden on holds 0.8 s, sinks,
and is back after 2.5 s (values `holds`, `gone`); whoever goes under there gets up on firm ground, never on
a plank. The mountain, by moonlight, has the boulders on a longer slope and planks high over the water.
Where the boulders come is the value `lane` instead of being worked out from two pieces of the first level.
Home, the jump goes on to the next island, and from the last back to the first. Each island keeps its own
best time.

**Checks** (`ludus-m2-check.sh`). The pilot plays all three to the gate, in 40, 35 and 43 seconds of game
time; a plank gives way under who stands on it and comes back; `Levels`, the menu and what it keeps, cooking
all or none, and the editor on a further level have tests of their own. In the guest gate
(`ludus-near-the-gate.py` sets the first level's lamplighter and lanterns before its gate) the up arrow
comes home and the jump goes on: the next level has another worker and the last one's is gone, the picture
is another, and the figure walks there while the up arrow is held, though the last scene had been pressed
and had the keys when it went.

**A press between two steps.** The first run in a guest showed the jump at the gate do nothing: the key went
down and up between two of its slow frames, and a system that asks `Input::held` never met it. A button that
is pressed is now held for at least one simulation step, unless the player's keys are let go meanwhile.

Checked 2026-12-30 for §9.50 and §9.51 together: the host gates 43 of 43 (`ludus-m2-check.sh`) and 33 of 33
(`ludus-m1-check.sh`) at d92376b6b, and a guest in the cloud (an emulated processor, no real GPU) 63 and 19
of 19 at 960c3107b. There the next level was on the screen, and the last one's worker gone, 15 seconds after
the jump.

**Left out.** No picture between two levels but the last one's own; a game that wants one draws it as text.

### 9.52 M10: easier level building

Shankar's pick, 2026-12-30: "Artifex makes new levels, places pieces from new art, selects several things
at once and starts the game at the level shown."

**A new level.** The plus beside the level's name asks for a name, offers the next number (`4-new`), and
writes `levels/NAME.toml`, never over a file that is there nor through a link. It begins empty, with the
sky, the sun and the values of the level on show, which the game's rules read; or as a copy of that level
as it stands, unsaved changes too. What a level must have for the game's rules is the game's own affair: the
template's look for a `ball`, so an empty level of it is shown but not played until one stands in it.

**The project's art.** Add a piece puts the project's glTF files, and what stands in each, in the list's
place, and stays open. `ludus-cook --art` tells of them without cooking: names, how they stand in one
another, and the box each fills about its own origin, which a glTF says beside its positions. A press puts
the piece where the middle of the picture looks, on what is there, by the steps things move in; without a
picture, in the middle of the level. It is named after its node or its file, and where a piece stands
already it steps aside. It has no body until the panel gives it one, unless its file does.

**A level that is not saved** is cooked as it stands. `cargo atrium level --json --draft` takes its text on
its input and cooks that one level into `assets/.level.draft`, beside the cooked ones and never in a bundle;
the picture is of that. Artifex asks for it whenever the level on show has unsaved changes, and by itself
when a piece was placed that the picture has nothing like. A change made while a cook runs has another one
follow it. One that is refused says why and leaves the last picture.

**Several things at once.** Shift with a click takes a thing in or out, Shift with a drag draws a frame and
takes in what lies wholly inside it, Ctrl+A takes everything; in the list, the plus and the tick at the end of a
row. The last one chosen leads: the handles stand at its place, its place takes the steps, and the panel is
of it alone. The others keep their place to it, moved, turned and sized about it; an uneven size is for one thing.
Moving, copying, setting down and removing are one change of the text and one step to undo, all or none. At
most 128 are chosen at once: a change of the text costs time for each, and that many take about a third of a
second on Lamplighter's level.

**Run at the level shown.** Artifex says which level is on show as the first word on the link to a game it
started (`Ask::Level`, atrium-inspect). A dev build waits for that word for at most half a second, begins
there, and has every level in its menu. Said later, the game goes there as by `Levels::go`. A level that is
newer than the running build is answered with `Tell::Kept`.

**Whom it trusts.** What a workspace says of its art is checked and bounded like all it says: 4,096 rows,
plain names, finite boxes. A draft's text is bounded by what a level may be, on both sides.

**Checks** (`ludus-m2-check.sh`). Several things moved, turned and sized are the cooked level's picture
within 12 pixels; the art's list is compared with what the files hold; a draft leaves the cooked levels
alone; the buttons are pressed in a drawn window. In the guest gate, by pointer and keys: a new level is made and
shown empty, two pieces come from the art unsaved, both are chosen, copied and saved, and a copy of the
first level is Run and begins there.

**The keys after a game ends.** The guest showed a name typed into the picture instead of its field: when a
window that has the focus goes, frescod gave the focus to whatever was topmost, which could be a scene in a
slot of another window, and no press on that window took it back. It now falls to the topmost window that is
in no slot, is not hidden, no pop-up and no notification (`Compositor::next_focus`). The guest showed two
things more: the line that says a level isn't saved stood above the lists and moved them as a piece was
placed, so the next press met another row (it is at the foot now); and a new level's file and folder were
not the workspace's group's to write, so another tool of the same person could not change them.

Checked 2026-12-30: the host gate 46 of 46 (`ludus-m2-check.sh`) at cbdbc2f0a, and a guest in the cloud (an
emulated processor, no real GPU) 68 and 19 of 19 at f5bcbf8c5. The renderer is unchanged, so
`ludus-m1-check.sh` was not run again.

**Left out.** The panel changes the leading thing alone. A piece is not dragged out of the list into the
picture. Levels are not renamed, moved in their order or removed in Artifex: that is done to their files.

### 9.53 The guest gate on `gpu-brokerd`

Four things stood between main and a jailed game on Atrium's own driver, found 2027-01-02. The first two
kept it from starting, the next two spoiled its picture where the CPU draws:

- **The broker itself was refused.** Since 18379c850 (2026-12-31) its service file mounts the store of
  shipped shaders read-only, and jaild's policy allowed that directory only for a writable mount
  (`mount.source.not_in_ro`), so the service never started and every door stayed unanswered. The policy now
  names the directory. `portcullisd`'s test
  `the_gpu_control_node_is_shown_to_the_gpu_broker_alone` fails on the old policy and passes on the new one;
  it builds for FreeBSD and macOS only, so a Linux host does not see it.
- **The CPU executor cleared a depth it was told to keep.** Since 2026-12-29 the scene is drawn after a depth
  pre-pass, by a pass that loads that depth. `Tier2Backend` cleared the depth at the first bind of every
  pass whatever the pass said, so nothing of the scene was at the depth it expected and only the sky was
  drawn. It now heeds the keep-depth bit the driver already sent in `BeginRenderPass`
  ([tier2-renderer.md](tier2-renderer.md)). The yard's frame with the pre-pass is equal to the one
  without it, pixel for pixel.
- **The CPU executor handed a cut-out's pre-pass the wrong coordinates.** That stage reads the texture
  coordinates alone, the second of what the vertex stage writes, and got the first. So surfaces with holes
  lost the wrong pixels. Varyings now meet by location.
- **The gate started the old broker**, as follows.

On 2026-12-29 (84cfbf691) the GPU broker a system ships became
`atrium-gpu-brokerd` ([gpu-brokerd.md](gpu-brokerd.md)) in the jail
`atrium-gpu-broker`, and jaild's policy moved the control node's ruleset to
that jail. `scripts/ludus-jail-gate.sh` still started the old broker and so
stopped before its first game. It now installs and starts the shipped one the
way `scripts/aqueduct-gpu-bundle.sh` does: its service file, its users, its
four control directories, and its manifest in `/etc/atrium/services.d`, by
which portcullisd tells it whose door a client came through. §9.10 and §9.12
describe the old broker; the doors, the executor per client and who is shown
the control node are as they say, with the new names.

- **What the broker logs.** One line each for a door given and closed, a
  caller refused and at whose door, a client minted and its limits, and which
  worker jail serves which client. The gate reads these. All but the refusal are at debug, which the gate
  asks for in its copy of the service file: a shipped system keeps no record of who runs what.
- **Two games on the CPU executor beside a GPU.** The new broker has no switch
  for it. For that stage its jail gets the plain jail ruleset, so it finds no
  GPU.
- **Compiled shaders** are kept only in the person's open key group. The
  gate's person has none, so the iGPU stage now expects both plays to compile
  and no file to be left; a warm start is
  `scripts/gpu-brokerd-persona-cache-vm-check.sh`'s to show.
- **Descriptors the gate mints itself** are minted as the broker's user in the
  broker's jail: the driver takes no other caller while the lease is set.

**Seen so far** (2027-01-02, disposable guests in the cloud on an emulated processor, no GPU): with the
repairs the gate starts the shipped broker, which runs as its own user in its jail and holds the doors. Two
supervised games and one launched the ordinary way each got an executor jail of their own through it and said
they draw on `atrium-vk-icd (software:2)`, and the launched one's yard stands in its window on the screen. In
an earlier run that game played to its end: the ball was where it belongs and every one of its 179 pictures
was presented and shown. A frame takes about four seconds there and the first one minutes, past the
supervisor's limits, so the gate as a whole can't pass on such a processor.
`scripts/ludus-cpu-driver-check.sh` passes whole on a Linux host (M1 33, M2 46), Lamplighter's three levels
played to the gate among it. Run it after every change to the renderer: nobody had since the pre-pass.
**Not run:** the whole gate on a machine with KVM, and anything of
the iGPU stage.

**Also open.** On FreeBSD `ludus-worker` draws with the native backend unless it is told `vulkan`, and the
broker refuses the native protocol where no GPU is proven, so there a scene worker with neither ends
instead of drawing on the CPU. The gate says `vulkan` in the worker's bundle; an installed system would need
the same, or the worker a fallback. Read in the code, not run.

## 10. Where it will not work

- **Existing games and engines.** They are not Ludus games. Texture road.
- **A game that needs a rendering technique Ludus lacks** and cannot express it as a
  validated stage. Texture road for that view, or wait for the feature.
- **Photoreal parity with a named engine.** Not a goal.
- **Anything real-time on our own driver** until the compiler accepts general shaders.
- **Hardware isolation claims** beyond what has been measured: a device-wide GPU reset
  still interrupts every game, and budget refusal with a live sibling, loss with a fence
  pending and compositor-import release are still open on the R9700.
- **Team-scale content.** Without an editor, authoring is Blender plus code. That suits
  small games first.

## 11. Decisions

D1 to D7 accepted as recommended by Shankar, 2026-12-23, and D8 as two stages the same day.
D9 to D11 (M5, §9.13) accepted as recommended, 2026-12-26.
D15 to D18 (M6, §9.34) accepted as recommended, 2026-12-28.

| | Question | Recommendation |
|---|---|---|
| D1 | The name | **Ludus** |
| D2 | Entity system | **`bevy_ecs`**: more dependencies than `hecs`, but scheduling, change detection and documentation we would otherwise write |
| D3 | Conventions | Right-handed, Y up, −Z forward, metres, linear colour, radiometric lights (glTF's) |
| D4 | Retire the Godot parity backlog and redirect the Godot port to the texture road | **Yes** |
| D5 | The first game for M4 | A small third-person or top-down 3D game with physics, chosen for what it exercises; Shankar's pick |
| D6 | First real-time technique | **Raster first**, ray-traced shadows and reflections as a later tier; the path tracer stays the reference |
| D7 | Game code language at the start | **Rust**, with the C ABI for `ludus-scene`; scripting later |
| D8 | GPU-side scene kernel (§5.5) | **Stage 1 now** (event-driven passes over an edit ring); **stage 2** (resident kernel put to sleep and woken by the driver) built and measured once CWSR is armed |
| D9 | Where animation is sampled | **In the game process**: the game sends a finished pose per character per frame; sampling in the worker (clip, time, weights) is a later crowd path and leaves pose records valid |
| D10 | The animation code | **Our own sampler and blender** in `ludus` on `glam`; `bevy_animation` would bring Bevy's asset and reflection crates |
| D11 | Order of M5 | Driver check, **batches**, skins and poses, animation, particles, the custom stage last |
| D12 | M5.1: the environment's part in a shiny surface | **The uniform environment** with the analytic specular term; an environment image is a follow-up (§9.22) |
| D13 | M5.1: how many lights reach a pixel | **Clustered lights**, built by the worker on the CPU each frame (§9.22) |
| D14 | M5.1: long sun shadows | **Three cascades** to 200 m in one atlas (§9.22) |
| D15 | M6: what a level is | **A text file, `level.toml`**, that places pieces of glTF files; the glTF files stay as their author exported them (§9.34) |
| D16 | M6: where the editor is | **A view inside Artifex** beside the code, not a plugin's panel: a panel is itself a slot, and a slot cannot hold the scene's slot (§9.34) |
| D17 | M6: what is made in it | **Placing, lighting, bodies and values.** Meshes, UVs, skeletons and animation stay in Blender (§9.34) |
| D18 | M6: what Play does | **Runs the real game** in its own window and jails, and follows it live (§9.34) |
