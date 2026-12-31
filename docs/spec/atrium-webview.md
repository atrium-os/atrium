# Atrium Web-UI Compatibility Lane — Bundled HTML/CSS/JS Apps on Fresco

**Status:** **Accepted for W0 and W1a** (Revision 4, 2026-12-31; D0–D8 and Finding 19 decided by Shankar, review findings 1–21 closed). Nothing built yet.

**Related specs:**
[insula.md](insula.md) (§0.5–0.6 category collapse, §10 UI model — amended by D0),
[app-composition.md](app-composition.md) (Core / `[[workers]]` / system services),
[limen.md](limen.md) (cross-jail embed broker, `SEND_FD`, `SPEND_PRESS`, `REQUEST_ISLAND`),
[atrium-navigator.md](atrium-navigator.md) (§3.1–3.2 — amended by D0),
[atrium-navigator-legacy-web.md](atrium-navigator-legacy-web.md) (§6, §11),
[navigator-islands.md](navigator-islands.md) (jailed Ladybird, `navigator-ladybird/painter.rs`, I5 audit, I6.4 clipboard activation, I6.7 storage, I6.8 `SPEND_PRESS`, standby pool),
[nuntius.md](nuntius.md) (sandboxed fetcher),
[peregrinus.md](peregrinus.md) (§5.1 shared runtime `.so` + stub pattern, §10.1 invariants I1–I6, §11 Columen, §12.9–12.10 GTK4/Qt 6),
[pons.md](pons.md) (unmodified Electron in Vaahana micro-VMs),
[fenestra.md](fenestra.md) (remote Fresco scenegraph & §14.5 browser viewer),
[atrium-bundle-format.md](atrium-bundle-format.md),
[opifex.md](opifex.md) (§14.13 shared runtimes),
[fonts.md](fonts.md) (system font library & OFL rules),
[atrium-visual-language.md](../design/atrium-visual-language.md) (§14, §17),
[LICENSING-POLICY.md](../LICENSING-POLICY.md).

---

## 0. Thesis, D0 conditions, and scope

### 0.1 D0 — HTML/CSS as an app UI model (accepted by Shankar, 2026-12-31)

