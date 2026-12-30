# Fresco F4: per-window renderers and the broker

*Plan, 2026-11-04. Implements condition F4 of
`docs/spec/atrium-navigator-threat-model.md` §2.5.4: §2.5.1 (the compositor
writes data, the broker runs only our kernels) and §2.5.2 (one jailed renderer
per window, no process that sees two). F2, the kernel fuzzing it relies on, is
done (atrium 9323062).*

## What F4 must end with

| process | holds | parses hostile input | sees |
|---|---|---|---|
| **broker** (today's frescod, slimmed) | GPU control and VMs, display, input devices, WM socket, surface heap, layer list, chrome | nothing: fixed-format records only, plus `Frame::validate` on each renderer's frame | the layer list; surfaces on the GPU side only |
| **renderer**, one jail per client connection | the client socket (handed over by the broker), its own shm scene buffers, its own texture and glyph caches | the client's scene graph, textures, fonts | its own windows' content and its own input events |

A compromised renderer reaches only what its own client already had.

## Slices

### F4a. Per-window surfaces and the compose pass. Done.

- `compose.comp` stacks window surfaces into the screen by a layer list (atrium a20492f). A layer has a rect, an origin for scrolling, a surface in a heap, and an opacity.
  - It has a Rust reference, and runs on Tier-2, on the GIR interpreter and on RDNA4.
  - It is fuzzed against the reference, exact on Tier-2, GIR and gpusim. The gpusim runs place every buffer right before an unmapped page.
- Surfaces carry alpha, with premultiplied linear RGB. Each window's surface clears to transparent, so pixels a window leaves undrawn still show what is under it, as they did with the merged scene.
- frescod's `compute` and `gpu` backends now raster each window into its own surface (only damaged tiles), then compose. On the GPU, compose runs only where a surface changed since that scanout buffer was last composed, plus the old and new rects of a layer that moved. It covers the whole screen only when windows appear, disappear or change order. `vulkan` still merges the windows into one scene.
- Verified in the amd64 VM on gpusim with `atrium-surfaces-demo`: three overlapping windows, one with no background, one translucent and moving (screenshot `frescod-f4-surfaces-compose.png` in the project files). Moving the 480x300 window recomposes about 490x300 pixels, about 2.4 s a frame on gpusim, against 17 s for the full screen.
- frescod no longer allocates a BO every frame. The driver's per-VM VA is a bump allocator that never reuses ranges, so frescod ran out of VA (ENOSPC) after a few thousand frames.
- Window positions snap to whole pixels in compose.
- Content outside a window's size is now clipped. A window with no size yet gets the screen's.

### F4a′. Events go to their window's owner. Done.

Before this change, frescod's event fan-out sent every event to every connection: keystrokes, pointer, focus and window events. A client could read another client's typing by ignoring the window id. Now:

- An event reaches the owner of the window it names, plus the WM.
- Keys with no focused window reach the WM alone.
- Pointer events over window 0, the shared background, still reached every client until F4c gave the background to the WM.

### F4b. The process split

Done, renderer jailed, and on by default (atrium a46ec90 and later). Split mode hands every connection on `fresco.sock` to its own `fresco-renderer`; the WM socket stays in the broker. The renderer's stdin is the record channel, and the client's socket arrives over it in the first record (`CLIENT`), because a one-shot jail gets only its three stdio fds.

Starting renderers (2026-11-05):
- frescod runs as `_frescod`, not root. For each connection it asks portcullisd itself (`ExecInstance` over the portcullisd socket, as `portcullis exec --daemon` does, so frescod's jail needs no CLI) for a one-shot jail of `org.atrium.fresco.renderer` (`FRESCOD_RENDERER_APP`), instance `fresco<handle>`, with `require_memory_limit`.
- The system policy's worker rule (portcullis.md §6.5.2g) runs it as `_fresco-render` with the bundle's 512 MiB / 100 % CPU caps. `scripts/fresco-renderer-bundle.sh` builds the signed bundle and sets up the users and the rule.
- It fails closed: if portcullisd is not there or refuses, the client is refused and logged; frescod never falls back to an unconfined renderer.
- Split mode is on unless `FRESCOD_SPLIT=0`, when the renderer can show renderer frames (`compute`, `gpu`). `compute` is the default renderer (2026-11-05); with `FRESCOD_RENDERER=vulkan` split mode stays off and frescod warns.
- `FRESCOD_RENDERER_LAUNCHER=<command>` replaces portcullisd with a command (`{client}` is the client id; the fuzz harness uses it), and `FRESCOD_RENDERER_LAUNCHER=unconfined` runs `FRESCOD_RENDERER_BIN` directly, for development.

Verified in the amd64 VM with `atrium-surfaces-demo`:
- Unconfined: headless on Tier-2, and on gpusim with the GPU renderer (screenshot `frescod-f4b-split-gpu.png`).
- Jailed: the renderer ran in its own jail as an unprivileged user, and drew all three windows (`frescod-f4b-jailed-renderer.png`). A probe bundle in the same jail configuration saw only its own tree, a /dev of null, zero, random, urandom, stdio and fd, no /etc, no GPU, display or HID node, and no network (connections to the host and to loopback refused).
- When the client quits, or frescod is killed, the renderer exits and its jail and mounts are gone.
- Native launch, frescod as `_frescod` with no launcher set: the renderer ran as `_fresco-render` in jail `app-org-atrium-fresco-renderer--fresco1` with `memoryuse:sigkill=536870912` and `pcpu:deny=100`, and the text demo drew. With portcullisd stopped the client was refused and no renderer started. A renderer stopped with SIGSTOP (so it ignores end-of-file) was gone 5 s after its client hung up: frescod hangs up on portcullisd, which kills the jail. `fresco-split-fuzz.sh 60 11` still passes.

How it works:
- Records and fds go over `fresco_split::chan` (SOCK_SEQPACKET; a record of the wrong size, a truncated one, or one with too many fds is refused).
- Slots are memfds the broker creates sealed against shrinking and growing, so a renderer cannot truncate one under the broker's mapping; a renderer refuses slots that are not sealed.
- The broker sends `GEOMETRY` whenever the WM's size for a window differs from the last one it sent, and accepts only frames of that size. A frame drawn at the old size is dropped and the renderer draws again.
- Retiring a renderer closes its channel first, so it exits and its jail goes. The backstop after 5 s: a child is killed; a portcullisd jail is ended by hanging up the `ExecInstance` connection, on which portcullisd kills the worker and removes the jail (portcullis.md §6.5.2g).

Known gaps:
- Fonts: the bundle carries them (`scripts/fresco-renderer-bundle.sh`), at the path the renderer's text looks in.
- A client drawing on window 0 draws only in its renderer's own window 0, which the broker does not show. Clients that want a desktop draw in a window of role Background, as forum-dock does.
- The Vulkan backend does not take renderer frames, so with it (no longer the default) split mode is off.
- frescod's services.d manifest (`frescod/etc/services.d/40-atrium-frescod.toml`) runs it as `_frescod` (65010) in its own jail. Run end to end through atrium-portcullisd-bootstrap in the amd64 VM (2026-11-05): frescod drove the gpusim display from jail `atrium-frescod`, a client's renderer started in its own jail as `_fresco-render`, and `atrium-surfaces-demo` showed on screen (`frescod-service-jail.png`). Its jail has no writable mount but `/atrium/sockets`: the Tier-2 kernels come precompiled in `/usr/local/share/atrium/fresco-kernels` (read-only; `scripts/fresco-renderer-bundle.sh` installs them), and the Vulkan-only mounts (fonts, ICDs, LLVM) are gone, since the compute and gpu renderers read none of them. Found on the way and fixed: jaild mounted a manifest's tmpfs volume as root 0755, ignoring its `mode` and `owner_uid` (atrium-volumes.md §6.4).

Plan as written:

1. **Hand-off, not parsing.** The broker accepts on `fresco.sock` and reads the peer's credentials (`getpeereid`, as today). It then spawns a renderer for the connection through `portcullis exec`, with no filesystem, no network, and no GPU node in its devfs ruleset. It passes the client fd and one broker channel over `SCM_RIGHTS`. The broker never reads a client byte.
2. **Broker ⇄ renderer protocol.** Fixed-size records only, so it can be fuzzed (F3).
   - Renderer to broker: `WINDOW_CREATE(w, h, role, title[64])`, `WINDOW_RESIZE`, `WINDOW_DESTROY`, `FRAME_READY(window, slot)`.
   - Broker to renderer: the shm fds for a window's two frame slots, window-local input events, focus, resize, close.
     Also `VISIBILITY`: a renderer draws no window it was told is hidden, so the broker says it at every change, when a window is bound into a slot or a pop-up is placed too (`Compositor::set_hidden`). It is a state, not a change: the same word twice is nothing new. A window that the lock or the seat keeps out is not said to be seen until they let it back.
3. **Scene buffer.** Each window has two shm slots of fixed capacity holding the packed `Frame`: header, ops, texture table, texels. On `FRAME_READY` the broker validates the header against the slot (`Frame::validate`), then stages it as today.
   - Zero-copy, importing the shm as a System BO in the window's VM, comes with F4e.
4. **What moves.** `EnvelopeFrontend`, the CAS store, slots, fonts and text all move into the renderer.
   - The broker keeps `Compositor`'s window table: ids, owner, position, size, z, focus, rendering. It also keeps the WM socket, the HID readers and the frame loop.
   - `WM_ENUMERATE` answers from the broker's table, using the title the renderer declared.
5. **Fallback.** `FRESCOD_SPLIT=0` keeps the single process, for checks and development; an installed system never sets it. As in split mode, a window whose client is between FRAME_BEGIN and FRAME_END keeps its last whole frame, and no other window waits for it (`WholeFrames` in frescod).

### F4c. Input routed by the layer list. Done.

- frescod records the layers it last put on screen (`Compositor::shown`: each window's id and screen rect, rounded as compose rounds them, at its surface's size). Pointer input hits those, top first, so the window a pixel shows is the window that gets the click. A window the WM stopped rendering, or a split-mode window with no frame yet, is not on screen and gets nothing.
- Events carry window coordinates, measured from that rect's corner. A renderer forwards them to its client as they come.
- Window 0, the background under every window, belongs to the WM. Pointer events over no window and keys with no focused window go to the WM alone, so the broadcast exception of F4a′ is gone. The desktop shell draws in a window of its own (role Background, as forum-dock does), and gets its input there.
- Verified in the amd64 VM, split mode with the renderer jailed, using the injector (`FRESCOD_INPUT_SOCK`) on `atrium-surfaces-demo` (`SURFACES_STILL=1`, which prints the input each connection gets). A click on the background reached only the WM. Clicks on A, on an undrawn (transparent) part of B, and on C each reached that window's client and the WM, in that window's coordinates. A key went to the focused window C.
- Hit-testing was by rect at first, so an undrawn part of a window still took its clicks. F4c′ fixes that.

### F4c′. Clicks go where the user sees. Done.

The risk is clickjacking: a window that is mostly transparent, placed over another app, would take the clicks meant for the app showing through it. Input regions declared by the app would not help, because a hostile app declares its whole rect. So frescod decides from the pixels.

- Each composed layer carries an alpha probe built from the frame it was drawn from (`reference::alpha_at`, which matches the kernels' alpha exactly; tested against `render` on fuzzed frames). A pointer over a pixel with alpha below `MIN_HIT_ALPHA` (16, about 6%) passes through to the window underneath, so a veil too faint to notice cannot catch clicks.
- It works the same in split mode (the frame the broker checked) and in-process mode (the frame the backend packed). The Vulkan backend has no per-window frames, so its windows hit by rect.
- Verified in the amd64 VM, split mode, renderer jailed: a click on B's undrawn part over A went to A at A's coordinates; one on B's undrawn part over the background went to the WM alone; clicks on B's drawn rect and on C's half-transparent background went to B and C.

Still to do, with F4f: an "obscured" mark on input when another app's visible content overlaps the target window, so sensitive UI (password fields, Navigator permission prompts) can refuse a click that may have been steered. It needs a field in the input events, so it waits for the wire change F4f makes anyway.

### F4d. Trusted chrome. Done (split mode).

- frescod builds its own scene from its own state, packs it like any window and composes it as the top layer (`frescod/src/chrome.rs`). No client or renderer contributes to it.
- **The strip.** The top 24 pixels of the screen are frescod's alone: an opaque layer above everything, so no app pixel ever shows there. It names the focused window's origin. An app can paint a look-alike badge anywhere in its own window, but never in the strip, so the strip is the one place a user can trust. An in-window badge was tried first and dropped for exactly that reason: an unfocused window could paint an identical one.
- **The focus ring.** A 2 px ring just inside the focused window's edge, in the same colour as the mark before the origin in the strip, ties the strip's claim to a window on screen.
- **Text.** IBM Plex Mono, rasterized at build time (frescod build.rs) into coverage tables for exactly the characters an origin may contain (lowercase ASCII letters, digits and `.:/-[]_`). frescod parses no font file at run time, and a look-alike letter has no glyph to be drawn with: the chrome channel refuses an origin with any other character, so the Navigator must send hosts in punycode.
- **Clicks** on chrome pixels go to the WM, never to a window under them; transparent chrome pixels pass through (F4c′).
- **The chrome channel** (`FRESCOD_CHROME_SOCK`, `fresco_split::chrome`). Reaching the socket is the grant, as for the WM socket. The Navigator asks it to open a document's fresco connection (`OPEN_CLIENT`); frescod answers `OPENED` with a handle and the client end as an fd, and serves the connection with a renderer like any other. `SET_ORIGIN(handle, window, origin)` then names a window without trusting anything the document said; only the connection that opened a handle may set its origins, and handles are never reused.
- Verified in the amd64 VM with both renderers jailed, using `atrium-chrome-demo`, which plays the Navigator with two documents. Document 2 paints a fake badge in its own window. The strip named `https://bank.example` while document 1 had focus and `https://evil.example:8443` while document 2 had focus, and the ring moved with it (screenshots `frescod-f4d-chrome-*.png`). A click on the strip went to the WM.

- **The WM lays out below the strip.** `DISPLAY_INFO` carries `reserved_top`, the rows frescod's chrome holds (24 in split mode, 0 otherwise). forum-wm starts its screen there, so the bar sits just under the strip and documents under the bar. Verified in the VM: a document under forum-wm on a 1280x720 screen got 1280x624 (strip 24, bar 24, dock 48).
- **With no WM, a new window opens below the strip.** frescod opens every window at `(0, reserved_top)` until a WM moves it, so a session without forum-wm (per-app compositing, a bare Fenestra session) does not put an app's top rows under the strip. When the strip's height changes (a new scale), a window still at frescod's spot moves with it; a window placed by its app's hint, a WM or a drag stays where it is.

Still to do:
- The chrome is drawn only in split mode, where the chrome channel exists.
- Secure-input affordances come with F4f.

### F3. The broker, fuzzed through its own sockets. Done (split mode).

The broker reads only fixed formats: 96-byte records from renderers and from the chrome channel, and frame slots, which it copies out and checks against the size it decided. Both record decoders are fuzzed for canonical decoding (`fresco-split/tests/protocol.rs`, `tests/chrome.rs`: whatever decodes re-encodes to the same bytes; only origins of the allowed characters get through). Slots are fuzzed in `protocol.rs` and the frames in them by F2.

`atrium-split-fuzz` fuzzes the live broker. frescod runs it in place of every renderer, and it speaks the record protocol badly on purpose: mutated and random records, fds attached, the broker's own kinds, windows it does not have, corrupt or wrong-size slots. Two personas push on cost rather than parsing. A *staller* stops reading and keeps opening and closing windows. A *flooder* sends valid full-size frames as fast as the broker answers. The same binary plays a hostile Navigator on the chrome socket. `scripts/fresco-split-fuzz.sh` runs it all in the guest with forum-wm and an animated well-behaved client as the probe. It passes when frescod lives, nothing panics, the frame loop is never quiet for more than 15 s, and a well-behaved client is served at the end.

What it found, all fixed:
- **A renderer that stops reading froze the whole display.** Every send to a renderer was blocking, and the one in `WINDOW_CREATE` held that renderer's window lock, which the frame loop also takes. A staller filled its channel, its thread blocked under the lock, and the frame loop waited on the lock forever. Measured with stallers only: the display froze within seconds and never recovered, and no renderer was ever retired. Now the broker sends to renderers only with `Chan::send_now` (`MSG_DONTWAIT`) over a 256 KiB channel, and a renderer whose channel is full is retired. FreeBSD reports a full SEQPACKET socket as a short write, not `EAGAIN`, so both count.
- **Churn was unbounded.** A window open costs two slots, the compositor lock and a WM relayout. Fifty churning renderers kept the frame loop quiet for 40 s or more. Each renderer now has a budget of 480 records/s, and 2 window opens/s after a burst of 16. Past the budget its serving thread waits, so a flooder slows only itself.
- **A renderer outlived its client.** Renderers that ignore their client's hang-up kept their client id, so after a few minutes all 255 were taken and a new client was refused. The broker now keeps an unread copy of the client's socket, sees the hang-up itself, and retires the renderer.

Measured in the amd64 VM (TCG), 150 s mixed run with the Navigator: 261 hostile renderers and 2,527 Navigator-opened documents. Frame gap at most 4 s, at most 8 renderers alive at once, frescod's fds back to their baseline, no panic, and the client at the end was served.

Still open:
- **Connections per peer: capped.** One peer uid may hold 32 connections on a Fresco socket (`MAX_CLIENTS_PER_UID`). Every app has its own uid (portcullis.md §9.0), so this is a per-app limit. Verified in the VM: 40 connections from one uid, 32 kept, the rest refused. The last 64 free ids are a reserve: once only that many are free, a uid holding 2 or more is refused (`socket_server::may_take`). So colluding apps stop at 191 ids, and the rest go two at a time to apps that hold few; a new app still connects unless 32 more apps collude (the id is a `u8` on the wire). Verified in the VM: 8 uids asking for 40 each got 32, 32, 32, 32, 32, 31, 2, 2, and a ninth app got its 2. Connections the Navigator opens over the chrome channel are capped per chrome connection instead (64).
- **Renderer memory: capped by its jail.** `scripts/fresco-renderer-bundle.sh` builds the renderer's bundle with `[resources] memory = "512M"` and `cpu = 100`, plus the fonts its server-side text needs (the jail had none, so text failed there before). The launcher should pass `--require-memory-limit`, so a machine booted without `kern.racct.enable=1` refuses to start renderers instead of running them uncapped. A renderer touches its slots through its own mappings, so the slots count against its cap. Verified in the VM: a renderer that writes every slot it gets was killed at about 512 MiB, frescod reaped it, its jail went, and frescod's fds were back to baseline.
- frescod's RSS: a 600 s run (1,023 hostile renderers, seed 23, PASS) went from 34 to 65 MiB in three steps of about 10 MiB, at roughly 0, 4 and 5 minutes, then stayed flat (64.3 to 65.5 MiB over the last 4 minutes). That looks like allocator arenas settling, not a per-renderer leak: a leak of even 2 KiB per renderer would show as steady growth. A heap profile would settle the last 1 MiB.
- `FUZZ_GPU=1` adds the app GPU channel (F6 G2): `atrium-gpu-fuzz hostile` for the whole run, then `honest`. On gpusim 3d3700d plus the ABI rev 4 driver, a 60 s run passed except honest's VM-fault check (the work came back done, not EIO), because that gpusim predates VM-fault reporting (354fffb). The RDNA4 thread's run on 354fffb passes it.
- The WM socket still speaks the full envelope protocol. The WM is trusted (F3 allows it as "equally trusted"), so it is not fuzzed here.

### F4e. One GPU VM per window. Done (gpu renderer, 2026-11-05)

- Each window's `bin` and `raster` run in a VM of its own (`GpuCompute`'s `WinVm`), which maps only the kernels' code (read-only), that window's inputs, staging and ring (staging read-only to the GPU), and its surface.
- Compose runs in frescod's VM, which maps every window's surface read-only (`Vm::share`, VM_BIND2 `BIND_READONLY`; no driver change was needed) plus the scanout buffers. The compose heap is the span of those mappings: each layer's offset is its surface's VA minus the lowest, in words, so `compose.comp` is unchanged; frescod refuses a span over 16 GiB.
- Ordering: one submission per drawn window in its VM, each signalling that window's syncobj, then compose. ~~The driver starts another VM's work on a queue only once the queue is idle, so compose sees every raster~~ (true of the old single-ring SUBMIT; with a user queue per VM, 5c, rasters and compose can run side by side, and compose never waits on a raster: F4j).
- A window that is resized or new gets a fresh VM and surface; a closed window's VM goes with it.
- Verified on gpusim 354fffb with the ABI rev 4 driver: three windows draw (`frescod-f4e-per-window-vms.png`). With `FRESCOD_GPU_ISOLATION_PROBE=1`, windows 2 and 3 raster to the address window 1's surface has in frescod's VM: both fault (EIO, `isolation.vm_faults` 2), and window 1 is drawn intact (`frescod-f4e-isolation-probe.png`). In the one-VM design that write would have landed in window 1.
- The compute (Tier-2) renderer gets the same protection another way: F4g.

#### Shared surface lifetime on the native GPU ABI

The compositor reserves a duplicate VM descriptor before binding each shared surface. On driver ABI revision 5 the imported BO uses this descriptor to unbind on drop. A failed raw `Vm::import` leaves its input descriptor with the caller. Older drivers without `VM_UNBIND` keep the mapping until the BO closes.

Run `(ulimit -n 24 && bo_share --import-lifetime)` in a dedicated guest process. With one descriptor available the pre-fix library accepted a read-only share it could not explicitly unbind. On arm64 FreeBSD with the gpusim device the fixed library refused both share and import. The same transferred descriptor succeeded after capacity was restored and the first compositor binding was dropped. After the producer handles closed, a duplicate bind still reported `EBUSY` and the imported BO retained the five test bytes. Kernel VM and BO counts started and finished at zero. The run exercises the binding used by window composition. Receipts are in `scratch/fresco-engine-extension-20261129/import-gpusim-final`.

**Retained renderer output BO import and release tracking (2026-11-30).** The split wire protocol (`fresco-split`) adds canonical fixed-size records `OutputImport` (renderer → broker, carrying one `SCM_RIGHTS` BO fd, non-zero `output_id` and `generation`, bounded `width`/`height`/`bytes`, and completion `fence`), `OutputRetire` (renderer → broker), and `OutputReleased` (broker → renderer). `fresco_split::output_lease::OutputImportTable` bounds live + pending-unbind entries (`MAX_OUTPUTS_PER_WINDOW = 8`, `MAX_TOTAL_OUTPUTS = 512`, `MAX_INFLIGHT_FRAMES = 64`), rejects cross-owner or stale-generation requests fail-closed (preserving owner and generation high-water marks across `OutputRetire` until explicit window destruction), and pins every imported BO and its paired `Output` lease token across overlapping compositor frames (`begin_compose` / `end_compose_with`). Superseding imports, `OutputRetire`, `WindowDestroy`, and client disconnect (`reap`) never free an in-flight output early, and unpinned releases queue in `pending_unbind` so the compositor loop always drops the broker BO fd and unbinds/drops `GpuCompute`'s imported `Bo<'a>` (`VM_UNBIND` + `close`) strictly before retiring the `Output` lease and sending `OutputReleased` back to still-connected renderers. Live native R9700 hardware observation of compositor-import release remains a hardware gate.

### F4g. Compute renderer: renderers raster their own windows. Done (2026-11-05)

The CPU counterpart of F4e. With the compute renderer (the default), frescod never rasters a client's scene; each client's jailed renderer does.

- frescod tells the renderer in `CLIENT` (`pixels`, a new word) to raster. The renderer packs its window as before, runs `bin` and `raster` with the Tier-2 kernels inside its jail, and writes the finished pixels to its slot (`FRP1`: magic, seq, width, height, reserved zeros, then `width * height` words).
- frescod checks only the header (magic, the size it gave the window, the reserved words) and copies the pixels out once (`slot::read_pixels`). Any pixel value is fine to compose. Compose and hit-testing (F4c′, from the pixels' alpha) run in frescod, as do the background and the trusted chrome (F4d), which are frescod's own.
- Slots are sized to the window (`pixel_slot_bytes`); when the WM makes a window bigger, frescod sends new slots before the new size.
- The kernels come compiled with the bundle: `scripts/fresco-renderer-bundle.sh` runs `fresco-renderer --seed-kernels` into `usr/local/share/fresco-kernels`, so the jail neither compiles nor writes code. A renderer with no kernels in pixel mode exits, and the client gets no window, never one rastered in frescod.
- So a frame that found a bug in the kernels (F2's bounds checks are the other line) would hit only its own renderer's memory, which holds only its own client's windows; the 512 MiB cap covers the extra raster memory.
- `FRESCOD_SPLIT_PIXELS=0` sends frames to frescod again (as before F4g). The gpu renderer keeps taking frames: F4e confines its raster per window on the GPU.
- Fixed on the way: `Tier2::seed_cache` wrote kernels where the loader no longer looked (`v4/` instead of `v4/<arch>/`, since `affaa3e`), and frescod as `_frescod` could not write the system shader cache. frescod now uses `FRESCO_COMPUTE_CACHE`, else the system cache if writable, else a private 0700 directory of its own in the temp dir.
- Verified in the amd64 VM: frescod as `_frescod`, renderers jailed by portcullisd as `_fresco-render`, `atrium-surfaces-demo` drawn from the renderers' pixels (`frescod-f4g-pixel-mode.png`, the same picture as with frames). `fresco-split-fuzz.sh` passes in both modes (90 s each): hostile renderers write pixels of any value and size, frames where pixels belong, and bytes (`FUZZ_PIXELS=0` fuzzes the frame parser as before).

### F4h. A per-client budget in the renderer: refuse, don't kill. Done (2026-11-14)

Asked by Shankar (officina.md §10.5): a huge document must not take down compositing. Split mode already keeps a big scene in its own renderer; what was left is that an app growing its scene without bound ended when its renderer passed the 512 MiB cap and was killed, which looks like a crash.

- The frontend (`fresco-scene-server/src/budget.rs`) counts what each client holds, across its windows: nodes, node-parameter bytes, bound texture bytes (width × height × bytes per texel) and glyph atlas pages. Each window keeps a ledger by node (and slot) id, so whatever removes a node (a clear, a group's subtree, a disconnect, the window closing) gives its share back.
- An op that would pass a limit is not applied. The client gets `EV_BUDGET_REFUSED` (`BudgetRefusedEvent`: window, `budget::*` resource, the refused node or slot id, used, limit; `fresco_client::Event::BudgetRefused`), once per window and resource until an op of that resource goes through again, so a client stuck sending is not flooded. It evicts and sends again.
- Limits (`fresco_protocol::budget`): 262,144 nodes, 64 MiB of node parameters, 96 MiB of textures, 32 atlas pages (1 MiB each). Officina keeps about 5,000 nodes per window; a 1440p sheet is about 1,500 cells. With the windows' pixels this stays under the cap.
- A new font size past the page limit first evicts the pages no text run draws from (their slots are freed in the renderer); only if all are in use is the run refused. `OP_TEXT_MEASURE` past it answers zeros and sends the refusal.
- Found on the way: the scene server's CAS kept every texture blob ever sent, bound or not, so an app cycling textures grew its renderer forever. It now keeps only blobs a slot is bound to and those sent since the last upload pass.
- `OP_BUDGET` (65,536 kernel ops per frame after culling) still drops whole nodes at pack time; this budget is the memory side, that one the per-frame raster side.
- Noisy-neighbour gate (`scripts/fresco-noisy-neighbour.sh`, `atrium-noisy`, frescod's `FRESCOD_FRAME_STATS`): a small victim window at 60 fps, alone and then beside a hog sending a million nodes and a hog drawing 65,536 overlapping translucent full-window fills a frame. Compute renderer, cloud amd64 VM (TCG, so only the two phases are compared), 2026-11-14: 0 failed. The victim kept 92 % of its frame rate (3.69 vs 4.00 new frames/s under TCG) and its p99 gap grew 263 to 359 ms; the nodes hog was refused at node 262,145 (`used 262144 limit 262144`), told once, and stayed connected; the fills hog stayed connected; frescod ran on. Under TCG the hog needs `LOADED=160` to reach the node limit.

### F4i. A shipped frescod refuses the unsplit modes. Done (2026-11-14)

`FRESCOD_SPLIT=0`, `FRESCOD_RENDERER=vulkan` (split mode stays off with it), `FRESCOD_SPLIT_PIXELS=0` (frescod rasters clients' frames), `FRESCOD_RENDERER_LAUNCHER` (renderers outside portcullisd's jails) and the test modes `FRESCOD_GPU_ISOLATION_PROBE` / `FRESCOD_GPU_ONLY` each put clients' scenes or their raster back into frescod, or out of their jails, where one huge scene could stall the whole screen. They stay for development.

- A shipped frescod (run as `_frescod`, 65010, or installed as `atrium-frescod`, which is what `40-atrium-frescod.toml` does) checks its environment first thing (`fresco_split::production::check`) and exits 78 (`EX_CONFIG`) naming every development setting it found. It never falls back to an unsplit mode by itself.
- Development runs (`frescod` as root from the VM scripts) are unchanged.
- Gate: `scripts/fresco-production-gate.sh` runs the policy's tests and checks that the shipped service runs `atrium-frescod` as `_frescod` with none of those variables, and that no install or launch file sets them; `... vm <frescod>` also starts it as `atrium-frescod` in the VM with each setting and expects exit 78. Cloud amd64 VM, 2026-11-14: PASS (8 checks).

### F4j. GPU renderer: compose never waits on a window's raster; frames far too costly are not drawn. Done (2026-11-14), needs a gpusim and an R9700 run

The other half of officina.md §10.5: with the GPU renderer every window's raster runs on the shared GPU before compose, so one window whose frame takes very long (within `MAX_OPS`: thousands of large overlapping translucent fills) could hold up the whole screen.

- **Two surfaces per window** (`WinVm::surfaces`, both mapped read-only into frescod's VM). Compose reads the *front*, the last drawing that finished. A raster writes the other: a DMA copy of the front first (the damage is against it), then the scroll moves and the dirty tiles. When its syncobj reaches the raster's value the two swap, the window's version goes up and the change log gets the rect it drew, so compose recomposes only that.
- **No waiting.** frescod submits every changed window, then gives them together at most 2 ms (`QUICK_RASTER_US`) to land; whatever has not lands later, and compose shows those windows' previous drawings. While a raster is out the window gets no new raster (its changes wait for the next frame), and frescod's loop polls every 2 ms (`RASTER_POLL`) for it to land (`Backend::raster_landed`), then shows it. A raster running past 100 ms is logged once. A window is composed from its first finished drawing on, never from an empty surface.
- This also closes a race: with a user queue per VM nothing ordered compose after the rasters on silicon, so compose could read a surface while it was being drawn.
- **Cost estimate (H6).** Before submitting, `fresco_compute::cost::estimate` sums, over the frame's ops, the dirty pixels each op's tiles cover, weighted by kind (fills 4, textures and isolated layers 2, the rest 1), plus the mask scan: O(ops x dirty rects) on the CPU. A frame over `cost::FAR_OVER` (2^31 pixel-ops, about 580 opaque full-window layers at 1440p) is not drawn: the window keeps its last frame and its client gets `EV_BUDGET_REFUSED` / `budget::RASTER_TIME` (once, until one of its frames fits again; in split mode the broker passes it to the renderer as `RASTER_REFUSED`). Below that, slowness is not refused (the hardening note's "legitimate content can be expensive"): the no-wait rule handles it. `FRESCOD_RASTER_LIMIT` sets another ceiling, for measuring.
- **gpusim run, 2026-11-14** (the Mac's arm64 HVF VM, gpusim `b035966`, 1920x1080). `scripts/vm-gpu-scroll.sh`: PASS, the gpu renderer's screen equals the compute renderer's bit for bit after a whole-pixel (7 px x 12, offset -84) and a fractional (6.5 px x 12, offset -78) scroll; a gpu frame takes 2.7-3.0 s on gpusim. `scripts/fresco-noisy-neighbour.sh`: compute (headless) 0 failed (victim 4.27 -> 4.24 new/s, the PNG writer's pace; p99 468 -> 412 ms); **gpu 3 failed**, for three reasons found:
  - *Compose does wait on rasters here.* Every VM's GFX work goes to one kernel-rung hardware queue (`Queues::for_engine`), so the nodes hog's raster (estimate 10.4M pixel-ops, ~1 min on gpusim) holds the queue; compose's submit gets EBUSY after the driver's 2 s wait, and `GpuCompute::submit`'s EBUSY fallback then waits for every window's raster for `FRESCOD_FLIP_TIMEOUT_MS` (frescod's loop stops: victim gaps 56-61 s, no stats). Once a queue sat 600 s and the hang check stopped it; frescod exited "Device busy". The no-wait design needs a queue per VM (user queues) or compose ahead of rasters.
  - *A refused raster leaves the victim alone.* With `FRESCOD_RASTER_LIMIT=1000000` the nodes window is not drawn (10,406,808 over 1,000,000), its client is told `RASTER_TIME` once and stays connected, and the victim keeps 5.0-6.5 new/s (p99 242-328 ms) against 5.1 alone.
  - *The fills hog runs its renderer out of memory before any cost check.* A fill's block holds 18 words per tile of its box: a full-window fill at 1280x800 is ~288 KB, 65,536 of them ~19 GB. The frame budgets bound lines and list entries, not these words (and the fill cache keeps every block), so the renderer reached 2.6 GB in 3 s and the guest's OOM killer took frescod, jaild and portcullisd. Same with the renderer from before this run. Needs a frame budget on fill block words, checked before `fill::prepare`.
  - A packed frame larger than its slot (24 MiB) was dropped without a word to the client; the renderer now tells it `RASTER_TIME` with the frame's estimate (seen: 5.3e10 over 2^31). `FAR_OVER` itself was never reached by a frame that got as far as frescod.
- **Fixes after that run (2026-11-14):** (1) `fill::MAX_FRAME_BLOCK_WORDS` (4M words, 16 MiB) bounds all fills' blocks in a frame; past it later fills are dropped (`FRAME_BUDGET`) without being prepared, so they never reach the cache either. (2) frescod no longer waits or exits on EBUSY: a window raster the GPU did not take is skipped (the window keeps its drawing and rasters on a later pass); a compose it did not take leaves the screen as it is (no flip) and the loop tries again on its next pass (`GpuCompute::retry` via `raster_landed`). On gpusim's one shared engine the victim still waits for the hog's raster to finish (the engine cannot preempt it); bounding that needs rasters split into short submits or a queue per VM on the engine, and on silicon MES time-slices user queues.
- **Re-run with those fixes (gpusim, Mac arm64 VM, 2026-11-14, cut short when the VM was handed back; no scroll re-check).** frescod stays up and its loop keeps going (a stats line every 10 s, no "Device busy" exit); the fills hog stays connected and its renderer stays at ~250 MB (was 2.6 GB in 3 s, then the guest's OOM killer); the nodes hog is told resource 1 at 262,144 and stays connected; frescod ~240 MB. The fills hog is not told `RASTER_TIME`: with the block budget its frame fits and is drawn (0.1-0.2 new/s). The victim still falls from 4.7 new/s alone to 0.1-0.9 loaded (p99 gap 6.1-16.3 s): gpusim's one engine runs the hog rasters (logged "raster running 4545 ms", "6064 ms") without preemption, and the driver's submit still waits up to 2 s for the shared queue before EBUSY. Stopping frescod afterwards took the hang check stopping a stuck queue (VMID 4).
- **Sliced rasters (2026-11-14), after Shankar: "the small app still slowed badly - this is the thing we are trying to avoid".** The re-test showed why: a window's raster went as one submit of any size up to `FAR_OVER`, and on gpusim every VM's work shares one queue, so compose and the victim waited behind the hog's whole raster (4-6 s there). On silicon each queue fd is its own MES user queue (atrium-gpu-amd `rs/uqueue.rs:221`), but all at one priority on shared compute units, so a large enough raster still crowds compose. Now:
  - `fresco_compute::cost::split(f, tiles, budget)` cuts a frame's raster into slices of about `budget` pixel-ops, in run order: bin parts by op workgroups (each op costs `BIN_TILE_COST` per tile it covers), then raster parts by tile rows, a row over budget cut into column pieces. A cheap frame is one slice. `Stream::frame_part` / `Rdna4::record_part` record one slice (the bin dispatch started at its first workgroup, the raster per tile rect as before); oracle case `fresco_sliced` checks the sliced recording equals the whole frame on the device.
  - frescod submits a window's first slice (after the front copy and the moves) with the frame, and each further slice only once the one before is done (`GpuCompute::pump`, each pass of the loop, no deadline). So another window's frame and compose wait behind at most one slice, whatever a client sends; the hog's drawing fills in over many frames and shows only when complete.
  - The slice budget is learnt: a slice cut to the budget that took t µs means the GPU does cost/t pixel-ops a µs here; the budget aims at `SLICE_US` (4 ms, `FRESCOD_RASTER_SLICE_US`), believes slower at once and faster halfway, starts at 2^20 and stays within [2^12, `FAR_OVER`]. frescod sees completion late (2 ms polls), so it errs towards smaller slices.
  - `FAR_OVER` stays the never-draw ceiling; isolation now comes from slicing.
- **Sliced run, gpusim, Mac arm64 VM, 2026-11-14 (40943bd plus two fixes).** As shipped in 40943bd the victim still stalled (0.1-0.2 new/s loaded, gaps 5-15 s): the hogs' first slices went at `SLICE_START` (2^20 pixel-ops, ~13 s each on gpusim), and a frame's slices were cut once, at submit, so the fills window ran 251 slices of ~1M after the budget had dropped to 4,096. Fixed: `SLICE_START` 2^14, and `pump` cuts a window's remaining raster again (`cost::split_raster`) when its next slice is over twice the budget. With the fixes, settled numbers: victim alone 7.6 new/s (p99 222 ms), with both hogs 1.5-2.1 new/s (p99 0.6-0.9 s), against 0.1-0.2 and 5-15 s before; frescod up all along, renderers ~270 and ~200 MB, both hogs connected, nodes hog told resource 1; the fills hog's frames now fit and draw (0.2-0.5 new/s), so it is never told `RASTER_TIME` (the gate's check for that no longer applies). The gate's averages include start-up (first composes ~10 s), so its ratio reads 1.55/0.80 (pass) in one run and 1.35/2.27 (fail) in another; the settled ratio is ~0.25. Still short of 0.8 on gpusim: (1) every pass pumps one slice per window, and gpusim's one queue runs them in turn, so each victim frame waits for compose plus one slice per hog (each submit also waits in the driver's `wait_idle`); (2) `learn` times a slice from its submit, so it counts the wait behind other windows' work and the budget sits at `SLICE_MIN` (4,096) even with `FRESCOD_RASTER_SLICE_US=50000`. Next: give the hogs a shared GPU-time share per frame (round-robin, not one slice each per pass) and learn from slices that ran alone. `vm-gpu-scroll.sh`: 7 px and 6.5 px both equal compute bit for bit once settled (a fractional redraw now lands in 7-11 s of slices, so settle longer than 60 s).
- **One later slice at a time (2026-11-14, after the gpusim run above).** Each pass used to submit a later slice for every costly window, so the victim waited behind compose plus one slice per hog, and slices were timed from submit, counting the wait behind other work (the budget sat at its minimum). Now later slices go one at a time across all windows, round robin (`GpuCompute::bg`); a frame's own work (compose, each window's first slice) waits behind at most one. A slice timed while none of a frame's own work went ran alone and teaches the budget both ways; one that shared the GPU may only raise it.
- **Round-robin slices (efca7fe), gpusim, 2026-11-14.** As pushed, the victim held 4.3-7.8 new/s settled with both hogs but collapsed every ~minute (10-12 s gaps): `pump` cut a window's remaining raster again on every pass, because one tile (never cut) costs over twice the budget, and each cut is O(ops x tiles) on frescod's loop (the fills window: ~3,900 slices recut per pass). Fixed: cut again only when the budget has at least halved since the last cut (once in the run). Then, settled: victim alone 8.6 new/s (p99 210 ms); with both hogs 8.4-11.6 new/s (p99 234-503 ms), one dip to 1.9 (3.3 s); a second run: alone 5.0 new/s (p99 251-338 ms), with both hogs 6.5-7.9 new/s (p99 283-323 ms); budget ~4,096-5,400 pixel-ops (`SLICE_MIN`-bound on gpusim). Gate: 1 failed, only the fills hog's `RASTER_TIME` (its frames fit now). Left: one ~10 s stall as the hogs connect (lldb: frescod in the frame-pacing `flip_done.wait`, main.rs ~677, and in `pump`'s submit in the driver's 2 s `wait_idle`; their first frames' uploads and first slices sit ahead of compose on gpusim's one queue). `vm-gpu-scroll.sh` 6.5 px: equal to compute bit for bit. The hog run drives gpusim to 600 % CPU on the Mac: keep runs short.
- **To do:** measure on the R9700 what a window raster costs per pixel-op, to set `FAR_OVER` from time rather than from a guess. Each R9700 run needs Shankar's go.

### F4f. Secure input for passwords (waits on F5 and Navigator C0)

- A password field is marked in the window's semantic tree, and the broker validates the mark (§6.4).
- Keystrokes while that field has focus go to the broker's request builder, never to the renderer. The renderer is told only how many bullets to draw.

## Order

F4b, then F4c (and F4c′), then F4d. F4f follows once F5 and the vault exist. F4e, F4g, F4h, F4i and F4j are done (F4j waits on a gpusim run).

## Decisions taken (recommended; say if you want otherwise)

- **One renderer per client connection, not per window.** An app's windows are one trust domain, and the Navigator opens one connection per document, so for web content this is per document anyway. It also avoids moving one client's windows across processes.
- **Client ids.** Client ids were a wrapping `u8` counter, so after 255 connections a new client could get the id of a live one, and with it that client's windows. Fixed alongside F4a′: a new connection takes a free id, and is refused if all 255 are in use. F4b replaces them with broker-issued 32-bit ids.

### Presentation of guarded scene commits

After `OP_SCENE_TRACK_PRESENTATION` a window’s `FRAME_READY` carries the committed
scene number sampled with its drawing. Other clients keep zero in these reserved words.
The broker snapshots both together. A guarded window can spend a
`CONSUME_FRAME_PROMPT` press for a specific scene number and window token.
Frescod records the commit when the output flip containing the complete window lands.
The GPU backend checks the surface actually composed, and headless mode records a
successful capture. The press must have been minted after presentation. A zero scene
number cannot authorize a frame-bound prompt.
