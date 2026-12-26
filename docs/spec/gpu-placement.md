# GPU placement: which GPU an app draws on

> **Status:** proposed 2026-12-26, for review. Nothing here is built. Today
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
window moved to another display) takes effect for the app's next session;
§6 says when the OS may ask an app to start one.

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

## 6. Open questions

- Should the OS ask an app to start a new session when its placement goes
  stale (on battery, a game left Game Mode)? A Vulkan app can be told
  `VK_ERROR_DEVICE_LOST` and recreate its device, but most treat that as a
  crash. Proposed: never for a game; only for apps whose manifest says they
  recreate their device cleanly (`gpu.relocatable = true`), such as the
  browser engine and the compositor.
- Video decode: the decoder on the GPU that drives the display avoids the
  copy; a video app's hint might name the decoder rather than power.
- A person's override, per app, in Curia's settings, as on Windows.