[insula.md §10](insula.md#10-ui-model--no-dom) establishes Pergola over Fresco ("no HTML, no CSS, no DOM") as Atrium's UI model, and [atrium-navigator.md §3.1–3.2](atrium-navigator.md#31-the-two-placements-of-one-jailed-binary) establishes the JS-free-client invariant. Admitting an HTML/CSS/JS app lane is an **explicit amendment** to both specs, accepted under five binding conditions (**D0**):

1. **Pergola stays the platform UI model.** `insula.md §10` keeps its rule and gains one named exception: an installed, signed app may draw its UI from bundled HTML/CSS in a zero-capability worker. **First-party apps never use it.**
2. **The lane exists for existing web code.** It brings applications already written in HTML/CSS/JS onto Atrium — signed, offline-capable, and with manifest-gated local capabilities. New apps are pointed to Pergola, or to a declarative library on top of Pergola ([insula.md §10.7](insula.md#107-declarative-ui)).
3. **One engine for now.** v1 runs on the **Ladybird engine** Navigator already builds (`org.atrium.webview.engine`, fixed Limen worker). Atrium does **not** build a second DOM (`atrium-dom`) unless a measured start-up or memory gap and a named app later justify it (§9).
4. **Client-side JS is bounded to two places.** `atrium-navigator.md §3.1` is amended so JavaScript runs on the client only in Navigator live islands and in this signed-bundle compatibility lane. All code must come from the signed bundle, with **no remote script** (including no `blob:` Web Workers) and **JIT off**.
5. **Security is not weakened.** A compromised UI worker can do **no more than a hostile native app with the same `atrium.toml` manifest**, and **never holds an `Arca` secret**. The lane does not ship until §4 (content policy, origin, storage, data path), §5 (press & clipboard attestation), and the W2 hostile-UI gate are closed, and it adds no exception to `W^X`, `jail-sysfil`, Portcullis, or the kernel.

`insula.md §10`, `atrium-navigator.md §3.1–3.2`, and `NAMING.md` are amended alongside this spec.

### 0.2 Who this lane is for (and honest scope)

Chromium/Electron conflicts with Atrium on licensing (Blink retains LGPL files from WebKit/KHTML, [atrium-navigator-legacy-web.md §11.3](atrium-navigator-legacy-web.md#113-the-shortlist-and-what-the-licensing-policy-decides)), security (Node.js ambient authority, RWX JIT, Linux namespaces), and per-app footprint (~250–400 MiB duplicated per app).

- **Target audience:** Existing **web-first single-page applications (SPAs)** that already run in a browser (and would otherwise stay at Stage 0 inside Navigator's whole-page live lane) and gain **offline packaging, publisher signing, local capabilities (`Scrinium`, `Tabula`, `Praeco`, `forum-bar`), and native Fresco/Fenestra rendering**.
- **Honest Electron boundary:** Unmodified Electron desktop apps (Claude Desktop, VS Code, Slack) stay in the **Vaahana micro-VM lane** with Peregrinus Phase 1 (SSD chrome, HiDPI, `portal.Settings`, `DBusMenu` → `forum-bar`) and [Pons](pons.md). An Electron app whose main process holds substantial Node.js logic requires porting that backend to a native Atrium Core; this lane does not emulate Node.js.
- **Explicit non-goals:** No Node.js runtime, no arbitrary remote-URL browsing (that is Navigator), no second DOM toolkit (`atrium-dom`) in v1, no WASM-AOT compiler in v1, no WebSockets in v1, no new kernel syscalls, and no app-specific code in `portcullisd` or `jaild`.

### 0.3 Named target apps (W1b acceptance set — permissive licenses only)

W1b is gated against **three permissively licensed real-world web-first SPAs** spanning offline canvas/files, large local storage/search, and networked HTTP/API workflows (all fetched/built cleanly under [LICENSING-POLICY.md](../LICENSING-POLICY.md)):

| # | Target App | Upstream License | Primary Capabilities Exercised |
|---|---|---|---|
| **1** | **Excalidraw** | MIT | Modern React SPA; offline bundle launch, `<canvas>`/SVG per-node raster slots beside vector UI, `Scrinium` file open/save (`ProvideBlob` + chunked save), `Tabula` clipboard via embed activation token, live `OP_APPEARANCE` Light/Dark sync, interaction latency benchmark. |
| **2** | **StackEdit** *(Vue 2 v5.15.4 — EOL; storage/editor test, not a modern-framework benchmark)* | Apache-2.0 | Offline Markdown/document workspace exercising large Core-backed `IndexedDB` + synchronous `localStorage` persistence across restart, keyboard search latency benchmark, scrolling, `SPEND_PRESS` → `Monstrator` links, `Prelum` print sheet. |
| **3** | **Hoppscotch** | MIT | Modern Vue 3 SPA; networked HTTP/API client exercising extended `Nuntius` (`GET`/`POST`/`PUT`/`DELETE`/`PATCH`, streaming/SSE, >32 KiB request bodies, manifest-granted cross-origin fetch without browser CORS proxy), `Arca` courier authentication (tokens never in worker), `forum-bar` menus, `Praeco` notifications, `IndexedDB` collections. |

**Stretch benchmarks (never bundled, never committed, never shipped):** **DevDocs** (MPL-2.0) and **Element Web** (AGPL-3.0, including its Rust-WASM E2EE crypto running on interpreter-only `LibWasm`) may be fetched strictly at gate time as optional out-of-tree stretch tests to measure compatibility and D6 interpreter limits. They are **never** committed to the repository, built into any OS image, or published in the platform catalog.

---

## 1. Position relative to Atrium's existing UI lanes

In [peregrinus.md §12.9–12.10](peregrinus.md#129-gtk4gtk3-atrium-integration--gsk-native-scenegraph), opt-in Phase 2 sidebands for GTK4 GSK (`ATRIUM_GSK=1`) and Qt 6 (`ATRIUM_QT_SCENEGRAPH=1`) demonstrated that foreign display lists can translate into native Fresco vectors with tight per-node raster fallback (e.g., live Ubuntu 24.04 Qt 6 captures achieving `texture: 0`, alongside live `OP_APPEARANCE` CSS/QSS token parity and `forum-bar` menu lifting). Navigator's [`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs) likewise translates Ladybird's `LibWeb` display lists directly into retained Fresco scenes inside a Capsicum-confined, JIT-off jail.

This lane reuses **Navigator's Ladybird engine and Fresco painter directly** behind a Limen role — no Linux micro-VM, no Wayland shim, and no `LD_PRELOAD` interposition.

| Lane | Target | Isolation | Scenegraph | Client JS |
|---|---|---|---|---|
| **Native** | First-party & new apps (`Pergola` + `atrium-chrome`) | Portcullis jail + `[[workers]]` | Native Fresco | None |
| **Web-UI compat (this spec)** | Signed bundled HTML/CSS/JS SPAs (Excalidraw, StackEdit, Hoppscotch) | Core jail + fixed Limen worker (`org.atrium.webview.engine`) | Native Fresco (`navigator-ladybird/painter.rs`) | Bundled only, JIT off, no remote script |
| **Navigator live lane** | Arbitrary remote websites & hosted SaaS | Navigator broker + per-origin `org.atrium.navigator.engine` | Native Fresco (`navigator-ladybird/painter.rs`) | Per-origin, JIT off, explicit press/chip |
| **Peregrinus (Win32 / GTK4 / Qt 6)** | Unmodified Windows & Linux desktop apps | Vaahana runtime / micro-VM + `peregrinus-bridge` | Native Fresco (Win32; opt-in Phase 2 GTK4/Qt 6) | None |
| **Peregrinus VM + Pons** | Unmodified Electron apps (Claude, VS Code) | Vaahana micro-VM (`vmm.ko`) | Pixel + Phase 1 SSD / `DBusMenu` / `portal.Settings` | Inside guest VM only |

---

## 2. Architecture, packaging, and Limen provider model

### 2.1 Process topology

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  Signed .insula bundle (tiny bin/launch stub + ui.pack archive)              │
│   + [[shared-runtime]] org.atrium.runtime.webcore (libatrium_webcore.so.1)   │
│                                                                              │
│  ┌──────────────────────────────┐  Limen web-view role  ┌─────────────────┐  │
│  │ App Core (Portcullis jail)   │◄─── postcard + ──────►│ Fixed worker:   │  │
│  │ • per-(persona, app) uid     │   SEND_FD (regular    │ org.atrium.     │  │
│  │ • custom native ELF or       │   file / sealed       │ webview.engine  │  │
│  │   bin/launch -> webcore .so  │   memfd only) +       │ (Ladybird)      │  │
│  │ • holds atrium.toml caps     │   SPEND_PRESS         │ • per-(persona, │  │
│  │ • owns top-level window,     │                       │   app) worker   │  │
│  │   SSD / forum-bar menus      │  per-embed Nuntius    │   uid (!= Core) │  │
│  │ • owns overlay storage       │◄── fetch socket ─────►│ • Capsicum      │  │
│  │   (atrium-live-idb)          │   (Arca couriers      │ • ZERO caps     │  │
│  │ • mediates Scrinium, Tabula, │    outside worker)    │ • ZERO sockets  │  │
│  │   Praeco, Prelum, Monstrator │                       │ • JIT OFF       │  │
│  └──────┬───────────────────────┘                       │ • RO ui.pack fd │  │
│         │ Limen sibling embeds (<= 15)                  │ • native Fresco │  │
│         ▼                                               └────────┬────────┘  │
│   media-player / picker / pdf-viewer                             │ embed     │
│                                                                  ▼ slot      │
│                                                               frescod        │
│                                                        (composition, input,  │
│                                                         embed activation     │
│                                                         tokens, SPEND_PRESS, │
│                                                         Fenestra streaming)  │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 2.2 Fitting Limen and Opifex as built (zero rule widening)

1. **Engine packaging — fixed system worker (`org.atrium.webview.engine`):**
   - Installed once on the system in the exact shape of `org.atrium.navigator.engine` ([limen.md §2.0](limen.md#20-system-roles-and-user-roles)): a fixed Limen worker bundle with a system worker rule naming `_limen` as caller and no `graphics` capability in its manifest (`limend` opens an embed-only Fresco connection via `EMBED_CONNECT` and passes it over `SCM_RIGHTS` at launch).
   - **Per-`(persona, app)` worker UID:** Rather than sharing one static UID across all apps' `web-view` workers, `portcullisd` allocates the worker UID per `(persona, app)` (matching [app-composition.md](app-composition.md) C2), distinct from the parent Core's UID. Two apps' workers never share a UID, the worker cannot touch the parent Core's overlay, and `rctl` accounting, `frescod` attribution, and `choragus` audio attribution identify the exact app.
   - **Engine updates:** `org.atrium.webview.engine` is a platform component updated with the system catalog (never pinned by individual apps to old vulnerable versions). Breaking regressions are gated by W1b before catalog promotion and rolled back atomically via Opifex.
   - **Mount handoff via regular-file `SEND_FD` (no `fdpass.rs` widening):** [`limen/src/fdpass.rs`](../../limen/src/fdpass.rs) deliberately refuses directory descriptors and accepts only read-only regular files, pipes, or sealed `memfd`s. Rather than weakening `fdpass.rs`, `atrium-web-pack` packs the app's `ui/` assets into a single deterministic, indexed **read-only regular archive file (`ui/ui.pack`)** inside the signed `.insula` bundle. At `Mount`, Core opens `ui/ui.pack` (`O_RDONLY`, `S_IFREG`) and passes it via Limen `SEND_FD` (`0x06`). `fdpass::check` accepts it unchanged, `limend` narrows its Capsicum rights to read/seek/fstat, and there is zero host-filesystem symlink or path-traversal surface.

2. **Core packaging — platform-signed shared runtime `.so` + tiny stub (Peregrinus pattern):**
   - Copying `bin/atrium-web-core` into every app bundle would trap security fixes behind every publisher re-signing their app. Instead, we use the **exact shared-runtime model already shipped for Peregrinus** ([peregrinus.md §5.1–5.2](peregrinus.md#51-shared-runtime-package-orgatriumruntimeperegrinus), [opifex.md §14.13](opifex.md#1413-shared-runtimes-as-built-2026-11-29)):
     - All generic Core logic (fetch broker, `atrium-live-idb` storage, `SPEND_PRESS` / `Tabula` mediation, `limen::webview` codec) lives in one shared Rust crate (**`atrium-webview-core`**) compiled into a platform-signed Opifex `kind = "runtime"` package **`org.atrium.runtime.webcore`** exporting **`libatrium_webcore.so.1`** (`SONAME = libatrium_webcore.so.1`).
     - Each pure-SPA bundle's `[app].entry` (`bin/launch`) is a tiny (~30 KiB) native stub ELF dynamically linked against `libatrium_webcore.so.1` calling `atrium_webcore_run()`. Platform security updates to `org.atrium.runtime.webcore` reach every installed app immediately via Opifex without publisher repacking.
     - Apps with custom Rust/C backend logic link `atrium-webview-core` (or `libatrium_webcore.so.1`) into their own Core binary so they never reimplement the fetch/storage/protocol parser.

3. **Manifest (`atrium.toml` — parses and validates verbatim under `portcullis-toml`):**

```toml
[app]
id      = "org.excalidraw.app"
name    = "Excalidraw"
version = "0.18.0"
entry   = "bin/launch"

[bundle]
form = "native"

[[shared-runtime]]
id        = "org.atrium.runtime.webcore"
catalog   = "atrium"
publisher = "platform"
abi       = "1"

[capabilities]
graphics    = "fresco"
embeds      = ["web-view", "picker"]
clipboard   = true
open-uri    = true
status-item = true
fonts       = { mode = "read-only", paths = ["/usr/share/fonts/atrium"] }

[resources]
storage = "256M"
```

*(Networked apps declare `net-fetch = true`, optionally narrowed with `net-fetch-sites = ["..."]` — absent means unrestricted public hosts, as an API client such as Hoppscotch requires — plus optionally `arca-courier = true`, `notify = true`, `"media-player"` in `embeds`, and `"print"` in `embeds`.)*

### 2.3 User visibility

Unlike Navigator's remote live islands, a `web-view` app's scripts come from a **publisher-signed bundle** consented at install time, so launching the app does **not** require a per-visit Start press or show Navigator's amber "live code" strip. Parallel to [app-composition.md §7](app-composition.md#7-monolithic-ports), **Opifex's install sheet and Curia's app details page** state plainly that the app uses the HTML/CSS web-view compatibility engine and display its manifest capabilities.

---

## 3. Security invariants (W1–W6)

| Invariant | Statement |
|---|---|
| **W1** | **Manifest-bounded blast radius.** The UI worker process holds zero capabilities. With a custom Core, the Core filters UI requests down to its own domain RPC. With `libatrium_webcore.so.1`, the UI worker can invoke only the fixed operations of §5.2, each gated by `atrium.toml` and (where gesture-bound) compositor attestation (§5.1). In both cases, **a fully compromised UI worker can do no more than a hostile native app with the same manifest, and never sees an `Arca` secret.** |
| **W2** | **Server-side authority.** `fresco-scene-server`, `limend`, `portcullisd`, `forum-wm`, `tabulad`, `nuntius`, and `arcad` enforce all structural, memory, rate, network, and gesture bounds. Core treats every UI-worker message as hostile. |
| **W3** | **No secrets and no ambient authority in the UI worker.** No Node.js, no writable filesystem, no raw sockets, and no `Arca` cookies/tokens/keys ever enter `org.atrium.webview.engine`. Authenticated requests are executed by `Arca` couriers outside the worker. |
| **W4** | **No RWX JIT.** `LibJS` and `LibWasm` run interpreter-only (verified by [`scripts/navigator-i5-worker-audit.sh`](../../scripts/navigator-i5-worker-audit.sh)); `kern.elf64.allow_wx=0` (`MAP_WXORX`), `jail-sysfil`, and Capsicum hold with zero exceptions. |
| **W5** | **Persona data isolation.** Persistent state (`localStorage`, `IndexedDB`, `Cache API`) is persisted strictly by the Core inside the app's per-(persona, app) encrypted Tessera overlay (or `Arca` for credentials), never by the UI worker and never in `/var/db` or `/tmp`. |
| **W6** | **Zero app-specific daemon/kernel code.** No app-specific logic in `portcullisd` or `jaild`; zero new kernel syscalls or kmods. |

---

## 4. Ladybird engine policy: content, origin, storage, data path, and budgets

### 4.1 Content and Web API policy (enforced in engine + broker, never by preload)

| Resource / API | Policy |
|---|---|
| **Scripts (`<script>`, ES modules) & WASM** | **Signed `ui.pack` archive only** (`atrium-bundle://<app-id>/...`). Remote `<script src>`, `data:` scripts, and `javascript:` URLs are refused by the engine's resource loader. `eval()` / `new Function()` are disabled by locked CSP (`script-src 'self' 'wasm-unsafe-eval'` strictly for bundle WASM compilation into `LibWasm` interpreter — never JIT). |
| **Web Workers** | **Signed `ui.pack` files only** (`atrium-bundle://<app-id>/...`), inheriting the same locked CSP (no remote `importScripts()`, no `eval()`, JIT off). **`blob:` and `data:` Web Workers are refused in v1** (decided by Shankar, 2026-12-31, preserving D0 condition 4 strictly); `atrium-web-pack` emits worker entry points as regular files inside `ui.pack`. |
| **Service Workers** | **Refused** (matching Navigator I6): offline assets are already local in the signed `ui.pack` archive. W1b verifies every target app starts cleanly when `navigator.serviceWorker` is absent/rejected. |
| **Stylesheets & fonts** | Bundle-local stylesheets and fonts plus Atrium's read-only system font library ([fonts.md](fonts.md)). Remote stylesheets/fonts allowed only from hosts permitted by `net-fetch` (`net-fetch-sites` when present, or any public host when absent; typed validation, cookieless unless couriered). |
| **Remote images & media** | Allowed only from hosts permitted by `net-fetch` (`net-fetch-sites` when present, or any public host when absent) via the per-embed Nuntius channel (§4.3). `<video>`/`<audio>` decodes exclusively in Limen's `media-player` sibling embed (`navigator-media`), never inside Ladybird. |
| **Subframes (`<iframe>`)** | Same-bundle frames (`atrium-bundle://<app-id>/...`) run in the same worker. **Remote `<iframe>` origins are refused in v1.** |
| **Fetch / XHR / SSE & Cross-Origin (CORS)** | Allowed to hosts permitted by `atrium.toml` `net-fetch = true`: narrowed to `net-fetch-sites` when that list is present, or unrestricted **public** hosts (excluding loopback and private LAN unless explicitly granted) when `net-fetch-sites` is absent (matching `portcullis-toml`, which an API client like Hoppscotch requires). **Manifest grant replaces CORS:** for granted hosts, `org.atrium.webview.engine` bypasses browser CORS enforcement against the `atrium-bundle://` origin, sends **no cookies** by default, and attaches credentials strictly via an **`Arca` courier** (`arca-courier = true`) outside the worker. **WebSockets are out of scope for v1.** |
| **Web `Notification` API** | Mapped to Core `notify.send` → **`Praeco`** (gated by `notify = true` and `Praeco` rate limits; reports `"denied"` when ungranted). |
| **Camera, mic, WebRTC, geolocation, Bluetooth, USB, MIDI, Serial, HID** | **Refused in v1** (return `NotAllowedError` / unavailable). |
| **Navigation & `window.open()`** | Top-level navigation outside `atrium-bundle://<app-id>/` is forbidden. External `http:`/`https:` links and `window.open()` send `OpenLink` to Core, which requires **`SPEND_PRESS`** (§5.1) before forwarding the validated URL to `Monstrator`. |

### 4.2 Origin and persistent storage

- **Bundle origin:** Deterministic app-scoped origin **`atrium-bundle://<app-id>`** (e.g., `atrium-bundle://org.excalidraw.app`, from the validated reverse-DNS manifest ID). Never `file://`, never `null`, never shared across apps or personas.
- **Shared storage crate (`atrium-live-idb`):** Extract `navigatord`'s private `live_idb` (IndexedDB + Cache API log-and-fold with per-store quota, [navigator-islands.md I6.7](navigator-islands.md#i67-proposal-indexeddb-kept-d15-2026-11-25)) into a shared crate **`atrium-live-idb`** used by both `navigatord` and `atrium-webview-core`.
- **Synchronous `localStorage`:** Because `window.localStorage.getItem()` is synchronous in JS, Core sends a bounded initial `localStorage` snapshot (`<= 5 MiB`, via sealed `ProvideBlob` if `> 32 KiB`, inline in `Mount` otherwise) before first script execution so reads are instant in-worker. Mutations (`setItem`/`removeItem`/`clear`) flush asynchronously to Core (`storage.ls_commit`, bounded and quota-checked) for atomic persistence in the app overlay.
- **Memory-only vs. persisted:** When `atrium.toml` omits `[resources].storage` (or app config opts into ephemeral mode), `localStorage`, `IndexedDB`, and `Cache API` run memory-only and are discarded on exit. Otherwise Core persists them in the per-(persona, app) encrypted Tessera overlay under the `[resources].storage` quota (default `256 MiB`).

### 4.3 Data path (`Nuntius` extensions, sealed blobs, and chunked save)

1. **Network streaming via `nuntius` (and explicit W1b extensions):**
   - `REQUEST_WEBVIEW` creates a private fetch socketpair between Core and `org.atrium.webview.engine` (exact shape of `REQUEST_ISLAND` / `IslandFetch`, [limen.md](limen.md#L506-L512), worker fd 1 before `cap_enter`).
   - Core backs this channel with **`nuntius`** ([`nuntius/src/lib.rs`](../../nuntius/src/lib.rs)), enforcing `net-fetch` (narrowed to `net-fetch-sites` when present) and routing credentialed hosts through **`Arca` couriers** (`arca-courier = true`) outside the worker (cookieless otherwise; manifest grant replaces CORS per §4.1).
   - **Required W1b `nuntius` extensions (generic primitives, listed explicitly):** Today `nuntius` supports `Get`, `Head`, `Post`, `Form` with `BODY_MAX = 32 KiB` and `Deliver::Stream`/`Fd` responses. W1b extends `nuntius` with:
     - `Method::Put`, `Method::Delete`, `Method::Patch`, and
     - bounded streaming / sealed-fd request body uploads (up to `16 MiB` per request, avoiding in-memory buffering of large uploads).
     - WebSockets remain **out of scope for v1**; SSE and streaming replies already ride `nuntius`'s `Deliver::Stream`.
2. **Reading picked files & large assets (zero-copy `SEND_FD`):**
   - When the user picks a file via `Scrinium` (`files.pickOpen`), Core seals the bytes into a read-only `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`, `<= 64 MiB`) and transfers it via Limen **`SEND_FD`** (`ToChild::ProvideBlob { blob_id, mime, len }`), matching `doc-viewer`'s `Provide` ([limen.md §2.1](limen.md#21-doc-viewer)).
3. **Saving files (single chosen design — chunked upload over `RpcCall`):**
   - The UI worker sends **zero descriptors** to Core. After `files.pickSave` succeeds (gated by `SPEND_PRESS` + `Scrinium` picker), Core returns an opaque `save_id` and accepts sequential `files.saveChunk { save_id, seq, bytes, eof }` RPC frames (`<= 64 KiB` each, `~16 MiB/s` at Limen's `256 msg/s` cap, total capped at `MAX_SAVE_BYTES = 64 MiB`), writing atomically to the picked descriptor in Core.
4. **Preload boundary (ergonomics only, never policy):**
   - Any injected `window.atrium` helper shares the JS realm with app script and can be overwritten; it enforces **zero security policy**. All enforcement lives in the engine's loader, `atrium-webview-core`, `limend`, `nuntius`, `arcad`, and `frescod`.

### 4.4 Start-up, interaction latency, and memory measurements (gated in W1b)

A raw "time to first frame" metric can be gamed by painting a blank frame before JS initializes, and real-world SPA responsiveness on interpreter-only `LibJS` (JIT off) is the largest performance unknown in v1. W1b therefore measures and locks **three real metrics** (3 runs per arm on native arm64 HVF / amd64 KVM — never TCG):

1. **Launch-to-app-`Ready` latency (cold and warm standby):** Measured from launch until the worker sends `Ready` **and** the captured Fresco frame passes a non-blank rendered-UI check (canvas/toolbar visible in Excalidraw, editor pane visible in StackEdit, request builder visible in Hoppscotch). Per-app cold and warm (`LIMEN_WEBVIEW_STANDBY`) regression ceilings are locked from W1b's initial baseline measurements.
2. **Interaction latency on interpreter-only `LibJS` (measured first in W1b):**
   - **Excalidraw:** pointer-drag / shape draw to presented Fresco frame.
   - **StackEdit:** search/editor keystroke to updated Fresco frame.
3. **Peak RSS:** `512 MiB` default `rctl` ceiling on `org.atrium.webview.engine` (configurable up to policy ceiling in `[resources]`), recorded per target app in W1b.

---

## 5. Gesture/clipboard attestation and generic Core contract

### 5.1 Two explicit attestation mechanisms (verified in `frescod` and `limend`)

User input lands in the **UI worker's embed window**, not the Core's parent window, so Core never trusts an unattested UI RPC. Two existing Atrium mechanisms cover all gesture-gated actions cleanly:

1. **Clipboard (`Tabula`) — embed activation tokens (existing Navigator I6.4 path):**
   - As already implemented in [`frescod/src/activation.rs`](../../frescod/src/activation.rs#L72-L78), activation tokens minted for presses inside an island slot record `parent_window` and `parent_uid`.
   - `frescod` records `parent_window` and `parent_uid` identically for `web-view` slots. When the user presses Ctrl-C/Ctrl-X/Ctrl-V/Shift-Insert or clicks a copy/paste control inside the `web-view` window, `frescod` delivers the 16-byte activation token on that input event to the worker.
   - The worker forwards that 16-byte token in `RpcCall::ClipboardRead { token }` / `ClipboardWrite { token, ... }`. Core presents `token` directly to `tabulad`, which asks `frescod` `CONSUME` for `presenter_uid = parent_uid` (single-use, 1 s window, focused window check). No custom ledger is needed.
2. **Links, file pickers, printing, and `window.open` — Limen `SPEND_PRESS` (`0x0d`):**
   - `limend` extends `SPEND_PRESS` ([limen.md](limen.md#L513-L518)) from `web-island` to `web-view`. Before acting on `links.open`, `files.pickOpen`, `files.pickSave`, or `print.submit`, Core calls `SPEND_PRESS { embed }`; `frescod` confirms an unspent real key or pointer press landed on the `web-view` window within 2 s and spends it once, else returns `NO_PRESS` and Core refuses the RPC.

### 5.2 Fixed operation table for `libatrium_webcore.so.1` (`atrium-webview-core`)

`atrium-webview-core` exposes **only** this fixed operation table; unknown operations are rejected and dropped:

| Operation | Required `atrium.toml` Grant | Gesture Attestation | Backing Service |
|---|---|---|---|
| `storage.ls_commit / idb_commit / cache_commit` | App overlay (`[resources].storage`) | None (quota-enforced) | Core's `atrium-live-idb` in app overlay |
| `files.pickOpen` | `embeds` includes `"picker"` | `SPEND_PRESS` | `Scrinium` → sealed `ProvideBlob` (`SEND_FD`) |
| `files.pickSave` + `files.saveChunk` | `embeds` includes `"picker"` | `SPEND_PRESS` (on pick) | `Scrinium` (chunked `RpcCall`, `<= 64 MiB`) |
| `clipboard.read / write` | `clipboard = true` | 16 B embed activation token → `tabulad` | `Tabula` (UTF-8 text & PNG only) |
| `links.open` | `open-uri = true` | `SPEND_PRESS` | `Monstrator` (validated `http:`/`https:`) |
| `notify.send` | `notify = true` | None (`Praeco` rate-limited) | `Praeco` |
| `print.submit` | `embeds` includes `"print"` | `SPEND_PRESS` | `Prelum` (`print` sheet) |
| `menu.set` | `status-item = true` | None | `forum-bar` (`SetAppMenu`) |
| `embed.media_*` | `embeds` includes `"media-player"` | Autoplay/press per `navigator-media` | Limen sibling `media-player` |

*(HTTP/HTTPS requests, streaming/SSE, and >32 KiB uploads flow over the dedicated per-embed fetch socket backed by `nuntius` + optional `arca-courier = true`, not `RpcCall`.)*

---

## 6. Native Fresco rendering, controls, pop-ups, accessibility, and Fenestra

### 6.1 Fresco scenegraph output

`org.atrium.webview.engine` renders directly through [`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs):
- **Retained vector primitives:** `Node::Rect`, `Node::Fill` (paths & linear/radial gradients with unlinearized sRGB stops), `GROUP_FLAG_ALPHA_MASK`, `Node::Glyphs` / pinned glyph runs, `Node::Scroll`, and `ATRIUM_CORE_TEXTURE_PERSP` (`0x100F`).
- **Tight per-node raster leaves:** `<img>`, `<canvas>`, and unsupported filters/blends use bounded texture slots within `fresco-scene-server`'s `96 MiB` per-client cap — never full-window pixel fallback.

### 6.2 Controls, visual tokens, and `atrium-chrome`

- **`@atrium/tokens.css` & `@atrium/controls.css`:** Generated from [`pergola/src/theme/tokens.rs`](../../pergola/src/theme/tokens.rs) and checked in CI by `pergola/tests/atrium_token_parity.rs`.
  - `@atrium/tokens.css` exposes semantic CSS custom properties (`--atrium-bg`, `--atrium-surface`, `--atrium-fg`, `--atrium-accent`, `--atrium-border`, radii, spacing, `IBM Plex` fonts) and updates live on `frescod` `Event::Appearance` (light/dark, high contrast, accent, text scale) without reload.
  - `@atrium/controls.css` provides Atrium user-agent defaults for `<button>`, `<input>`, `<textarea>`, `<select>`, scrollbars, and keyboard-only `:focus-visible` rings matching [atrium-visual-language.md §14](../design/atrium-visual-language.md).
- **`atrium-chrome` waiver:** First-party apps never use `web-view` (D0). Third-party `web-view` apps automatically receive `forum-wm` SSD window chrome, focus rings, and `forum-bar` lifted global menus, and are exempt from `AGENTS.md`'s native `atrium-chrome` Rust widget requirement (while encouraged via `@atrium/controls.css` to keep at most one accent CTA per view).

### 6.3 Pop-ups (explicit v1 behavior)

HTML `<select>` dropdowns, context menus, tooltips, and date pickers render **inside the `web-view` slot** (clipped to the slot bounds) in v1, requiring zero new `frescod` popup-from-embed protocol. Top-level application menus lift out of the window into `forum-bar` via `SetMenu`. Embed-anchored Fresco pop-ups are deferred post-v1.

### 6.4 Accessibility

**None in v1.** Cross-boundary accessibility grafting waits on `atrium-ax` ([limen.md §9](limen.md#9-accessibility)) and is explicitly out of scope until `atrium-ax` lands.

### 6.5 Automatic Fenestra remote and future web serving

Because `org.atrium.webview.engine` submits standard retained Fresco scenes into `frescod`, every `web-view` app inherits [Fenestra](fenestra.md) automatically — streaming today to [`fenestra-view`](../../fenestra-view/src/lib.rs) on macOS and Linux (whole-desktop and per-app rootless), and later to browsers if/when [fenestra.md §14.5](fenestra.md#145-later-windows-and-a-browser)'s WebGPU/WebTransport viewer is built.

---

## 7. Limen `web-view` role messages and hard bounds

### 7.1 `limen::webview` messages (postcard-encoded)

| Direction | Message | Notes |
|---|---|---|
| Core → UI | `Mount { entry_path, app_id, appearance, ls_inline? }` + **`SEND_FD` (`ui.pack` `S_IFREG`)** | Sent once before worker enters Capsicum; `fdpass.rs` verifies read-only regular file and narrows rights to read/seek/fstat. |
| Core → UI | `SetAppearance { scheme, high_contrast, accent_rgba, text_scale_milli }` | Live `frescod` appearance update. |
| Core → UI | `ProvideBlob { blob_id, kind, mime, len }` + **`SEND_FD` (sealed `memfd`)** | Zero-copy handoff for `Scrinium`-picked files or initial `localStorage` snapshot > 32 KiB (`<= 64 MiB`). |
| Core → UI | `RpcReply { req_id, result }` / `Event { topic, payload }` | Bounded `<= 64 KiB`. |
| Core → UI | `MenuPicked { item_id }` / `Find { query, step }` / `SetZoom { zoom_64 }` | Menu dispatch & reading controls. |
| UI → Core | `Ready { title }` / `Title { text }` | Title `<= 256` B UTF-8, no control chars. |
| UI → Core | `RpcCall { req_id, op, payload }` | Bounded `<= 64 KiB`, zero descriptors (`files.saveChunk`, `clipboard.*`, `storage.*`, etc.). |
| UI → Core | `OpenLink { url }` | Validated `http:`/`https:` (`<= 2048` B); Core requires `SPEND_PRESS`. |
| UI → Core | `SetMenu { sections }` | Bounded flat menus matching `forum-ctl` caps. |
| UI → Core | `Embeds { list }` | Sibling embed rects (`media-player`, etc.) in UI window px. |
| UI → Core | `UnhandledKey { key, mods }` | Chrome shortcut bubble-up (mirrors `doc-viewer`). |

### 7.2 Hard bounds table (all enforced outside the UI worker)

| Resource / Field | Hard Limit | Enforcement Layer |
|---|---|---|
| Limen `web-view` frame size | `64 KiB` (`65_536` B) | `limend` + `atrium-webview-core` decoder (checked before allocation) |
| Limen message rate | `256 msg/s` each way, `64` in-flight `RpcCall`s | `limend` + `atrium-webview-core` |
| Sealed blob (`ProvideBlob`) / chunked save | `64 MiB` per blob or save, `128 MiB` total live blobs | `atrium-webview-core` + `limend` (`SEND_FD` sealed `memfd` check) |
| `localStorage` snapshot & quota | `5 MiB` total per app | `atrium-webview-core` |
| Sibling embeds (`Embeds`) | **`15`** per `web-view` (`1` web-view + `15` siblings = `16`, matching `limend`'s per-parent 16-embed hard cap in [limen.md §7](limen.md#L760)) | Core + `limend` (whole-or-hidden clipping inside slot) |
| App menu lifting (`SetMenu`) | `8` menus (`APP_MENU_MAX_MENUS`), `24`-char menu titles (`APP_MENU_MAX_TITLE`), `32` items (`APP_MENU_MAX_ITEMS`), `64` B item labels | Core + `forum-wm` (`forum-ctl/src/lib.rs`) |
| Fresco scene limits | `262_144` nodes, `4_096` groups, depth `32`, `96 MiB` texture budget | `fresco-scene-server` / `fresco-compute` |
| Clipboard / gesture attestation | 16 B embed activation token (`1 s`, single-use, `tabulad` → `frescod` for `parent_uid`); `SPEND_PRESS` (`2 s`, single-use) for links/picker/print | `frescod` + `tabulad` + `limend` |
| Storage quota (`atrium-live-idb`) | `[resources].storage` (default `256 MiB`, overlay `64M`–`8G`) | Core + overlay quota |
| Worker `rctl` ceiling | `512 MiB` RAM default, bounded CPU | `portcullisd` / `jaild` |

---

## 8. Licensing and Columen posture

### 8.1 Licensing ([LICENSING-POLICY.md](../LICENSING-POLICY.md), [fonts.md](fonts.md))

- **Code:** Atrium crates (`limen`, `atrium-webview-core`, `atrium-live-idb`, `atrium-web-pack`, `navigator-ladybird`, `navigator-media`) are MIT / Apache-2.0; Ladybird itself is `BSD-2-Clause` (built with GStreamer/FFmpeg omitted).
- **Fonts:** System fonts mounted read-only (`/usr/share/fonts/atrium`, including IBM Plex) follow [fonts.md](fonts.md), which explicitly admits OFL-1.1 and Apache-2.0 fonts and forbids GPL/LGPL/AGPL and proprietary fonts.
- **Required W0 audit:** [`scripts/navigator-i5-worker-audit.sh`](../../scripts/navigator-i5-worker-audit.sh) verifies the JIT-off symbol table, **not** third-party licenses. Before W1b ships, **W0 must run and check in a complete third-party license audit** of every C, C++, and Rust dependency linked into the pinned `org.atrium.webview.engine` binary (`python3 scripts/licence-audit.py` for Rust crates plus hand-checked license inventory of Ladybird's C/C++ third-party libraries).

### 8.2 Columen posture ([peregrinus.md §11](peregrinus.md#11-if-columen-replaces-freebsd))

Unlike unmodified Electron apps — which depend on Linux namespaces and `vmm.ko` and wait on Columen v2 (`peregrinus.md §11.3`) — this lane needs **no VM lane and no dual-mapped RWX memory** (JIT is off, W4). Core and worker map cleanly onto two Columen cells connected by capability endpoints. Porting the C++ Ladybird engine and its libraries onto Columen's POSIX personality remains substantial open work and is not claimed as free in Columen v1.

---

## 9. Phased build plan and acceptance gates

Every gate sources `scripts/lib/gate.sh`, verifies positive and negative controls, and checks real kernel jail/Capsicum state. **Per D0 condition 5, the `web-view` lane does not ship until W2 (the hostile-UI security gate) passes.**

| Phase | Deliverable | Acceptance Gate |
|---|---|---|
| **W0** | Spec accepted (D0–D8 + findings 1–21 closed) + **full third-party license audit of pinned Ladybird build**. | License audit `0` failing; reviewer sign-off. |
| **W1a** | **Plumbing without Ladybird:** Limen `web-view` role (fixed worker, per-`(persona, app)` worker UID, regular-file `SEND_FD` for `ui.pack` + `ProvideBlob`, `SPEND_PRESS` extension, `frescod` embed activation token `parent_window`/`parent_uid`, `REQUEST_WEBVIEW` per-embed fetch socket), shared crates (`atrium-webview-core`, `atrium-live-idb`), platform runtime `org.atrium.runtime.webcore` (`libatrium_webcore.so.1`) + ~30 KiB stub `bin/launch`, `@atrium/tokens.css` + `@atrium/controls.css` parity test, tested with a trivial fixture worker. | `scripts/webview-plumbing-vm-check.sh`: `ui.pack` regular-file `SEND_FD` passes unchanged `fdpass.rs`, distinct per-`(persona, app)` worker UID verified, embed clipboard activation token positive & negative controls against real `tabulad`, `SPEND_PRESS` positive & negative controls (link, picker, print), `ProvideBlob` + chunked save roundtrip, `localStorage` snapshot + commit, `forum-bar` menu lifting, live `OP_APPEARANCE`, `ECAPMODE` verified. |
| **W1b** | **Ladybird engine (`org.atrium.webview.engine`) + `nuntius` extensions** (`Put`/`Delete`/`Patch` + streaming/fd upload >32 KiB) + Limen `media-player` + standby pool (`LIMEN_WEBVIEW_STANDBY`), packed via `atrium-web-pack` (emitting Web Workers as files in `ui.pack`). **First step in W1b:** measure interpreter-only `LibJS` start-up (`Ready`) and interaction latency on the three targets before locking UX budgets. | `scripts/webview-apps-vm-check.sh`: the **three permissive target apps** (**Excalidraw** MIT, **StackEdit** Apache-2.0, **Hoppscotch** MIT) pass offline launch without Service Workers or `blob:` workers, `IndexedDB`/`localStorage` persistence across restart, `Scrinium` file open/save, `Tabula` clipboard, `Nuntius` cross-origin fetch (manifest grant replacing CORS) + `Arca` courier auth, `Monstrator` links, `Prelum` print, live Light/Dark switch, JIT-off symbol audit, and recorded launch-to-`Ready` + interaction + `<= 512 MiB` RSS budgets (3 runs per arm on native HVF/KVM). |
| **W2** *(ship blocker)* | **Hostile-UI security & fuzz gate:** Fuzz `limen::webview`, `ui.pack` archive reader, and `atrium-webview-core` RPC/storage/fetch decoders (32k+ corpus cases), verify forged/replayed clipboard tokens refused by `tabulad`, unsolicited link/picker/print refused without `SPEND_PRESS`, remote `<script src>` / `eval` / `blob:` worker / remote `<iframe>` / Service Worker / hardware API refusal, `rctl` OOM recovery (worker dies, Core survives), and Fenestra remote replay bit-exactness. | `scripts/webview-security-vm-check.sh` 100% pass + 0 fuzzer crashes + Miri/Kani harnesses on `limen::webview` and `ui.pack` decoders. |

### Explicitly deferred (not in v1)

- **Second pure-Rust DOM (`atrium-dom`) and WASM-AOT (`BundleForm::Ir`):** Deferred per D0 condition 3. Revisit only if: (1) W1b measurements show a concrete start-up, interaction, or memory gap on Ladybird, (2) a named app justifies it, (3) a strict HTML/CSS profile + conformance suite is written, and (4) it is compared directly against [insula.md §10.7](insula.md#107-declarative-ui) (an HTML/CSS-flavored declarative front end emitting Pergola widgets). *(Note: `taffy` 0.12.2 is already in Pergola; any future WASM-AOT path needs its own jailed install-time compiler spec and Cranelift/wasmtime license audit, distinguishing in-process robustness checks from external security bounds.)*
- **QuickJS-in-WASM "Stage 2" SPA emulation:** Dropped — emulating the browser DOM in a thin shim recreates the compatibility treadmill Ladybird already solves.
- **WebSockets**, **embed-anchored Fresco pop-ups**, and **cross-boundary accessibility** (`atrium-ax`, [limen.md §9](limen.md#9-accessibility)).

---

## 10. Decisions summary (D0–D8 — all accepted by Shankar, 2026-12-31)

| # | Decision | Status / Resolution |
|---|---|---|
| **D0** | Admit HTML/CSS/JS as a bounded compatibility lane (amending `insula.md §10` and `atrium-navigator.md §3.1–3.2`) | **Accepted (2026-12-31)** under the five conditions in §0.1. |
| **D1** | Engine scope | **Accepted (2026-12-31):** one engine for v1 (`org.atrium.webview.engine`, Ladybird). `atrium-dom` deferred behind §9's measured criteria. |
| **D2** | Content policy | **Accepted (2026-12-31):** strict signed-bundle (`ui.pack`) scripts/WASM/Web Workers only (`blob:` workers refused in v1 per Shankar's Finding 19 decision), JIT off, no remote scripts, manifest grant replaces CORS for granted `net-fetch` hosts (cookieless unless `Arca`-couriered), explicit policy for Service Workers, hardware APIs, frames, and navigation (§4.1). |
| **D3** | Generic declarative Core | **Accepted (2026-12-31):** fixed manifest-gated op table (§5.2) in platform-signed shared runtime `org.atrium.runtime.webcore` (`libatrium_webcore.so.1`) + tiny bundle stub `bin/launch` (§2.2). |
| **D4** | Generational handles in `navigator-dom` | **Accepted (2026-12-31):** deferred with `atrium-dom` (separate crate if ever built; robustness, not a security bound). |
| **D5** | Build order | **Accepted (2026-12-31):** **W1a** (role, plumbing, Core shared runtime, `SPEND_PRESS`, embed clipboard tokens, tokens/controls with trivial worker) before **W1b** (Ladybird + 3 permissive target apps); **W2** blocks shipping. |
| **D6** | In-UI WASM execution (`ui/*.wasm`) | **Accepted (2026-12-31):** JIT-off `LibWasm` interpreter in v1; install-time AOT precompilation deferred until measured. |
| **D7** | QuickJS-in-WASM Stage 2 | **Accepted (2026-12-31):** dropped from v1. |
| **D8** | Naming | **Accepted (2026-12-31):** plain descriptive names (`web-view`, `org.atrium.webview.engine`, `org.atrium.runtime.webcore`, `atrium-web-pack`), recorded in [NAMING.md](../NAMING.md). |
