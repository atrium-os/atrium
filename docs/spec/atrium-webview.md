# Atrium Web-UI Apps — Cleanroom HTML/CSS + WebAssembly on Fresco

**Status:** proposed design (2026-12-31), for review. Nothing built.

**Related specs:**
[insula.md](insula.md) (§0.5–0.6 category collapse, §3.3 WASM-IR distribution),
[app-composition.md](app-composition.md) (Core / `[[workers]]` / system services),
[limen.md](limen.md) (cross-jail embed broker & roles),
[atrium-navigator.md](atrium-navigator.md) (§3.1 JS-free client invariant, §3.2 WASM-AOT),
[atrium-navigator-legacy-web.md](atrium-navigator-legacy-web.md) (§5.2, §6, §11),
[navigator-islands.md](navigator-islands.md) (jailed Ladybird + native Fresco painter + Limen media),
[peregrinus.md](peregrinus.md) (§5.1 shared runtimes, §10.1 invariants I1–I6, §11 Columen, §12.9–12.10 GTK4/GSK & Qt 6 native scenegraph),
[pons.md](pons.md) (unmodified Electron in Vaahana micro-VMs),
[fenestra.md](fenestra.md) (remote Fresco scenegraph & §14.5 browser viewer),
[atrium-bundle-format.md](atrium-bundle-format.md),
[opifex.md](opifex.md),
[atrium-visual-language.md](../design/atrium-visual-language.md) (§14, §17),
[LICENSING-POLICY.md](../LICENSING-POLICY.md).

---

## 0. Thesis and scope

HTML/CSS UI and WebAssembly are too entrenched in the broader developer ecosystem to expect every third-party developer to rewrite their UI in Rust + Pergola. At the same time, **Chromium/Electron is structurally incompatible with Atrium**:

