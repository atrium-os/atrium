# Atrium Web-UI Compatibility Lane — Bundled HTML/CSS/JS Apps on Fresco

**Status:** Revision 2 (2026-12-31), incorporating review findings 1–10 and **D0 (accepted by Shankar, 2026-12-31)**. Ready for re-review. Nothing built yet.

**Related specs:**
[insula.md](insula.md) (§0.5–0.6 category collapse, §10 UI model — amended by D0),
[app-composition.md](app-composition.md) (Core / `[[workers]]` / system services),
[limen.md](limen.md) (cross-jail embed broker, `SEND_FD`, `SPEND_PRESS`, `REQUEST_ISLAND`),
[atrium-navigator.md](atrium-navigator.md) (§3.1–3.2 — amended by D0),
[atrium-navigator-legacy-web.md](atrium-navigator-legacy-web.md) (§6, §11),
[navigator-islands.md](navigator-islands.md) (jailed Ladybird, `navigator-ladybird/painter.rs`, I5 audit, I6.7 storage, I6.8 `SPEND_PRESS`, standby pool),
[peregrinus.md](peregrinus.md) (§10.1 invariants I1–I6, §11 Columen, §12.9–12.10 GTK4/Qt 6),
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
4. **Client-side JS is bounded to two places.** `atrium-navigator.md §3.1` is amended so JavaScript runs on the client only in Navigator live islands and in this signed-bundle compatibility lane. All code must come from the signed bundle, with **no remote script** and **JIT off**.
5. **Security is not weakened.** A compromised UI worker can do **no more than a hostile native app with the same `atrium.toml` manifest**, and **never holds an `Arca` secret**. The lane does not ship until §4 (content policy, origin, storage, data path) and §5 (press attestation via `SPEND_PRESS`) are closed, and it adds no exception to `W^X`, `jail-sysfil`, Portcullis, or the kernel.

`insula.md §10` and `atrium-navigator.md §3.1–3.2` are amended in the same commit as this revision.

### 0.2 Who this lane is for (and honest scope)

