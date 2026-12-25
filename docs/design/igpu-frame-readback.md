# Getting a frame off the iGPU: shared surface or shared mapping

Status: design for review, 2026-12-25. No wire change has been made yet.
Scope: the native Vulkan backend on gfx1036 (`rdna2` module,
`aqueduct-gpu-host` direct backend, `atrium-vk-icd`). The R9700 path has the
same shape.

## Where the time goes today

At 640x360 a Ludus frame is about 24.8 ms. 17 ms of that is readback
(`docs/igpu-runs/igpu-20261225T141352Z`): colour (RGBA32F, 3.7 MB) takes
11 to 12 ms and visibility (RG32UI, 1.8 MB) about 5 ms. The GPU work is
5.8 ms (the shadow pass 4.35 ms, the scene pass 1.44 ms, since `e9affc98e`).
The readback runs at about 320 MB/s, so it is bound by copies, not by the
GPU. Each mapped read goes like this:

1. `vkMapMemory` or `vkInvalidateMappedMemoryRanges` asks the host for the
   range (`atrium-vk-icd` `lib.rs` ~10255-10303).
2. The host copies from the BO into a socket message.
3. The ICD copies that message into its private copy of the memory.
4. Ludus copies the pixels out of the mapping into its frame event.
5. The yard sends the frame on to frescod, which uploads it again.

Ludus will convert colour to RGBA8 on the GPU and stop reading visibility
back. That cuts the readback to 0.92 MB a frame, about 2.9 ms at today's
rate. Both options below go further than that.

## Option A: give frescod the finished frame as a shared GPU surface (games)

The worker renders into an RGBA8 image that frescod samples directly. No
pixel crosses the CPU.

**Expected saving.** All of the readback: 2.9 ms a frame after the Ludus
change, 17 ms today. It also removes frescod's upload of the frame
(another ~0.9 MB) and the yard's copy of it. What remains is frescod
sampling a 0.9 MB texture, which takes microseconds.

**What works on the iGPU today.**
- `share_surface_token` (`direct.rs` ~12284) refuses tiled gfx10 images and
  returns a hash token.
- `share_fd` stays `None` on rdna2. `BO_EXPORT_SHARE`, `BO_IMPORT_SHARE`,
  `BO_MMAP_INFO`, `BO_QUERY` and `BO_SEAL` all return `EOPNOTSUPP` on an
  rdna2 client fd (`rdna2/fe/ioctl.rs:365-370`).
- Nothing in frescod imports a shared BO. frescod does open the iGPU
  already: stage 6d's GPU check runs there.
- `present()` refuses tiled gfx10 images, and the BO, VM and syncobj calls
  exist.

**What it needs.**
1. **Kernel:** `BO_EXPORT_SHARE`/`BO_IMPORT_SHARE` in the rdna2 front-end,
   taken from RDNA4's `rs/bo.rs`. The share fd is immutable (it holds a
   refcount, not a mapping). An import is refused across devices
   (`EXDEV`), as RDNA4 does.
   - The import must be **read-only** for the reader. RDNA4's
     `import_share_fd` installs the file `FREAD|FWRITE`, so this is a change
     to both, not a copy.
   - `BO_QUERY` must return the BO's size from the kernel's own record.
   - This is the first piece of the shared front-end crate agreed on
     2026-12-20.
2. **Layout:** linear (`SW_MODE_LINEAR`), RGBA8 or BGRA8 UNORM, one mip,
   one layer.
   - The pitch is the host's own: on gfx10, linear rows are aligned to
     256 bytes, so 640 texels is 2560 bytes, already aligned.
   - The share request carries the extent and format only. The host
     derives pitch and size and refuses anything else, as it does for a
     tiled image now.
   - A device-private image a client marked tiled is never shared, so a
     shared target gives up tiling. At this size, tiling saves about
     0.1 ms of scene pass on RGBA8. The readback it removes is 30 times
     that.
3. **Synchronisation.** A ring of three surfaces per window, with ownership
   passed by message rather than by a cross-process GPU wait:
   - The worker waits for its own fence, as it does now (the wait costs
     about 1 µs after a synchronous submit). It then sends "surface k,
     version v" over the channel the frame event uses today.
   - frescod samples surface k in its next composite. It sends k back once
     its own fence for that composite has signalled.
   - The worker never renders into a surface frescod holds. With none free,
     it drops the frame, which is the "newest version only" rule it already
     follows.
   - A cross-process syncobj would cut a frame of latency, but it puts the
     client's fence in frescod's wait. Do that later, with a timeout.
4. **Hand-off.** The share fd goes from the executor to the broker to
   frescod by `atrium-fdpass`. It is bound to the window frescod gave the
   game. The token the host returns today becomes the name both sides use
   for the ring.

**What frescod must check, treating the client as hostile.**
- The fd is a `BoShare` for frescod's own device (the import gives
  `EXDEV` otherwise). It is imported read-only.
- The BO size from `BO_QUERY` is at least `pitch * height`, where frescod
  computes the pitch itself from width, format and the 256-byte rule.
  Width and height are within the window's own size, and the format is on
  the allow-list. It never takes a size or pitch from the client.
- The sampler descriptor is built from those values, so a GPU read stays
  inside the BO whatever the bytes are.
- Contents are untrusted pixels. A client that keeps writing during a
  composite tears its own window and nothing else.
- At most three surfaces per window. Each is dropped when the window
  closes or the client's channel drops. The BO stays charged to the
  client's account while frescod holds it, so frescod's references are
  bounded by that count.
- A client that closes its fd mid-frame leaves frescod's import alive
  until frescod drops it, which is the refcount's job.
- A stall in frescod costs the client frames, never the reverse. frescod
  never waits on a client fence in this design.

## Option B: shared memory behind `vkMapMemory` (ordinary Vulkan apps)

This is lower priority. It is for apps that map host-visible memory and
can't use a surface: uploads, readbacks, compute results.

**Who creates it.** The host creates it per host-visible allocation,
with `shm_open(SHM_ANON)` or `memfd_create`, sized to the allocation and
sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`. It sends the fd to
the ICD with `atrium-fdpass`. The client can't resize it, so a mapping on
either side never faults off the end.

**How the host uses it.** On flush, the host copies from the shm into the
BO, using the range and offset the flush message gives. It checks those
against its own record of the allocation's size, and never reads a length
or offset out of the shm. On invalidate, it copies the other way. If the
client writes during the copy, only the client's own data is torn: the
host reads the shm as bytes and parses nothing in it, so nothing is read
twice. If the client unmaps or closes its fd, the host keeps its own
mapping until the allocation is freed. The seals make shrinking
impossible, so there is no `SIGBUS` window.

**Expected saving.** The socket round trip and its two copies go. What
remains is one host `memcpy` at several GB/s: about 0.4 to 0.7 ms for
today's 3.7 MB colour and 0.1 to 0.2 ms for 0.9 MB. That saves 10 ms of
today's 11 to 12 ms for colour, or about 2.5 ms of the 2.9 ms after the
Ludus change.

**Later, zero copy.** The kernel could back the BO with the shm's own
pages (wired, imported as a userptr-style BO), and the GPU would read and
write them directly. That needs a new BO import in the kernel and a page
pin bound to the client's quota. It is not worth it until Option B's
memcpy shows up in a profile.

## Recommendation

1. Do Option A for games first. It removes the whole readback where the
   time is (Ludus), and its kernel half (read-only share import,
   `BO_QUERY`) is the first piece of the shared front-end.
2. Do Option B after it, for ordinary apps. It is host and ICD work only,
   with no kernel change.
3. Keep the socket path as the fallback for a device or client that
   offers neither.