- **Licensing:** Blink retains LGPL files from WebKit/KHTML ([atrium-navigator-legacy-web.md §11.3](atrium-navigator-legacy-web.md#113-the-shortlist-and-what-the-licensing-policy-decides)) and Electron bundles copyleft media components.
- **Security & trust model:** Electron fuses an ambient-authority Node.js process with an in-process RWX JIT, a duplicated browser sandbox (`userns`/seccomp), and monolithic IPC — the exact anti-pattern [app-composition.md](app-composition.md) exists to eliminate.
- **No clean scenegraph seam:** Unlike GTK4 (`GskRenderNode`) and Qt 6 (`QBackingStore`/`QPainter`), Chromium splits painting across Blink → `cc::DisplayItemList` → Mojo → Viz → Skia/Dawn with internal ABI churn every ~4 weeks.
- **Footprint & duplication:** Every Electron app ships a ~250–400 MB copy of a browser, compositor, text shaper, network stack, and media decoder — all services Atrium already provides natively.

This spec defines **Tier B** — a cleanroom, privilege-separated **HTML/CSS + WebAssembly app model on Atrium's native Fresco scenegraph**:

> **One sentence.** Invert Electron: keep capabilities in a small **App Core** jail (native ELF, WASM-AOT, or a tiny generic Core), run the UI in a **zero-capability, JIT-off, Capsicum-confined Limen `web-view` worker** backed by a **shared Opifex runtime**, give **WebAssembly direct access to the arena DOM with zero JavaScript required**, and emit **native retained Fresco scenegraphs** directly into `frescod`.

### Explicit non-goals

- **Not a replacement for Pergola.** Native Rust + `Pergola` + `atrium-chrome` remains Atrium's primary and flagship toolkit.
- **Not an unmodified Chromium/Electron compatibility layer.** Unmodified Electron apps (Claude Desktop, VS Code, Slack) stay in the Vaahana micro-VM lane with Peregrinus Phase 1 (SSD chrome, HiDPI, `portal.Settings`, `DBusMenu` → `forum-bar`) and [Pons](pons.md).
- **Not a browser for arbitrary remote URLs.** Remote websites and SaaS web apps belong to Navigator (document lane + Tier A whole-page jailed Ladybird islands in [navigator-islands.md](navigator-islands.md)).
- **No Node.js, no raw filesystem/network in the UI worker, no RWX JIT.**
- **Zero app-specific code in `portcullisd`/`jaild` and zero new kernel syscalls.**

---

## 1. Position relative to Atrium's existing UI lanes

Our GTK4/GSK ([peregrinus.md §12.9](peregrinus.md#129-gtk4gtk3-atrium-integration--gsk-native-scenegraph)) and Qt 6 ([peregrinus.md §12.10](peregrinus.md#1210-qt-6--qt-5--kdekirigami-atrium-integration)) implementations proved two lessons that carry directly here:

1. **Vector scenegraph parity is practical** when the renderer emits native Fresco primitives (`RECT_ROUNDED`, `FILL`, `GLYPH_RUN` / `Node::Glyphs`, `Scroll`, `GROUP_FLAG_ALPHA_MASK`, `ATRIUM_CORE_TEXTURE_PERSP`) with **tight per-node raster fallback** rather than whole-window pixel taint.
2. **Atrium visual parity comes from a single token source of truth**: `pergola/src/theme/tokens.rs` generating guest stylesheets (`gtk.css`, `atrium-{light,dark}.qss`), locked by `pergola/tests/atrium_token_parity.rs`, updated live on `frescod` `OP_APPEARANCE`, with `forum-wm` owning SSD chrome and `forum-bar` owning lifted global menus.

Where GTK4 and Qt 6 used pure-MIT `LD_PRELOAD` interposers inside a Linux micro-VM because they targeted *unmodified* foreign binaries, Tier B targets **cleanroom Atrium `.insula` bundles** — so there is no VM, no Wayland shim, and no interposition hack. The engine runs directly inside a native Limen worker jail and speaks `fresco-client` directly.

| Lane | Target | Isolation | Scenegraph | JS in Atrium runtime? |
|---|---|---|---|---|
| **Native** | First-party & flagship apps (`Pergola` + `atrium-chrome`) | Portcullis jail + `[[workers]]` | Native Fresco | None |
| **Tier B — Web-UI (this spec)** | HTML/CSS + WASM apps & migrated SPAs | Core jail + zero-cap Limen `web-view` jail | **Native Fresco** | **None** in default `atrium-dom` profile; isolated JIT-off `LibJS` in `ladybird` compat profile |
| **Tier A — Navigator** | Remote websites & hosted SaaS apps | Navigator broker + per-origin jailed Ladybird | Native Fresco (`navigator-ladybird`) | Isolated per-origin JIT-off `LibJS` |
| **Peregrinus (GTK4 / Qt 6 / Win32)** | Unmodified Linux & Windows desktop apps | Vaahana runtime / micro-VM + `peregrinus-bridge` | Native Fresco (`FEN1` v2 sideband / `rt/win`) | None |
| **Peregrinus VM + Pons** | Unmodified Electron apps (Claude, VS Code) | Vaahana micro-VM (`vmm.ko`) | Pixel + Phase 1 SSD / `DBusMenu` / `portal.Settings` | Inside guest VM only |

---

## 2. Architecture and privilege separation

Tier B applies [app-composition.md](app-composition.md)'s core rule — **holding capabilities and parsing/executing UI never happen in the same process** — to web-technology apps:

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  Signed .insula bundle  +  [[shared-runtime]] org.atrium.runtime.webview-*  │
│                                                                              │
│  ┌─────────────────────────────┐  typed, bounded  ┌───────────────────────┐  │
│  │ App Core (Portcullis jail)  │◄── Limen role ──►│ web-view UI Worker    │  │
│  │ • per-(persona, app) uid    │    channel       │ (Limen embed jail)    │  │
│  │ • native ELF, WASM-AOT, or  │  (postcard, no   │ • separate worker uid │  │
│  │   generic runtime Core      │   raw FDs to UI) │ • Capsicum cap_enter  │  │
│  │ • holds atrium.toml caps    │                  │ • ZERO capabilities   │  │
│  │ • owns top-level window,    │                  │ • ZERO network / fs   │  │
│  │   atrium-chrome / SSD, and  │                  │ • ZERO Node.js        │  │
│  │   forum-bar app menus       │                  │ • JIT OFF (W^X clean) │  │
│  │ • mediates Nuntius, Arca,   │                  │ • RO bundle ui/ only  │  │
│  │   Scrinium, Tabula, Praeco, │                  │ • emits native Fresco │  │
│  │   Prelum, Monstrator        │                  │   scenegraph directly │  │
│  └──────┬───────────────┬──────┘                  └───────────┬───────────┘  │
│         │               │                                     │              │
│         │ [[workers]]   │ Limen sibling embeds                │ embed slot   │
│         ▼               │ (<atrium-embed> boxes)              ▼              │
│  Zero-cap compute /     ▼                                  frescod           │
│  parse workers     media-player / pdf-viewer /        (owns composition,     │
│  (native/WASM-AOT) native Fresco canvas                input, chrome,        │
│                                                        Fenestra streaming)   │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 2.1 The three process roles

1. **App Core (trusted within the app's own grant set):**
   - Runs as the app's normal Portcullis jail and per-(persona, app) uid.
   - Holds every capability declared in `atrium.toml` (`storage`, `net-fetch`, `arca`, `embeds`, `clipboard`, `notify`, `printing`, `links.open`, `status-item`).
   - Owns the top-level Fresco window (`forum-wm` SSD chrome or a thin `atrium-chrome` header/command-palette shell) and pins the `web-view` slot inside it via `limend`.
   - Publishes top-level menus to `forum-bar` (`SetAppMenu`), holds `Tabula` compositor activation tokens (`<= 1 s`), and validates every RPC from the UI worker against `atrium.toml` and user gestures.
   - **Three Core authoring options:**
     - **Native Rust/C ELF** (full Atrium SDK).
     - **Portable WASM-AOT Core** (`form = "ir"` compiled by Opifex via Cranelift to native ELF linked against `libatrium.so`, per [insula.md §3.3](insula.md#33-ir-distribution-optional)).
     - **Generic declarative Core** (`bin/atrium-web-core`, shipped in the shared runtime) for pure HTML/CSS/WASM apps that need no custom backend code beyond standard Atrium service bindings declared in `atrium.toml`.

2. **`web-view` UI Worker (untrusted, zero capabilities):**
   - Started by `limend` → `portcullisd` under a dedicated worker uid, entering Capsicum capability mode (`cap_enter(2)`) immediately after opening its embed Fresco connection, Limen channel, read-only `ui/` directory descriptor, and read-only system font descriptors.
   - Holds **no** network socket, **no** writable filesystem, **no** access to the app's overlay volume, **no** `Arca` socket, **no** `Tabula` token minting, and **no** raw GPU device fd.
   - Receives pointer/keyboard input directly from `frescod` only while its slot is focused and unobscured.
   - Emits **native retained Fresco scenegraph nodes** directly on its embed connection.

3. **Optional `[[workers]]` and Limen sibling embeds:**
   - Untrusted file/protocol parsers and heavy WASM-AOT compute tasks run in `[[workers]]` jails ([app-composition.md §4](app-composition.md#4-level-2-workers-declared-in-the-manifest)), isolated from both the Core's grants and the UI worker.
   - Media playback (`<video>`/`<audio>`), PDFs, pickers, and high-FPS custom canvases run as **Limen sibling embeds** pinned above the `web-view` slot (`SlotBind.z`), using the exact sibling-placement protocol already established in [limen.md §2.1](limen.md#21-doc-viewer) and proven in [navigator-islands.md §6](navigator-islands.md#6-media).

### 2.2 Security invariants (W1–W7)

| Invariant | Statement |
|---|---|
| **W1** | **No capability outside `atrium.toml`.** The UI worker holds zero capabilities; only the Core accesses manifest-granted services. |
| **W2** | **Server-side authority.** `fresco-scene-server`, `limend`, `portcullisd`, `forum-wm`, `tabulad`, and `arcad` enforce all structural, memory, rate, and permission bounds. The Core treats every UI-worker message as hostile. |
| **W3** | **Zero ambient authority in UI code.** No Node.js, no `fs`, no `child_process`, no raw sockets, and no `Arca` secrets/cookies/tokens ever enter the UI worker's address space. |
| **W4** | **No RWX JIT.** `JIT` is off by default across all Tier B workers; `kern.elf64.allow_wx=0` (`MAP_WXORX`) and Capsicum hold unconditionally, and Columen v1's no-dual-mapping rule holds without modification. |
| **W5** | **Persona data isolation.** Persistent app state lives strictly in the app's per-(persona, app) encrypted Tessera overlay or `Arca`, owned by the Core; the UI worker persists nothing on disk. |
| **W6** | **Zero daemon/kernel special cases.** Zero app-specific code in `portcullisd` or `jaild`; zero new kernel syscalls or kmods. |
| **W7** | **Strict local-bundle UI assets.** A `web-view` worker loads HTML, CSS, WASM, and scripts strictly from its signed, read-only `.insula` bundle (or sealed blobs explicitly passed by the Core). Remote `<script src>`, remote stylesheets, and `eval`/`new Function` (in `atrium-dom`) are refused; remote data flows strictly through Core → `Nuntius`. |

---

## 3. Two UI-worker profiles behind one Limen contract

The central tension in web-tech runtimes is **small, JS-free, memory-safe purity** vs. **compatibility with existing complex JS web libraries**. Rather than corrupting a clean Rust DOM into a half-baked browser clone, Tier B defines **one Limen `web-view` contract** backed by **two shared Opifex runtime profiles**:

### 3.1 Profile 1: `atrium-dom` (default for new apps — JS-free, pure Rust, MIT/Apache-2.0)

If WebAssembly has direct access to the DOM, **JavaScript is not needed at all**. Dropping the JS engine removes the single largest source of complexity, memory overhead, and UAF vulnerabilities (the JS-GC-to-DOM wrapper lifetime graph noted in [atrium-navigator-legacy-web.md §11.9.2](atrium-navigator-legacy-web.md#1192-binding-a-memory-safe-engine-into-servo--investigated-2026-09-19)) and preserves Atrium's **JS-free client** invariant ([atrium-navigator.md §3.1](atrium-navigator.md#31-the-two-placements-of-one-jailed-binary)).

Profile 1 builds directly on crates already in the Atrium tree:

| Layer | Crate / Component | License | Role |
|---|---|---|---|
| **HTML & Arena DOM** | [`navigator-dom`](../../navigator-dom/Cargo.toml) (`html5ever`, integer `Handle` arena) | MIT / Apache-2.0 | Extended with generational handles, mutable DOM ops, and interactive form-control state |
| **CSS Parsing & Cascade** | [`navigator-style`](../../navigator-style/Cargo.toml) | MIT / Apache-2.0 | Tokenizer, strict CSS parser, selectors, custom properties (`--atrium-*`), cascade |
| **Flexbox & Grid Layout** | `taffy` (new audited dep) | MIT | Standards-compliant CSS Flexbox, Grid, and Block layout |
| **Text, BiDi, SVG & Fresco Emit** | [`navigator-render`](../../navigator-render/Cargo.toml) (`rustybuzz`, `unicode-bidi`, `icu_segmenter`, `navigator-svg`, `fresco-protocol`) | MIT / Apache-2.0 | Text shaping, UAX #14 line breaking, vector SVG, and direct emission of retained Fresco scenegraph nodes |
| **App UI Logic** | WASM-AOT native ELF (`insula.md §3.3`, Cranelift) | App's own | Calls directly into the arena DOM via the `atrium:dom-batch` ABI (§4) with zero JS engine and zero VM overhead |

- **Shared runtime package:** `org.atrium.runtime.webview-dom` (~5–10 MiB stripped shared runtime, deduplicated once across all installed apps via Opifex `[[shared-runtime]]`).
- **Languages supported natively:** Rust (Dioxus, Leptos, Sycamore, or direct SDK), C/C++, Go/TinyGo, Zig, C#, AssemblyScript — any language compiling to WASM.

### 3.2 Profile 2: `ladybird` (compatibility profile — BSD-2-Clause, JIT-off)

Existing complex JS web apps (CodeMirror, ProseMirror, TipTap, `contenteditable`, `ShadowDOM`, `MutationObserver`, `ResizeObserver`, `Canvas2D`, full CSS animations) depend on a deep browser WebIDL surface that `atrium-dom` should **never** chase.

Profile 2 reuses the exact jailed engine Atrium already maintains for Navigator ([navigator-islands.md](navigator-islands.md)):

- **Engine:** Ladybird (`LibWeb` + `LibJS` + `LibWasm`, `BSD-2-Clause`), **JIT off**, Capsicum-confined, zero network, zero writable filesystem.
- **Rendering:** Direct Fresco scenegraph emission via [`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs), with `<video>`/`<audio>` bound to Limen's `media-player` sibling embed (`navigator-media`).
- **WASM support:** `ui/*.wasm` executes via `LibWasm` (interpreter, JIT-off) in v1, with install-time AOT precompilation of statically declared bundle `.wasm` modules deferred until measured.
- **Shared runtime package:** `org.atrium.runtime.webview-ladybird` (installed on demand only when an app requests the `ladybird` profile; deduplicated once across all apps using it).

### 3.3 Why two profiles avoid the "mini-DOM trap"

Both profiles share the **exact same** `atrium.toml` manifest schema, Core ↔ UI Limen RPC, `@atrium/tokens.css` appearance protocol, `<atrium-embed>` Limen slot contract, and Fresco scenegraph output. Consequently:
- `atrium-dom` stays small, strict, JS-free, and 100% pure Rust without ever being pressured to grow a JS engine or legacy WebIDL quirks.
- `ladybird` absorbs the full-web compatibility tail using code Atrium already builds and gates for Navigator.

---

## 4. Direct-DOM WASM ABI and solving the "big DOM" problem

### 4.1 Why WASM ↔ DOM is slow in browsers (and fast on Atrium)

In browsers, WASM cannot address DOM nodes directly; every mutation bounces through JS glue (`wasm-bindgen`), allocates JS wrapper objects, converts UTF-8 ↔ UTF-16, and adds GC pressure.

In `atrium-dom`, [`navigator-dom/src/dom.rs`](../../navigator-dom/src/dom.rs) *already* models the DOM as a flat arena indexed by integer handles rather than raw pointers. For interactive apps where nodes are created and removed across frames, we promote `Handle` to a **generational handle** (`u64` packing `index: u32` + `generation: u32`, checked on every access so stale handles fail safely with `Err(StaleHandle)` and never alias a recycled slot).

Because Opifex AOT-compiles the UI WASM module to native ELF at install time ([insula.md §3.3](insula.md#33-ir-distribution-optional)), the UI code invokes `atrium:dom-batch` directly as a C-ABI call — zero JS, zero wrapper GC, zero UTF-16 conversion. (On the `ladybird` profile, the same `atrium:dom-batch` host import can also be exposed directly to `LibWasm` so WASM-heavy apps bypass `LibJS` in the hot path.)

### 4.2 The `atrium:dom-batch` ABI (~22 primitives)

Instead of chatty per-property calls, mutations are encoded into a compact flat binary buffer in linear memory and committed once per frame (`dom_commit(ptr, len) -> status`), keeping bounds checking and layout invalidation at a single choke point:

| Group | Operations | Notes / Bounds |
|---|---|---|
| **Tree mutation** | `CreateElement(tag)`, `CreateText(utf8)`, `SetAttr(h, k, v)`, `RemoveAttr(h, k)`, `SetStyle(h, prop, val)`, `SetText(h, utf8)`, `AppendChild(p, c)`, `InsertBefore(p, c, ref)`, `RemoveNode(h)`, `ReplaceNode(old, new)`, `ParseHtmlFragment(p, utf8)` | `ParseHtmlFragment` uses `html5ever`, strips `<script>` and inline `on*` handlers; cycle check enforced (`is_ancestor`); HTML attr names lowercased, SVG case-preserved (existing `navigator-dom` invariant). |
| **Events** | `Listen(h, event_mask)`, `Unlisten(h, event_mask)` | Host delivers bounded `DomEvent` frames (`Click`, `Pointer`, `Key`, `Input`, `Change`, `Focus`, `Blur`, `Scroll`, `Resize`, `Appearance`). |
| **Control & Layout Query** | `GetValue(h)`, `SetValue(h, utf8)`, `GetRect(h)`, `Focus(h)`, `ScrollTo(h, x, y)` | Explicit queries only; no implicit synchronous layout thrashing on arbitrary property reads. |
| **Limen Embeds** | `<atrium-embed role="..." key="...">` element attribute + `EmbedMessage(key, bytes)` | Participates in CSS Flexbox/Grid; host reports the laid-out rect to Core via Limen `Embeds` so `frescod` pins a sibling embed slot directly at that box. |
| **Core RPC** | `CoreInvoke(req_id, op, bytes)` / callback `OnCoreReply` / `OnCoreEvent` | Maps 1:1 to the typed Limen `web-view` channel (§7). |

### 4.3 Solving the "big DOM" structurally via Limen hybrid composition

Most "big DOM" failures in Electron/web apps happen when developers force 50,000+ objects (a spreadsheet grid, code editor buffer, CAD/vector canvas, timeline, or 3D viewport) into DOM nodes because browsers offer no alternative except opaque `<canvas>` pixels.

On Atrium, Tier B apps keep the DOM small (<1,000 nodes for panels, sidebars, forms, settings, and inspectors) and delegate heavy interactive surfaces to **Limen sibling embeds** placed via `<atrium-embed>`:

```html
<div class="workspace">
  <aside class="inspector"> <!-- HTML/CSS + @atrium/tokens.css --> </aside>
  <atrium-embed role="canvas" key="main-viewport" class="flex-1"></atrium-embed>
</div>
```

`frescod` composites both the `web-view` scenegraph and the native/WASM-AOT sibling Fresco scenegraph in one window with zero copy, native glyph rendering, and independent scroll/frame pacing — reusing the sibling-slot mechanism already specified in [limen.md §2.1](limen.md#21-doc-viewer) (`SlotBind.z`, whole-or-hidden clipping).

---

## 5. Migration ladder for existing JavaScript sites (zero-surgery path)

There is no general compiler from arbitrary dynamic JavaScript to static WASM ([atrium-navigator-legacy-web.md §5.2](atrium-navigator-legacy-web.md#52-transcription-what-it-cannot-be)). Instead, Tier B provides a **four-stage strangler-fig migration ladder** with no rewrite cliff:

| Stage | Target / Runtime | Surgery on existing JS | What changes |
|---|---|---|---|
| **0. Site-specific Navigator app** | Tier A (remote URL in jailed Ladybird) | **Zero** | None — pinned to Forum dock as a per-origin Navigator window. |
| **1. Bundled Tier B compat app** | Tier B, `ui_runtime = "ladybird"` + generic Core | **Zero** on UI (swap only Electron/Node hooks, if any) | Pack `npm run build` (`dist/`) into `.insula`. A tiny auto-injected preload redirects `fetch` → `Nuntius`, `<input type=file>` → `Scrinium`, auth → `Arca`, and menus → `forum-bar`. Full WebAPI compatibility (`CodeMirror`, `ProseMirror`, `Canvas2D`, React/Vue/Next). |
| **2. JS-free OS runtime for clean SPAs & HTMX** | Tier B, `ui_runtime = "atrium-dom"` | **Zero** for standard SPAs / HTMX | `atrium-web-pack` (build-time tool, never in base OS) bundles the app's `dist/app.js` with a ~1–2 MiB MIT **`QuickJS` (or `Boa`) compiled to WASM** + thin DOM shim over `atrium:dom-batch`. For HTMX/SSR apps, a ~50 KiB WASM-AOT swapper replaces HTMX's JS completely. Zero JS engine in the Atrium OS runtime. |
| **3. Native WASM-AOT / Pergola** | Tier B `atrium-dom` (pure WASM-AOT) or native `Pergola` | Incremental | Move heavy panels to `<atrium-embed>` Limen slots and hot logic to WASM-AOT `[[workers]]`; eventually drop JS without changing the manifest, Core RPC, or bundle identity. |

Because Stages 1–3 share one manifest, one Limen role, and one Core RPC, an app can ship on Atrium on Day 1 with zero JS surgery and progressively shrink its footprint and TCB over time.

---

## 6. Native Fresco scenegraph, visual parity, and Fenestra remote/web serving

### 6.1 Scenegraph rendering rules

Following our GTK4/GSK (`libatrium_gsk.so`), Qt 6 (`libatrium_qt.so`), and Ladybird ([`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs)) implementations:

- **Retained vector primitives by default:** Boxes/borders → `Rect` / `Fill`; CSS gradients → linear/radial `Fill` (unlinearized sRGB stops per [peregrinus.md §12.4](peregrinus.md#124-color-space--atrium-token-parity)); rounded clips → `GROUP_FLAG_ALPHA_MASK`; text → pinned `Node::Glyphs` / `NODE_SET_GLYPH_RUN` with physical-pixel snapping and R8 + paired color-emoji RGBA8 twin atlases; scrolling containers → Fresco `Scroll` groups so scrolling stays smooth without round-tripping through UI code; 3D planar CSS transforms → `ATRIUM_CORE_TEXTURE_PERSP` (`0x100F`).
- **Tight per-node raster fallback:** Only `<img>`, `<canvas>`, and unsupported CSS filters/blend modes allocate bounded texture slots — never whole-window pixel fallback.
- **Accessibility & text selection:** The UI worker maintains a bounded semantic/accessibility tree (roles, names, focus rects, text ranges) synced with Fresco's focus and hit-testing, avoiding the "dead pixel slab" failure of rasterized webviews.

### 6.2 Atrium visual language parity

Reusing the single-source-of-truth mechanism proven in [peregrinus.md §12.9–12.10](peregrinus.md#129-gtk4gtk3-atrium-integration--gsk-native-scenegraph):

- **`@atrium/tokens.css`:** Generated from [`pergola/src/theme/tokens.rs`](../../pergola/src/theme/tokens.rs) and verified in CI by `pergola/tests/atrium_token_parity.rs`. Automatically injected as a read-only user-agent/layer stylesheet exposing `--atrium-bg`, `--atrium-surface`, `--atrium-fg`, `--atrium-muted`, `--atrium-accent`, `--atrium-accent-fg`, `--atrium-border`, `--atrium-radius-{xs,sm,md,lg,pill}`, `--atrium-font-sans`, `--atrium-font-mono`, and `prefers-color-scheme`.
- **Live appearance sync:** When `frescod` sends `Event::Appearance` (light/dark, high contrast, accent color, text scale), the Core forwards `SetAppearance` over the Limen channel; the UI worker updates the `:root` custom properties and re-emits the Fresco scene live with zero page reload.
- **Fonts, icons, and chrome:** Read-only system `IBM Plex Sans/Mono` and MIT `Phosphor` icons (`fonts/phosphor/Phosphor.ttf`) are mounted read-only; `forum-wm` draws SSD titlebars and focus rings; `forum-bar` displays menus lifted via `Core` → `SetAppMenu`.

### 6.3 Automatic Fenestra remote and web serving

Because a Tier B UI worker emits standard validated Fresco scenegraphs into `frescod`, **every Tier B app inherits [Fenestra](fenestra.md) automatically**:
- Today: streamed over QUIC (or headless host with no GPU) to [`fenestra-view`](../../fenestra-view/src/lib.rs) on macOS and Linux in whole-desktop or per-app rootless mode, with crisp vector text and viewer-local DPI.
- Future ([fenestra.md §14.5](fenestra.md#145-later-windows-and-a-browser), [insula.md §0.6.4](insula.md#064-vendor-hosted-web-access--the-loop-closes)): streamed directly to a browser tab via the WebGPU/WASM + WebTransport build of `fenestra-view`, closing the "one Atrium codebase serves both local desktop and remote browser users" loop.

---

## 7. Manifest, Limen `web-view` role, and bounds table

### 7.1 `atrium.toml` manifest shape (zero new manifest infrastructure)

Everything rides existing `portcullis-toml` sections (`[[shared-runtime]]`, `embeds`, `[[workers]]`, `[capabilities]`):

```toml
[app]
id      = "com.example.notes"
name    = "Notes"
version = "1.0.0"

[bundle]
form   = "ir"                          # "native" or "ir" (WASM-AOT via Opifex)
entry  = "bin/notes-core.wasm"         # or "bin/atrium-web-core" for zero-Rust apps

[[shared-runtime]]
id  = "org.atrium.runtime.webview-dom" # or "org.atrium.runtime.webview-ladybird"
abi = 1

[capabilities]
graphics    = "fresco"
embeds      = ["web-view", "picker", "media-player"]
net-fetch   = true
net-fetch-sites = ["api.example.com"]
clipboard   = true
status-item = true                     # optional: forum-bar global menu lifting
fonts       = { mode = "read-only", paths = ["/usr/share/fonts"] }

[storage]
data = "256M"

[[workers]]
name     = "markdown-import"
entry    = "bin/md-import.wasm"
input    = "fd"
lifetime = "call"
memory   = "128M"
cpu      = "5s"
```

### 7.2 Limen `web-view` role messages (`limen::webview`, postcard-encoded)

`limend` relays bounded frames without parsing app payloads and enforces message size, rate, and descriptor rules:

| Direction | Message | Payload & Rules |
|---|---|---|
| Core → UI | `Mount { ui_dir_fd, entry_path, appearance, profile }` | Passes one read-only `O_DIRECTORY` fd to the bundle's `ui/` tree (narrowed to `CAP_LOOKUP \| CAP_READ \| CAP_FSTAT`). Sent once at startup before `cap_enter`. |
| Core → UI | `SetAppearance { scheme, high_contrast, accent_rgba, text_scale_milli }` | Live `frescod` `OP_APPEARANCE` update. |
| Core → UI | `RpcReply { req_id, result }` | Bounded reply (`<= 64 KiB`) to a UI `RpcCall`. |
| Core → UI | `Event { topic, payload }` | Unsolicited typed Core → UI event (`<= 64 KiB`). |
| Core → UI | `MenuPicked { item_id }` | Forwarded from `forum-bar` `FromStatus::AppMenuPicked`. |
| Core → UI | `Find { query, step }` / `SetZoom { zoom_64 }` | Mirrors `limen::doc_viewer` (§2.1). |
| UI → Core | `Ready { title }` | Initial document parsed & first Fresco frame submitted. |
| UI → Core | `RpcCall { req_id, op, payload }` | Bounded app or service RPC (`<= 64 KiB`, no descriptors). Core validates against `atrium.toml` and (for clipboard/links/picker) checks fresh compositor activation tokens. |
| UI → Core | `SetMenu { sections }` | Bounded flat menu model (`<= 8` sections, `<= 32` items, matching `forum-wm` caps) for Core to forward to `forum-bar`. |
| UI → Core | `Embeds { list }` | `<atrium-embed>` rects in UI window px (`<= 16` items), matching `doc-viewer`'s sibling-slot placement protocol (`limen.md §2.1`). |
| UI → Core | `Title { text }` / `UnhandledKey { key, mods }` | Informational title (`<= 256` B UTF-8, no control chars) and chrome shortcut bubble-up. |

### 7.3 Hard bounds and caps table (hostile-UI enforcement)

Every limit below is enforced **outside** the UI worker (`limend`, Core, `fresco-scene-server`, `portcullisd`):

| Resource / Field | Hard Limit | Enforcement Layer |
|---|---|---|
| Limen `web-view` frame size | `64 KiB` (`65_536` B) | `limend` + Core decoder (checked before allocation) |
| In-flight `RpcCall` count | `64` concurrent, `250 / s` sustained | Core + `limend` per-embed rate limit |
| `atrium:dom-batch` commit | `16_384` ops / `1 MiB` per frame | `atrium-dom` host validator (atomic reject on overflow) |
| Live DOM nodes / tree depth | `65_536` nodes / depth `128` | `atrium-dom` arena allocator (refuses further creates, never panics) |
| Attributes per node / attr value | `64` attrs / `16 KiB` value | `atrium-dom` validator |
| Sibling `<atrium-embed>` slots | `16` per view | Core + `limend` (whole-or-hidden clipping inside view rect) |
| App menu lifting (`SetMenu`) | `8` sections, `32` items, `64` B labels | Core + `forum-wm` (`APP_MENU_MAX_*`) |
| Fresco nodes / groups / depth | `262_144` nodes, `4_096` groups, depth `32`, `96 MiB` texture budget | `fresco-scene-server` / `fresco-compute` (existing server authority) |
| Clipboard activation token | Fresh `<= 1 s`, focused window press | Core `ActivationLedger` + `tabulad` (token never exposed to UI) |
| UI worker `rctl` ceiling | Default `256 MiB` (`atrium-dom`) / `512 MiB` (`ladybird`), bounded CPU | `portcullisd` / `jaild` (`[resources]`) |

---

## 8. Licensing audit and Columen compatibility

### 8.1 Permissive-only license posture ([LICENSING-POLICY.md](../LICENSING-POLICY.md))

| Component | License | Status |
|---|---|---|
| `navigator-dom`, `navigator-style`, `navigator-render`, `navigator-svg` | MIT / Apache-2.0 | Already in tree & audited |
| `taffy` (CSS Flexbox/Grid) | MIT | Audit in W0 via `scripts/licence-audit.py` |
| `cranelift` / `wasmtime` AOT compiler (in Opifex install path) | Apache-2.0 WITH LLVM-exception | Audit in W0 |
| `org.atrium.runtime.webview-ladybird` (compat profile) | BSD-2-Clause | Already in tree for Navigator (no GStreamer/FFmpeg) |
| Optional `atrium-web-pack` JS-in-WASM shim (`QuickJS` or `Boa`) | MIT / Unlicense | App-side build tool only; never in base OS |

Zero GPL, LGPL, AGPL, CDDL, EPL, or OFL dependencies anywhere in the runtime stack.

### 8.2 Forward compatibility with Columen ([peregrinus.md §11](peregrinus.md#11-if-columen-replaces-freebsd))

Unlike unmodified Electron apps — which require a real Linux kernel and are therefore blocked on Columen until v2 VM hosting (`peregrinus.md §11.3`) — **Tier B runs natively on Columen v1**:

- **No VM lane required:** Core and `web-view` UI worker map cleanly to two ordinary Columen cells connected by a capability endpoint.
- **No dual-mapped RWX code cache:** Because JIT is off (`W4`), neither `atrium-dom` nor `ladybird` needs writable-and-executable memory or runtime code patching.
- **WASM-AOT maps cleanly to Columen frames:** Opifex emits static read-execute ELF segments (`MapBatch`), requiring zero runtime `jit` grant on the app cell.

---

## 9. Phased build plan and acceptance gates

Every gate sources `scripts/lib/gate.sh`, verifies positive and negative security controls, and checks real kernel jail/Capsicum state rather than config files alone.

| Phase | Deliverable | Acceptance Gate |
|---|---|---|
| **W0** | Spec review & D1–D8 sign-off; license audit of `taffy` and Cranelift WASM-AOT crates. | `python3 scripts/licence-audit.py` 0 failing; reviewer sign-off. |
| **W1** | **Limen `web-view` role + Generic Core + `@atrium/tokens.css` + `ladybird` compat profile** (`org.atrium.runtime.webview-ladybird`). | `scripts/webview-compat-vm-check.sh`: bundled multi-view React/TS SPA runs in zero-cap Capsicum UI worker (`ECAPMODE` verified), fetches data via Core → `Nuntius` (direct UI socket refused), lifts menu to `forum-bar`, switches Light ↔ Dark live via `OP_APPEARANCE`, refuses remote `<script src>`, emits native Fresco scenegraph (verified via Fenestra frame capture). |
| **W2** | **`atrium-dom` pure-Rust JS-free profile** (`org.atrium.runtime.webview-dom`): generational `navigator-dom`, `navigator-style` custom props, `taffy` Flexbox/Grid, interactive form controls, `atrium:dom-batch` ABI, direct Fresco emitter. | `scripts/webview-dom-vm-check.sh`: zero-JS HTML/CSS app renders `texture: 0` pure Fresco vectors + crisp `Node::Glyphs`, passes `pergola/tests/atrium_token_parity.rs` for `@atrium/tokens.css`, handles click/input/scroll/focus, and matches pixel-exact across local and Fenestra remote replay. |
| **W3** | **Opifex WASM-AOT (`form = "ir"`) + `<atrium-embed>` Limen sibling slots**: Cranelift AOT at install cached in Tessera CAS; Rust + C/AssemblyScript sample apps driving `atrium:dom-batch`; `<atrium-embed>` hosting `media-player` + a native Fresco canvas embed. | `scripts/webview-wasm-vm-check.sh`: single `.insula` WASM bundle installs and runs natively on both `aarch64` and `amd64` with `W^X` enforced, zero JIT pages, and CSS-laid-out `media-player` + canvas embeds pinned cleanly in `frescod`. |
| **W4** | **Migration tooling (`atrium-web-pack`) & Artifex integration**: optional `QuickJS`-in-WASM packager for clean SPAs + ~50 KiB HTMX WASM-AOT adapter; Artifex template & worker fuzz targets (`app-composition.md §6.1`). | `scripts/webview-migrate-check.sh`: unmodified Vite/Preact SPA and HTMX app pack and run on `atrium-dom` with zero OS JS engine. |
| **W5** | **Hostile-UI security & fuzz gate**: fuzz `atrium:dom-batch` and `limen::webview` decoders (32k+ corpus cases), verify OOB/stale generational handles, batch overflow atomic rollback, unsolicited clipboard denial (no activation token), path-traversal refusal on `ui_dir_fd`, and `rctl` OOM containment (UI worker dies, Core survives and recovers). | `scripts/webview-security-vm-check.sh` 100% pass + 0 fuzzer crashes + Miri/Kani harnesses on `atrium-dom` batch decoder and `limen::webview` wire types. |

---

## 10. Decisions for review (D1–D8)

| # | Decision | Recommendation |
|---|---|---|
| **D1** | Two UI-worker profiles (`atrium-dom` default + `ladybird` compat) behind one Limen `web-view` contract, or a single engine? | **Two profiles behind one contract** (§3): keeps `atrium-dom` tiny, pure-Rust, MIT, and JS-free while `ladybird` absorbs complex existing JS apps without turning `atrium-dom` into a browser clone. |
| **D2** | Local-bundle UI assets only (`W7`)? | **Yes, strict by default.** No remote `<script src>` or remote stylesheets in `web-view`; remote data flows through Core → `Nuntius`. Remote web apps use Navigator (Tier A). |
| **D3** | Ship a generic declarative Core (`bin/atrium-web-core`) inside `org.atrium.runtime.webview-*`? | **Yes.** Lets pure HTML/CSS/WASM (and migrated Stage 1/2 JS) apps ship with zero Rust backend code, while complex apps bring their own Rust or WASM-AOT Core. |
| **D4** | Handle representation in `navigator-dom` for interactive mutations | **Generational handles** (`u64`: `u32` index + `u32` generation) behind a feature/interactive mode so stale handles never alias recycled nodes and static Navigator `Handle = u32` paths stay untouched. |
| **D5** | Build order: W1 (`ladybird` + Limen role + Core + tokens) first, or W2 (`atrium-dom`) first? | **W1 first** (co-designing the `limen::webview` contract for both profiles): validates the entire Limen role, generic Core, `@atrium/tokens.css`, and Fresco pipeline immediately against existing `navigator-ladybird`, then W2 plugs `atrium-dom` into the proven harness. |
| **D6** | In-UI WASM execution on the `ladybird` profile (`ui/*.wasm`) | **JIT-off `LibWasm` interpreter in v1** (`W4`); heavy compute goes in WASM-AOT `[[workers]]`. Defer install-time AOT precompilation of `ui/*.wasm` until a real app measures interpreter-bound latency. |
| **D7** | Packaging of the optional `QuickJS`-in-WASM shim (`atrium-web-pack`) | **Strictly an opt-in app-side build tool** (bundled into the app's own `.wasm` if chosen), never shipped in Atrium base or `org.atrium.runtime.webview-dom`. |
| **D8** | Naming in [NAMING.md](../NAMING.md) | Keep plain descriptive names (`web-view` Limen role, `org.atrium.runtime.webview-{dom,ladybird}`, `atrium-web-pack`) unless we want to elevate the runtime to a Latin platform name. |