Chromium/Electron conflicts with Atrium on licensing (Blink retains LGPL files from WebKit/KHTML, [atrium-navigator-legacy-web.md §11.3](atrium-navigator-legacy-web.md#113-the-shortlist-and-what-the-licensing-policy-decides)), security (Node.js ambient authority, RWX JIT, Linux namespaces), and per-app footprint (~250–400 MiB duplicated per app).

- **Target audience:** Existing **web-first single-page applications (SPAs)** that already run in a browser (and would otherwise stay at Stage 0 inside Navigator's whole-page live lane) and gain **offline packaging, publisher signing, local capabilities (`Scrinium`, `Tabula`, `Praeco`, `forum-bar`), and native Fresco/Fenestra rendering**.
- **Honest Electron boundary:** Unmodified Electron desktop apps (Claude Desktop, VS Code, Slack) stay in the **Vaahana micro-VM lane** with Peregrinus Phase 1 (SSD chrome, HiDPI, `portal.Settings`, `DBusMenu` → `forum-bar`) and [Pons](pons.md). An Electron app whose main process holds substantial Node.js logic requires porting that backend to a native Atrium Core; this lane does not emulate Node.js.
- **Explicit non-goals:** No Node.js runtime, no arbitrary remote-URL browsing (that is Navigator), no second DOM toolkit (`atrium-dom`) in v1, no WASM-AOT compiler in v1, no new kernel syscalls, and no app-specific code in `portcullisd` or `jaild`.

### 0.3 Named target apps (W1b acceptance set)

Rather than gating on a synthetic React demo, W1b is gated against **three real-world web-first SPAs** spanning offline canvas/files, large local storage/search, and authenticated networked messaging:

| # | Target App | Primary Capabilities Exercised |
|---|---|---|
| **1** | **Excalidraw** | Offline bundle launch, `<canvas>`/SVG per-node raster slots beside vector UI, `Scrinium` file open/save via sealed `SEND_FD`, `Tabula` clipboard via `SPEND_PRESS`, live `OP_APPEARANCE` Light/Dark sync. |
| **2** | **DevDocs** | Large Core-backed `IndexedDB` / `Cache API` persistence (`live_idb`), fast keyboard search, scroll performance, external link handoff via `SPEND_PRESS` → `Monstrator`. |
| **3** | **Element Web** *(with **Cinny** as lighter Matrix bring-up milestone)* | Scoped per-embed `Nuntius` fetch + SSE/sync polling, `Arca` courier authentication (tokens never in worker), `Praeco` notifications, `forum-bar` app menus, and Limen `media-player` embeds. |

---

## 1. Position relative to Atrium's existing UI lanes

In [peregrinus.md §12.9–12.10](peregrinus.md#129-gtk4gtk3-atrium-integration--gsk-native-scenegraph), opt-in Phase 2 sidebands for GTK4 GSK (`ATRIUM_GSK=1`) and Qt 6 (`ATRIUM_QT_SCENEGRAPH=1`) demonstrated that foreign display lists can translate into native Fresco vectors with tight per-node raster fallback (e.g., live Ubuntu 24.04 Qt 6 captures achieving `texture: 0`, alongside live `OP_APPEARANCE` CSS/QSS token parity and `forum-bar` menu lifting). Navigator's [`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs) likewise translates Ladybird's `LibWeb` display lists directly into retained Fresco scenes inside a Capsicum-confined, JIT-off jail.

This lane reuses **Navigator's Ladybird engine and Fresco painter directly** behind a Limen role — no Linux micro-VM, no Wayland shim, and no `LD_PRELOAD` interposition.

| Lane | Target | Isolation | Scenegraph | Client JS |
|---|---|---|---|---|
| **Native** | First-party & new apps (`Pergola` + `atrium-chrome`) | Portcullis jail + `[[workers]]` | Native Fresco | None |
| **Web-UI compat (this spec)** | Signed bundled HTML/CSS/JS SPAs (Excalidraw, DevDocs, Element Web) | Core jail + fixed Limen worker (`org.atrium.webview.engine`) | Native Fresco (`navigator-ladybird/painter.rs`) | Bundled only, JIT off, no remote script |
| **Navigator live lane** | Arbitrary remote websites & hosted SaaS | Navigator broker + per-origin `org.atrium.navigator.engine` | Native Fresco (`navigator-ladybird/painter.rs`) | Per-origin, JIT off, explicit press/chip |
| **Peregrinus (Win32 / GTK4 / Qt 6)** | Unmodified Windows & Linux desktop apps | Vaahana runtime / micro-VM + `peregrinus-bridge` | Native Fresco (Win32; opt-in Phase 2 GTK4/Qt 6) | None |
| **Peregrinus VM + Pons** | Unmodified Electron apps (Claude, VS Code) | Vaahana micro-VM (`vmm.ko`) | Pixel + Phase 1 SSD / `DBusMenu` / `portal.Settings` | Inside guest VM only |

---

## 2. Architecture, packaging, and Limen provider model

### 2.1 Process topology

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  Signed .insula bundle (app Core + read-only ui/ tree)                       │
│                                                                              │
│  ┌──────────────────────────────┐  Limen web-view role  ┌─────────────────┐  │
│  │ App Core (Portcullis jail)   │◄─── postcard + ──────►│ Fixed worker:   │  │
│  │ • per-(persona, app) uid     │   SEND_FD +           │ org.atrium.     │  │
│  │ • custom native ELF or       │   SPEND_PRESS         │ webview.engine  │  │
│  │   bin/atrium-web-core        │                       │ (Ladybird)      │  │
│  │ • holds atrium.toml caps     │  per-embed Nuntius    │ • worker uid    │  │
│  │ • owns top-level window,     │◄── fetch socket ─────►│ • Capsicum      │  │
│  │   SSD / forum-bar menus      │   (Arca couriers      │ • ZERO caps     │  │
│  │ • owns overlay storage       │    outside worker)    │ • ZERO sockets  │  │
│  │   (live_idb / Cache API)     │                       │ • JIT OFF       │  │
│  │ • mediates Scrinium, Tabula, │                       │ • RO ui_dir_fd  │  │
│  │   Praeco, Prelum, Monstrator │                       │ • native Fresco │  │
│  └──────┬───────────────────────┘                       └────────┬────────┘  │
│         │ Limen sibling embeds (<= 15)                           │ embed     │
│         ▼                                                        ▼ slot      │
│   media-player / picker / pdf-viewer                           frescod       │
│                                                         (composition, input, │
│                                                          SPEND_PRESS,        │
│                                                          Fenestra streaming) │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 2.2 Fitting Limen and Opifex as built (no broken manifest assumptions)

As built, Opifex shared runtimes ([opifex.md §14.13](opifex.md#1413-shared-runtimes-as-built-2026-11-29)) carry `.so` libraries checked by `SONAME` only (never executables, and `RuntimeRequirement` requires `catalog`, `publisher`, and string `abi`), and Limen has no provider rule for executing code from the parent's own bundle. This spec fits both mechanisms cleanly with **no new `portcullisd` manifest primitives**:

1. **Engine packaging — fixed system worker (`org.atrium.webview.engine`):**
   - Installed once on the system in the exact shape of `org.atrium.navigator.engine` ([limen.md §2.0](limen.md#20-system-roles-and-user-roles)): a fixed Limen worker bundle with a system worker rule naming `_limen` as caller, its own non-root worker uid, and no `graphics` capability in its manifest (`limend` opens an embed-only Fresco connection via `EMBED_CONNECT` and passes it over `SCM_RIGHTS` at launch).
   - App bundles carry **zero copy of Ladybird**. They carry only their `ui/` HTML/CSS/JS/WASM assets and a tiny Core binary (KB–MB).
   - **Mount handoff via `SEND_FD`:** The `web-view` role declares `takes_fd = true` in `limen::catalogue`. On attach, Core opens its own read-only `ui/` directory (`O_RDONLY | O_DIRECTORY`) and sends it once in `ToChild::Mount` using Limen `SEND_FD` (`0x06`). `limend` verifies it is a directory fd (no symlinks escaping the bundle root; worker resolves strictly with `openat` + `O_RESOLVE_BENEATH` / `CAP_LOOKUP | CAP_READ | CAP_FSTAT` rights narrowed before forwarding), then the worker enters Capsicum (`cap_enter(2)`).

2. **Core packaging — custom native Core or bundled `bin/atrium-web-core`:**
   - Apps with custom backend logic compile their own native Rust/C Core ELF as `[bundle].entry`.
   - Pure web SPAs (like Excalidraw or DevDocs) need no custom Rust code: `atrium-web-pack` places the small prebuilt **`bin/atrium-web-core`** executable (statically linked or base-linked only, ~1–2 MiB, automatically deduplicated at rest across all installed apps by **Tessera CAS**) inside the `.insula` bundle. `bin/atrium-web-core` implements only the fixed, manifest-gated operation table in §5.2.

3. **Manifest (`atrium.toml` — valid under today's `portcullis-toml`):**

```toml
[app]
id      = "org.excalidraw.app"
name    = "Excalidraw"
version = "0.18.0"
entry   = "bin/atrium-web-core"

[bundle]
form = "native"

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

*(Apps needing network also declare `net-fetch = true` and `net-fetch-sites = ["..."]`, plus `arca-courier = true` for courier-authenticated endpoints, `"media-player"` in `embeds` when rendering `<video>`/`<audio>`, and `"print"` in `embeds` for Prelum printing.)*

### 2.3 User visibility

Unlike Navigator's remote live islands, a `web-view` app's scripts come from a **publisher-signed bundle** consented at install time, so launching the app does **not** require a per-visit Start press or show Navigator's amber "live code" strip. To keep the compatibility lane transparent (parallel to [app-composition.md §7](app-composition.md#7-monolithic-ports)), **Opifex's install sheet and Curia's app details page** state plainly that the app uses the HTML/CSS web-view compatibility engine and list its manifest capabilities.

---

## 3. Security invariants (W1–W6)

| Invariant | Statement |
|---|---|
| **W1** | **Manifest-bounded blast radius (honest statement).** The UI worker process holds zero capabilities. With a custom Core, the Core filters UI requests down to its own narrow domain RPC. With the generic Core (`atrium-web-core`), the UI worker can invoke only the fixed operations of §5.2, each gated by `atrium.toml` and (where gesture-bound) `SPEND_PRESS`. In both cases, **a fully compromised UI worker can do no more than a hostile native app with the same manifest, and never sees an `Arca` secret.** |
| **W2** | **Server-side authority.** `fresco-scene-server`, `limend`, `portcullisd`, `forum-wm`, `tabulad`, `nuntius`, and `arcad` enforce all structural, memory, rate, network, and press-attestation bounds. Core treats every UI-worker message as hostile. |
| **W3** | **No secrets and no ambient authority in the UI worker.** No Node.js, no writable filesystem, no raw sockets, and no `Arca` cookies/tokens/keys ever enter `org.atrium.webview.engine`. Authenticated requests are executed by `Arca` couriers outside the worker. |
| **W4** | **No RWX JIT.** `LibJS` and `LibWasm` run interpreter-only (verified by [`scripts/navigator-i5-worker-audit.sh`](../../scripts/navigator-i5-worker-audit.sh)); `kern.elf64.allow_wx=0` (`MAP_WXORX`), `jail-sysfil`, and Capsicum hold with zero exceptions. |
| **W5** | **Persona data isolation.** Persistent state (`localStorage`, `IndexedDB`, `Cache API`) is persisted strictly by the Core inside the app's per-(persona, app) encrypted Tessera overlay (or `Arca` for credentials), never by the UI worker and never in `/var/db` or `/tmp`. |
| **W6** | **Zero app-specific daemon/kernel code.** No app-specific logic in `portcullisd` or `jaild`; zero new kernel syscalls or kmods. |

---

## 4. Ladybird engine policy: content, origin, storage, data path, and budgets

This section closes every policy gap for `org.atrium.webview.engine`.

### 4.1 Content policy (enforced inside the engine + broker, never by preload)

| Resource / Mechanism | Policy |
|---|---|
| **Scripts (`<script>`, ES modules, Web Workers) & WASM** | **Signed bundle only** (`atrium-bundle://<app-id>/...`). Remote `<script src>`, `data:`/`blob:` executable scripts, and `javascript:` URLs are refused by the engine's resource loader. `eval()` / `new Function()` are disabled by locked CSP (`script-src 'self' 'wasm-unsafe-eval'` only for bundle WASM compilation into `LibWasm` interpreter — never JIT). |
| **Stylesheets & fonts** | Bundle-local stylesheets and fonts plus Atrium's read-only system font library ([fonts.md](fonts.md)). Remote stylesheets/fonts are allowed only if their host is in `net-fetch-sites` (typed validation, cookieless unless couriered). |
| **Remote images & media** | Allowed only from hosts listed in `net-fetch-sites` via the per-embed Nuntius channel (§4.3). `<video>`/`<audio>` decodes exclusively in Limen's `media-player` sibling embed (`navigator-media`), never inside Ladybird. |
| **Subframes (`<iframe>`)** | Same-bundle frames (`atrium-bundle://<app-id>/...`) run in the same worker. **Remote `<iframe>` origins are refused in v1** (authentication uses Limen `sign-in` / `credential` roles or `Monstrator` → Navigator, never arbitrary nested remote frames). |
| **Fetch / XHR / SSE / WebSockets** | Allowed strictly to hosts listed in `atrium.toml` `net-fetch-sites` through the worker's scoped fetch channel (§4.3). Loopback and private LAN addresses remain refused by `Nuntius` unless explicitly granted. |
| **Navigation & `window.open()`** | Top-level navigation outside `atrium-bundle://<app-id>/` is forbidden. Clicking an external `http:`/`https:` link or calling `window.open()` sends `OpenLink` to Core, which verifies **`SPEND_PRESS`** (§5.1) and hands the validated URL to `Monstrator`. |

### 4.2 Origin and persistent storage

- **Bundle origin:** Every app gets a deterministic, app-scoped origin **`atrium-bundle://<app-id>`** (e.g., `atrium-bundle://org.excalidraw.app`, where `<app-id>` is the validated reverse-DNS manifest ID). Never `file://`, never opaque `null`, never shared across apps or personas.
- **`localStorage`, `IndexedDB`, and `Cache API`:**
  - When `atrium.toml` omits `[resources].storage` (or sets persistent storage off in app config): all three may run **memory-only** and be discarded on exit.
  - When persisted in the app's overlay: backed by the **Core** inside the app's per-(persona, app) encrypted Tessera overlay, reusing Navigator I6.7's `live_idb::Stores` log-and-fold design and quota enforcement ([navigator-islands.md I6.7](navigator-islands.md#i67-proposal-indexeddb-kept-d15-2026-11-25)). The Core enforces the byte quota within `[resources].storage` (default `256 MiB`, overlay range `64M`–`8G` per `portcullis-toml`); the UI worker holds zero writable file descriptors.

### 4.3 Data path (solving the 64 KiB `RpcCall` bottleneck)

Control RPCs stay small; bulk network and file bytes never transit 64 KiB Limen frames:

1. **Network streaming (HTTP/HTTPS, large responses, SSE, WebSockets, remote images):**
   - Mirrors `REQUEST_ISLAND` / `IslandFetch` ([limen.md](limen.md#L506-L512)): `REQUEST_WEBVIEW` creates a private fetch socketpair between Core (acting as the scoped fetch broker) and `org.atrium.webview.engine` (passed on worker fd 1 before `cap_enter`).
   - Core routes requests from that socket to `Nuntius` (enforcing `net-fetch-sites`, MIME/size limits, streaming chunks, SSE, and WebSockets). For hosts requiring authentication, Core routes through an **`Arca` courier** (`arca-courier = true`) outside the worker so bearer tokens and `HttpOnly` cookies never touch Ladybird.
2. **Large local payloads & picked files (zero-copy sealed blobs):**
   - When the user picks a file via `Scrinium` (or Core passes a large asset > 32 KiB to the UI), Core copies/seals the bytes into a read-only `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`, bounded by `MAX_BLOB_BYTES = 64 MiB`) and sends it via Limen **`SEND_FD`** (`ToChild::ProvideBlob { blob_id, mime, len }`), matching `doc-viewer`'s `Provide` mechanism ([limen.md §2.1](limen.md#21-doc-viewer)).
   - For saving a file (`files.pickSave`), Core opens the `Scrinium`-picked destination descriptor in Core, grants the worker a one-shot sealed-write or chunked upload channel capped by quota, and never exposes host paths or raw writable directory fds to the worker.
3. **Preload boundary (ergonomics only, never policy):**
   - `org.atrium.webview.engine` may expose a convenience `window.atrium` helper (wrapping `RpcCall`, `ProvideBlob` handles, and menu updates) for apps that opt into it. Because it shares the JS realm with app code, app scripts can overwrite or bypass it; **the preload enforces zero security policy**. Every policy check lives in the engine's C++/Rust loader, Core, `limend`, `Nuntius`, `Arca`, and `frescod`.

### 4.4 Start-up latency and memory budget (gated in W1b)

Navigator's hardened Ladybird island measured ~1.0 s cold start (press to first frame) and 235–313 ms warm start with `LIMEN_ISLAND_STANDBY=1` ([navigator-islands.md](navigator-islands.md#L2393), [standby pool](navigator-islands.md#L1791-L1843)). For `web-view`:

- **Cold start target:** `<= 1.0 s` from launch to first native Fresco frame (measured on native arm64 HVF / amd64 KVM, 3 runs per arm — never TCG).
- **Warm start target (with per-persona standby pool):** `<= 350 ms` reusing Limen's existing standby-engine mechanism (`LIMEN_WEBVIEW_STANDBY`, unattached Capsicum worker waiting on `Assign` before receiving `ui_dir_fd` and the fetch socket).
- **Peak memory ceiling:** `512 MiB` default `rctl` limit on `org.atrium.webview.engine` (configurable up to policy ceiling in `[resources]`). Both cold/warm latency and peak RSS are measured and asserted in W1b.

---

## 5. Press attestation (`SPEND_PRESS`) and generic Core contract

### 5.1 Closing the wrong-window activation gap

Because pointer and keyboard events land in the **UI worker's embed window** — not the Core's parent window — Core cannot rely on its own window's input events and **must never take the UI worker's word** that a user gesture happened.

Instead, `web-view` reuses Limen's existing **`SPEND_PRESS` (`0x0d`)** mechanism ([limen.md](limen.md#L513-L518), already proven in `navigator-islands.md` I6.8):

1. `limend` extends `SPEND_PRESS` from `web-island` to `web-view`: when Core calls `SPEND_PRESS { embed }`, `limend` queries `frescod` (`slot::op::SPEND_PRESS`), which confirms that a real compositor press was routed to that bound `web-view` window within 2 s and marks it spent (single-use).
2. **Gesture-gated operations requiring `SPEND_PRESS` before Core acts:**
   - `open-uri` / `window.open` → `Monstrator`
   - `files.pickOpen` / `files.pickSave` → `Scrinium` picker
   - `clipboard.write` / `clipboard.read` → `Tabula` (for `Tabula`, `frescod`'s embed press attestation mints/vouches the clipboard activation token for that embed's press rather than forging one from Core; any shared `ActivationLedger` helper is factored out of `peregrinus-input` into a shared SDK crate rather than duplicated)
   - `print.submit` → `Prelum` sheet
3. An unsolicited UI RPC with no unspent press in the `web-view` slot receives `NO_PRESS` from `limend` and is refused cleanly by Core.

### 5.2 Fixed operation table for generic Core (`bin/atrium-web-core`)

`atrium-web-core` exposes **only** the fixed operations below; unknown operations are rejected and dropped:

| Operation | Required `atrium.toml` Grant | Press Check | Backing Service |
|---|---|---|---|
| `storage.get / set / del / idb_commit / cache_commit` | App overlay (`[resources].storage`) | None (quota-enforced) | Core's `live_idb::Stores` in app overlay |
| `files.pickOpen` | `embeds` includes `"picker"` | `SPEND_PRESS` | `Scrinium` → sealed `ProvideBlob` (`SEND_FD`) |
| `files.pickSave` | `embeds` includes `"picker"` | `SPEND_PRESS` | `Scrinium` (Core writes bounded payload) |
| `clipboard.read / write` | `clipboard = true` | `SPEND_PRESS` + `Tabula` token | `Tabula` (UTF-8 text & PNG only) |
| `links.open` | `open-uri = true` | `SPEND_PRESS` | `Monstrator` (validated `http:`/`https:`) |
| `notify.send` | `notify = true` | None (rate-limited by `Praeco`) | `Praeco` |
| `print.submit` | `embeds` includes `"print"` | `SPEND_PRESS` | `Prelum` (via `print` sheet) |
| `menu.set` | `status-item = true` | None | `forum-bar` (`SetAppMenu`) |
| `embed.media_*` | `embeds` includes `"media-player"` | Autoplay/press per `navigator-media` | Limen sibling `media-player` |

*(Network fetches, SSE, and WebSockets flow over the dedicated per-embed fetch socket, gated by `net-fetch` / `net-fetch-sites` and optional `arca-courier = true`, not `RpcCall`.)*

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

- **In-slot pop-ups in v1:** HTML `<select>` dropdowns, context menus, tooltips, and date pickers render **inside the `web-view` slot** (clipped to the slot bounds) in v1, requiring zero new `frescod` popup-from-embed protocol. Top-level application menus lift out of the window into `forum-bar` via `SetMenu`.
- **Post-v1:** Promoting `<select>` and context menus to `frescod` pop-ups anchored to an embed slot is deferred until `frescod` adds embed-anchored popup support.

### 6.4 Accessibility (aligned with `limen.md §9`)

Per [limen.md §9](limen.md#9-accessibility), cross-boundary accessibility grafting waits on `atrium-ax` and is **not in v1**. Until `atrium-ax` lands, the `web-view` child window exposes its accessibility tree independently when focused, matching `doc-viewer` and `web-island`.

### 6.5 Automatic Fenestra remote and future web serving

Because `org.atrium.webview.engine` submits standard retained Fresco scenes into `frescod`, every `web-view` app inherits [Fenestra](fenestra.md) automatically — streaming today to [`fenestra-view`](../../fenestra-view/src/lib.rs) on macOS and Linux (whole-desktop and per-app rootless), and later to browsers if/when [fenestra.md §14.5](fenestra.md#145-later-windows-and-a-browser)'s WebGPU/WebTransport viewer is built.

---

## 7. Limen `web-view` role messages and hard bounds

### 7.1 `limen::webview` messages (postcard-encoded)

| Direction | Message | Notes |
|---|---|---|
| Core → UI | `Mount { entry_path, app_id, appearance }` + **`SEND_FD` (`ui_dir_fd`)** | Sent once before worker enters Capsicum; `ui_dir_fd` narrowed to `CAP_LOOKUP \| CAP_READ \| CAP_FSTAT`. |
| Core → UI | `SetAppearance { scheme, high_contrast, accent_rgba, text_scale_milli }` | Live `frescod` appearance update. |
| Core → UI | `ProvideBlob { blob_id, mime, len }` + **`SEND_FD` (sealed `memfd`)** | Zero-copy handoff for `Scrinium`-picked files or large assets (`<= 64 MiB`). |
| Core → UI | `RpcReply { req_id, result }` / `Event { topic, payload }` | Bounded `<= 64 KiB`. |
| Core → UI | `MenuPicked { item_id }` / `Find { query, step }` / `SetZoom { zoom_64 }` | Menu dispatch & reading controls. |
| UI → Core | `Ready { title }` / `Title { text }` | Title `<= 256` B UTF-8, no control chars. |
| UI → Core | `RpcCall { req_id, op, payload }` | Bounded `<= 64 KiB`, no descriptors. |
| UI → Core | `OpenLink { url }` | Validated `http:`/`https:` (`<= 2048` B); Core requires `SPEND_PRESS`. |
| UI → Core | `SetMenu { sections }` | Bounded flat menus matching `forum-ctl` caps. |
| UI → Core | `Embeds { list }` | Sibling embed rects (`media-player`, etc.) in UI window px. |
| UI → Core | `UnhandledKey { key, mods }` | Chrome shortcut bubble-up (mirrors `doc-viewer`). |

### 7.2 Hard bounds table (all enforced outside the UI worker)

| Resource / Field | Hard Limit | Enforcement Layer |
|---|---|---|
| Limen `web-view` frame size | `64 KiB` (`65_536` B) | `limend` + Core decoder (checked before allocation) |
| Limen message rate | `256 msg/s` each way, `64` in-flight `RpcCall`s | `limend` + Core |
| Sealed blob (`ProvideBlob`) | `64 MiB` per blob, `128 MiB` total live | Core + `limend` (`SEND_FD` sealed `memfd` check) |
| Sibling embeds (`Embeds`) | **`15`** per `web-view` (`1` web-view + `15` siblings = `16`, matching `limend`'s per-parent 16-embed hard cap in [limen.md §7](limen.md#L760)) | Core + `limend` (whole-or-hidden clipping inside slot) |
| App menu lifting (`SetMenu`) | `8` menus (`APP_MENU_MAX_MENUS`), `24`-char menu titles (`APP_MENU_MAX_TITLE`), `32` items (`APP_MENU_MAX_ITEMS`), `64` B item labels | Core + `forum-wm` (`forum-ctl/src/lib.rs`) |
| Fresco scene limits | `262_144` nodes, `4_096` groups, depth `32`, `96 MiB` texture budget | `fresco-scene-server` / `fresco-compute` |
| Gesture / activation window | Real press in `web-view` slot within `2 s`, single-use | `limend` `SPEND_PRESS` + `frescod` |
| Storage quota (`live_idb` / Cache) | `[resources].storage` (default `256 MiB`, overlay `64M`–`8G`) | Core + overlay quota |
| Worker `rctl` ceiling | `512 MiB` RAM default, bounded CPU | `portcullisd` / `jaild` |

---

## 8. Licensing and Columen posture

### 8.1 Licensing ([LICENSING-POLICY.md](../LICENSING-POLICY.md), [fonts.md](fonts.md))

- **Code:** Atrium crates (`limen`, `atrium-web-core`, `atrium-web-pack`, `navigator-ladybird`, `navigator-media`) are MIT / Apache-2.0; Ladybird itself is `BSD-2-Clause` (built with GStreamer/FFmpeg omitted).
- **Fonts:** System fonts mounted read-only (`/usr/share/fonts/atrium`, including IBM Plex) follow [fonts.md](fonts.md), which explicitly admits OFL-1.1 and Apache-2.0 fonts and forbids GPL/LGPL/AGPL and proprietary fonts.
- **Required W0 audit:** [`scripts/navigator-i5-worker-audit.sh`](../../scripts/navigator-i5-worker-audit.sh) verifies the JIT-off symbol table, **not** third-party licenses. Before W1b ships, **W0 must run and check in a complete third-party license audit** of every C, C++, and Rust dependency linked into the pinned `org.atrium.webview.engine` binary (`python3 scripts/licence-audit.py` for Rust crates plus hand-checked license inventory of Ladybird's C/C++ third-party libraries).

### 8.2 Columen posture ([peregrinus.md §11](peregrinus.md#11-if-columen-replaces-freebsd))

Unlike unmodified Electron apps — which depend on Linux namespaces and `vmm.ko` and wait on Columen v2 (`peregrinus.md §11.3`) — this lane needs **no VM lane and no dual-mapped RWX memory** (JIT is off, W4). Core and worker map cleanly onto two Columen cells connected by capability endpoints. Porting the C++ Ladybird engine and its libraries onto Columen's POSIX personality remains substantial open work and is not claimed as free in Columen v1.

---

## 9. Phased build plan and acceptance gates

Every gate sources `scripts/lib/gate.sh`, verifies positive and negative controls, and checks real kernel jail/Capsicum state.

| Phase | Deliverable | Acceptance Gate |
|---|---|---|
| **W0** | Spec acceptance (D0–D8) + **full third-party license audit of pinned Ladybird build** + `NAMING.md` / `insula.md` / `atrium-navigator.md` updates. | License audit `0` failing; reviewer sign-off. |
| **W1a** | **Plumbing without Ladybird:** Limen `web-view` role (fixed worker, `SEND_FD` mount + `ProvideBlob`, `SPEND_PRESS` extension, `REQUEST_WEBVIEW` per-embed fetch socket), generic Core (`bin/atrium-web-core` fixed op table), `@atrium/tokens.css` + `@atrium/controls.css` parity test, tested with a trivial fixture worker. | `scripts/webview-plumbing-vm-check.sh`: mount fd narrowed to `CAP_LOOKUP\|CAP_READ\|CAP_FSTAT`, `SPEND_PRESS` positive & negative controls (clipboard, link, picker), `ProvideBlob` 16 MiB roundtrip, `forum-bar` menu lifting, live `OP_APPEARANCE`, `ECAPMODE` verified. |
| **W1b** | **Ladybird engine on top (`org.atrium.webview.engine`)** + Core-backed `live_idb`/Cache storage + Limen `media-player` + standby pool (`LIMEN_WEBVIEW_STANDBY`), packed via `atrium-web-pack`. | `scripts/webview-apps-vm-check.sh`: the **three named target apps** (**Excalidraw**, **DevDocs**, **Element Web** via **Cinny** bring-up) pass offline launch, storage persistence across restart, `Scrinium` file open/save, `Tabula` clipboard, `Nuntius` + `Arca` courier auth, `Monstrator` links, live Light/Dark switch, JIT-off symbol audit, and cold (`<= 1.0 s`) / warm (`<= 350 ms`) / RSS (`<= 512 MiB`) budgets (3 runs per arm on native HVF/KVM). |
| **W2** | **Hostile-UI security & fuzz gate:** Fuzz `limen::webview` and Core RPC/storage/fetch decoders (32k+ corpus cases), verify unsolicited clipboard/link/picker refusal without `SPEND_PRESS`, remote `<script src>` / `eval` / remote `<iframe>` refusal, `..`/symlink escape refusal on `ui_dir_fd`, `rctl` OOM recovery (worker dies, Core survives), and Fenestra remote replay bit-exactness. | `scripts/webview-security-vm-check.sh` 100% pass + 0 fuzzer crashes + Miri/Kani harnesses on `limen::webview` wire types. |

### Explicitly deferred (not in v1)

- **Second pure-Rust DOM (`atrium-dom`) and WASM-AOT (`BundleForm::Ir`):** Deferred per D0 condition 3. Revisit only if: (1) W1b measurements show a concrete start-up or memory gap on Ladybird, (2) a named app justifies it, (3) a strict HTML/CSS profile + conformance suite is written, and (4) it is compared directly against [insula.md §10.7](insula.md#107-declarative-ui) (an HTML/CSS-flavored declarative front end emitting Pergola widgets). *(Note: `taffy` 0.12.2 is already in Pergola; any future WASM-AOT path would require its own install-time jailed compiler spec and Cranelift/wasmtime license audit, and would state clearly which in-process checks are robustness vs. external security bounds.)*
- **QuickJS-in-WASM "Stage 2" SPA emulation:** Dropped — emulating the browser DOM in a thin shim recreates the compatibility treadmill Ladybird already solves.
- **Embed-anchored Fresco pop-ups** (`<select>`/context menus outside slot bounds) and **cross-boundary accessibility** (`atrium-ax`, [limen.md §9](limen.md#9-accessibility)).

---

## 10. Decisions summary (D0–D8)

| # | Decision | Status / Resolution |
|---|---|---|
| **D0** | Admit HTML/CSS/JS as a bounded compatibility lane (amending `insula.md §10` and `atrium-navigator.md §3.1–3.2`) | **Accepted (Shankar, 2026-12-31)** under the five conditions in §0.1. |
| **D1** | Engine scope | **One engine for v1:** fixed worker `org.atrium.webview.engine` (Ladybird). `atrium-dom` deferred behind §9's measured criteria. |
| **D2** | Content policy | **Strict signed-bundle scripts/WASM only**, JIT off, no remote scripts, explicit policy for network/images/frames/navigation (§4.1). |
| **D3** | Generic declarative Core (`bin/atrium-web-core`) | **Yes**, with the fixed manifest-gated op table in §5.2; packaged inside the app bundle by `atrium-web-pack` (deduplicated in Tessera CAS), not inside an Opifex `.so` shared runtime. |
| **D4** | Generational handles in `navigator-dom` | Deferred with `atrium-dom` (kept in a separate crate if ever built so Navigator's deterministic path cannot regress; explicitly robustness, not a security bound). |
| **D5** | Build order | **W1a** (role, fixed provider plumbing, Core RPC, `SPEND_PRESS`, tokens/controls with trivial worker) before **W1b** (Ladybird + 3 target apps). |
| **D6** | In-UI WASM execution (`ui/*.wasm`) | **JIT-off `LibWasm` interpreter** in v1; install-time AOT precompilation deferred until measured. |
| **D7** | QuickJS-in-WASM Stage 2 | **Dropped from v1.** |
| **D8** | Naming | Plain descriptive names (`web-view` Limen role, `org.atrium.webview.engine`, `bin/atrium-web-core`, `atrium-web-pack`), added to [NAMING.md](../NAMING.md). |
