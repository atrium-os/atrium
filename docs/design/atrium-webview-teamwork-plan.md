# Teamwork Plan: Atrium Web-UI Compatibility Lane (W0–W2)

**Status:** Ready for `/teamwork` execution (**D0–D8 and Finding 19 accepted 2026-12-31, Shankar; Revision 4 at `65ef9aa`**).
**Design authority:** [`../spec/atrium-webview.md`](../spec/atrium-webview.md) (review closed, Findings 1–21 resolved), [`../spec/limen.md`](../spec/limen.md), [`../spec/nuntius.md`](../spec/nuntius.md), [`../spec/navigator-islands.md`](../spec/navigator-islands.md), [`../spec/peregrinus.md`](../spec/peregrinus.md) §5.1–§5.2, [`../spec/insula.md`](../spec/insula.md) §10.1, [`../spec/atrium-navigator.md`](../spec/atrium-navigator.md) §3.1–§3.2.

---

## 0. Mission & Execution Strategy

Deliver the **Atrium Web-UI Compatibility Lane** (`web-view` Limen role + fixed Ladybird engine `org.atrium.webview.engine` + platform-signed shared Core runtime `org.atrium.runtime.webcore`) in four strictly gated waves, with **zero merge conflicts across parallel tracks** and **zero weakening of Atrium's security invariants**:

- **Wave 1 (Parallel — starts immediately):** Complete **W0** (Ladybird third-party license audit) alongside all three independent **W1a / W1b foundation tracks**: Limen/Fresco/Portcullis role plumbing (Track A), shared storage + `ui.pack` + CSS token/control stylesheets (Track B), and generic `nuntius` HTTP method/upload extensions (Track C).
- **Wave 2 (Parallel — after Wave 1 interface freeze):** Build the shared Core runtime `org.atrium.runtime.webcore` (`libatrium_webcore.so.1`) + stub + `atrium-web-pack` + W1a plumbing gate (Track D), in parallel with `org.atrium.webview.engine` Ladybird integration (Track E).
- **Wave 3 (W1b Real-App Gate & Benchmarks — after Wave 2 + W0 audit green):** Package and gate the three **permissive** target apps (**Excalidraw** MIT, **StackEdit** Apache-2.0, **Hoppscotch** MIT), measuring launch-to-settled-`Ready` and **interpreter-only `LibJS` interaction latency** first before locking UX budgets (Track F).
- **Wave 4 (Mandatory Ship Blocker — W2 Adversarial Security & Fuzz Gate):** Independent adversarial audit of all diffs, fuzzer + Miri/Kani harnesses, hostile-UI negative controls, `rctl` OOM recovery, and Fenestra remote replay parity (Track R). **Per D0 condition 5, the lane does not ship until Wave 4 passes with 0 open findings.**

### Non-negotiable engineering rules for every worker
- Follow [`AGENTS.md`](../../AGENTS.md): permissive licenses only (`python3 scripts/licence-audit.py <crate>` on every new/modified crate); build on host never in VM; every `unsafe` block needs a `SAFETY:` comment; zero `unwrap`/`expect`/unchecked slicing on peer-controlled bytes; every error on an authority check denies; every gate script sources `scripts/lib/gate.sh`.
- **Keep [`limen/src/fdpass.rs`](../../limen/src/fdpass.rs) unchanged** (never widen it to accept directory descriptors; `ui.pack` is a regular `S_IFREG` file).
- **Zero `blob:` or `data:` Web Workers in v1** (D0 condition 4 / Finding 19); `atrium-web-pack` emits workers as regular files inside `ui.pack`.
- **Amend companion specs in the commits that land each generic change:** [`../spec/limen.md`](../spec/limen.md) and [`../spec/app-composition.md`](../spec/app-composition.md) in Track A; [`../spec/nuntius.md`](../spec/nuntius.md) in Track C.
- **Strict file ownership per track:** Workers stay strictly inside their assigned files/crates so parallel waves merge cleanly.

---

## 1. Dependency Graph & Parallel Waves

```text
  WAVE 1 (Parallel — starts immediately, zero file overlap)
  ┌─────────────────────┐  ┌─────────────────────────┐  ┌─────────────────────────┐  ┌────────────────────────┐
  │ Track W0            │  │ Track A (W1a Broker)    │  │ Track B (W1a Storage,   │  │ Track C (W1b Nuntius)  │
  │ Ladybird 3rd-Party  │  │ • limen::webview role   │  │   ui.pack & Tokens)     │  │ • PUT / DELETE / PATCH │
  │ License Audit       │  │ • REQUEST_WEBVIEW       │  │ • atrium-live-idb crate │  │ • streaming/fd upload  │
  │ (C/C++/Rust deps +  │  │ • SPEND_PRESS -> wv     │  │   (from navigatord)     │  │   (<= 16 MiB)          │
  │  I5 JIT-off audit)  │  │ • frescod parent_uid    │  │ • atrium-uipack crate   │  │ • nuntius.md amend     │
  │                     │  │ • portcullisd worker uid│  │ • @atrium/{tokens,      │  │                        │
  │                     │  │ • limen.md amend        │  │   controls}.css parity  │  │                        │
  └──────────┬──────────┘  └────────────┬────────────┘  └────────────┬────────────┘  └───────────┬────────────┘
             │                          │                            │                           │
             │                          └──────────────┬─────────────┘                           │
             │                                         ▼                                         │
             │        WAVE 2 (Parallel — after Tracks A & B freeze wire/crate contracts)         │
             │        ┌────────────────────────────────────┐  ┌──────────────────────────────────┴──┐
             │        │ Track D (W1a WebCore + Pack + Gate)│  │ Track E (W1b Ladybird Engine)       │
             │        │ • atrium-webview-core crate        │  │ • org.atrium.webview.engine         │
             │        │ • org.atrium.runtime.webcore (.so) │  │ • ui.pack loader + locked CSP       │
             │        │ • bin/launch (~30 KiB stub)        │  │ • CORS replacement on granted hosts │
             │        │ • atrium-web-pack CLI              │  │ • localStorage/IDB/Cache + media      │
             │        │ • trivial worker + W1a VM gate     │  │ • LIMEN_WEBVIEW_STANDBY + I5 audit    │
             │        └─────────────────┬──────────────────┘  └──────────────────┬──────────────────┘
             │                          └───────────────────┬────────────────────┘
             └──────────────────────────────────────────────┤
                                                            ▼
  WAVE 3 (W1b Real-App Gate & Interpreter Benchmarks — requires W0 + Track D + Track E green)
  ┌──────────────────────────────────────────────────────────────────────────────────────────────────────────┐
  │ Track F: Target Apps & Benchmarks (Excalidraw MIT, StackEdit Apache-2.0, Hoppscotch MIT)                 │
  │ • First: measure cold/warm launch-to-Ready (non-blank UI) + interpreter-only LibJS interaction latency   │
  │ • Run scripts/webview-apps-vm-check.sh (>= 3 runs/arm on native arm64 HVF / amd64 KVM, never TCG)        │
  └─────────────────────────────────────────────────────────┬────────────────────────────────────────────────┘
                                                            ▼
  WAVE 4 (MANDATORY SHIP BLOCKER — W2 Hostile-UI Security, Fuzz & Adversarial Review)
  ┌──────────────────────────────────────────────────────────────────────────────────────────────────────────┐
  │ Track R: Independent Adversarial Reviewer & W2 Security Gate                                             │
  │ • Fuzz limen::webview, atrium-uipack, atrium-webview-core (32k+ cases, 0 crashes) + Miri/Kani            │
  │ • Run scripts/webview-security-vm-check.sh (forged tokens, no-press refusals, CSP/blob/SW/OOM, Fenestra) │
  │ • Audit actual diffs vs W1–W6, AGENTS.md checklist, licence-audit.py, aarch64/x86_64 cross-builds        │
  └──────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Detailed Workstream Breakdown

### Wave 1 — Parallel Tracks (Immediate Start)

#### Track W0 — Pinned Ladybird Third-Party License Audit (Gate Prerequisite for W1b)
- **Goal:** Produce the checked-in license audit of every C, C++, and Rust dependency linked into the pinned Ladybird build (`scripts/navigator-i0-ladybird-build.sh` / `navigator-ladybird/`) — filling the gap noted in review (where `scripts/navigator-i5-worker-audit.sh` verifies JIT-off symbols, not third-party licenses).
- **Owned files:**
  - New audit report: `docs/reviews/ladybird-third-party-licences.md`
  - Audit helper check (if needed): verify `python3 scripts/licence-audit.py` passes on all Rust crates in `navigator-ladybird/` and record hand-verified upstream licenses for every linked C/C++ library (confirming GStreamer/FFmpeg omitted and zero GPL/LGPL/AGPL/CDDL/EPL/proprietary code).
- **Done criteria:**
  1. Complete dependency table with exact pinned commits/versions, SPDX identifiers, and verification commands.
  2. `0` failing / `0` unchecked dependencies under [`../LICENSING-POLICY.md`](../LICENSING-POLICY.md).
  3. Any non-permissive finding is flagged immediately to the Orchestrator before Track E builds W1b artifacts.

#### Track A — W1a Broker, Press Attestation & Per-`(persona, app)` Worker UID Plumbing
- **Goal:** Implement the Limen `web-view` role, `REQUEST_WEBVIEW` private fetch socketpair, `SPEND_PRESS` extension, `frescod` embed activation token `parent_window`/`parent_uid` support for `web-view` slots, and generic per-`(persona, app)` worker UID allocation in `portcullisd` — without weakening `limen/src/fdpass.rs`.
- **Owned files:**
  - New module: `limen/src/webview.rs` (`ToChild::{Mount, SetAppearance, ProvideBlob, RpcReply, Event, MenuPicked, Find, SetZoom}`, `ToParent::{Ready, Title, RpcCall, OpenLink, SetMenu, Embeds, UnhandledKey}`; strict pre-allocation length/count/UTF-8/control-char validators; unit + Miri/Kani harnesses).
  - [`limen/src/catalogue.rs`](../../limen/src/catalogue.rs), [`limen/src/proto.rs`](../../limen/src/proto.rs), [`limen/src/daemon.rs`](../../limen/src/daemon.rs), [`limen/src/client.rs`](../../limen/src/client.rs), [`limen/src/launch.rs`](../../limen/src/launch.rs), [`limen/src/lib.rs`](../../limen/src/lib.rs):
    - Register fixed role `web-view` (`org.atrium.webview.engine`, `takes_fd: true`, `returns_fd: false`, 15 sibling-embed cap matching per-parent 16-embed cap).
    - Add `REQUEST_WEBVIEW` (creating private fetch socketpair passed on worker fd 1, mirroring `REQUEST_ISLAND`).
    - Extend `SPEND_PRESS` (`0x0d`) from `web-island` to `web-view`.
    - Support optional `LIMEN_WEBVIEW_STANDBY` standby pool hook (mirroring `LIMEN_ISLAND_STANDBY`).
    - **Do NOT touch [`limen/src/fdpass.rs`](../../limen/src/fdpass.rs).**
  - [`frescod/src/activation.rs`](../../frescod/src/activation.rs), [`frescod/src/presentation.rs`](../../frescod/src/presentation.rs): ensure `web-view` slots populate `parent_window`/`parent_uid` on minted input activation tokens (identical to `web-island`, Navigator I6.4) and honor `slot::op::SPEND_PRESS`.
  - [`portcullis/portcullisd/src/main.rs`](../../portcullis/portcullisd/src/main.rs): generic per-`(persona, app)` worker UID allocation for fixed embed workers (distinct from parent Core UID, never sharing one UID across different apps; zero app-specific logic).
  - Companion spec amendments: [`../spec/limen.md`](../spec/limen.md) and [`../spec/app-composition.md`](../spec/app-composition.md).
- **Done criteria:**
  1. `limen`, `frescod`, and `portcullisd` host test suites pass (`0` failed), including negative tests (directory fd refused by unchanged `fdpass.rs`, cross-embed `SPEND_PRESS` refused with `NOT_YOURS`, unpressed `SPEND_PRESS` refused with `NO_PRESS`, distinct worker UIDs for two apps under the same persona).
  2. `limen::webview` codec passes Miri + Kani bounds checks.
  3. `licence-audit.py` clean; `aarch64-unknown-freebsd` and `x86_64-unknown-freebsd` release cross-builds pass.

#### Track B — W1a Shared Storage (`atrium-live-idb`), `ui.pack` Archive (`atrium-uipack`), and Atrium CSS Stylesheets
- **Goal:** Extract `navigatord`'s private `live_idb` into a reusable crate, build the hardened deterministic `ui.pack` regular-file archive crate, and generate/parity-test `@atrium/tokens.css` and `@atrium/controls.css`.
- **Owned files:**
  - New crate `atrium-live-idb/` (MIT/Apache-2.0): extracted from [`navigatord/src/live_idb.rs`](../../navigatord/src/live_idb.rs) (IndexedDB + Cache API log-and-fold, bounded per-store quota, crash recovery) + re-wire [`navigatord/src/main.rs`](../../navigatord/src/main.rs) and [`navigatord/src/live_page.rs`](../../navigatord/src/live_page.rs) to depend on `atrium-live-idb`.
  - New crate `atrium-uipack/` (MIT/Apache-2.0): deterministic indexed regular-file archive format (`ui.pack`, magic + version + sorted normalized path table + SHA-256 content hashes + bounded entry/path/file caps, zero symlinks, zero `..`/leading `/`, `O(1)` lookup on a read-only `S_IFREG` fd) + unit, corrupt/truncated/overflow adversarial tests, and Miri/Kani harnesses.
  - [`pergola/tests/atrium_token_parity.rs`](../../pergola/tests/atrium_token_parity.rs) + CSS generator module (e.g., in `atrium-uipack` or `atrium-webview-css` crate): emits `@atrium/tokens.css` (Light/Dark/High-Contrast/Accent/Text-Scale custom properties from [`pergola/src/theme/tokens.rs`](../../pergola/src/theme/tokens.rs)) and `@atrium/controls.css` (`button`, `input`, `textarea`, `select`, scrollbars, keyboard-only `:focus-visible` rings), locked by automated parity assertions in `atrium_token_parity.rs`.
- **Done criteria:**
  1. All existing `navigatord` tests (including I6.7 IndexedDB & Cache API tests) pass unchanged after extraction to `atrium-live-idb`.
  2. `atrium-uipack` rejects path traversal (`..`, `/abs`, NUL, control chars), duplicate paths, overlapping/OOB offsets, oversized tables, and corrupt headers with `Err` and `0` panics; passes Miri/Kani.
  3. `pergola/tests/atrium_token_parity.rs` passes with `@atrium/tokens.css` and `@atrium/controls.css` parity assertions.
  4. `licence-audit.py` clean; `aarch64-unknown-freebsd` and `x86_64-unknown-freebsd` cross-builds pass.

#### Track C — W1b `nuntius` Generic HTTP Extensions (`PUT`/`DELETE`/`PATCH` & Streaming/FD Uploads)
- **Goal:** Extend [`nuntius`](../../nuntius/src/lib.rs) cleanly with the generic HTTP primitives needed by networked web apps (such as Hoppscotch) without introducing WebSockets or weakening SSRF/address rules.
- **Owned files:**
  - [`nuntius/src/lib.rs`](../../nuntius/src/lib.rs), [`nuntius/src/wire.rs`](../../nuntius/src/wire.rs), [`nuntius/src/client.rs`](../../nuntius/src/client.rs), [`nuntius/src/server.rs`](../../nuntius/src/server.rs):
    - Add `Method::Put`, `Method::Delete`, `Method::Patch` (never retried, never redirected across method-changing 307/308 surprises).
    - Add bounded streaming / sealed-fd request body upload (`MAX_UPLOAD_BYTES = 16 MiB`, never buffering unbounded uploads in RAM; keeping `BODY_MAX = 32 KiB` for inline bodies).
    - Preserve strict address pinning (no loopback/private LAN unless granted), `net-fetch-sites` filtering (absent = unrestricted public hosts per `portcullis-toml`), and TLS/timeout bounds.
  - Companion spec amendment: [`../spec/nuntius.md`](../spec/nuntius.md).
- **Done criteria:**
  1. Existing `nuntius` host tests and `scripts/nuntius-vm-check.sh` remain green.
  2. New loopback TLS tests verify `PUT`, `DELETE`, `PATCH`, 4 MiB sealed-fd upload, `16 MiB + 1 B` refusal, loopback/LAN refusal, and truncated-body handling (`0` panics).
  3. `licence-audit.py` clean; `aarch64-unknown-freebsd` and `x86_64-unknown-freebsd` cross-builds pass.

---

### Wave 2 — Parallel Tracks (Starts Once Tracks A & B Freeze Contracts)

#### Track D — W1a Shared Core Runtime (`org.atrium.runtime.webcore`), Stub, `atrium-web-pack`, and W1a Plumbing Gate
- **Goal:** Build the reusable Core library, the platform-signed `org.atrium.runtime.webcore` (`libatrium_webcore.so.1`) + ~30 KiB `bin/launch` stub, the `atrium-web-pack` CLI, and prove all W1a plumbing end-to-end in a FreeBSD VM with a trivial fixture worker.
- **Owned files:**
  - New crate `atrium-webview-core/`: implements the fixed §5.2 manifest-gated op table (`storage.*` via `atrium-live-idb` + `localStorage` `<= 5 MiB` snapshot/commit, `files.pickOpen` → `Scrinium` → sealed `ProvideBlob`, `files.pickSave` + chunked `files.saveChunk <= 64 MiB`, `clipboard.read/write` forwarding 16 B embed activation token to `tabulad`, `links.open` via `SPEND_PRESS` → `Monstrator`, `notify.send` → `Praeco`, `print.submit` via `SPEND_PRESS` → `Prelum` `print` sheet, `menu.set` → `forum-bar` `SetAppMenu`, `embed.media_*` sibling slots `<= 15`, live `Event::Appearance` → `SetAppearance`, per-embed `nuntius` + `arca-courier` fetch broker).
  - New Opifex runtime crate `atrium-webcore-runtime/` (`cdylib` exporting `libatrium_webcore.so.1`, `SONAME = libatrium_webcore.so.1`, C-ABI `atrium_webcore_run()` — linked via `scripts/cross-link/rust-lld` per `AGENTS.md`) + tiny stub `atrium-web-launch/` (`bin/launch`).
  - New CLI `atrium-web-pack/`: packs static `dist/` → `ui/ui.pack` (verifying regular files only, failing if `blob:` worker shims are requested unless worker files are emitted as regular entries in `ui.pack`), stages `bin/launch`, generates and validates `atrium.toml` against `portcullis-toml` (`[[shared-runtime]] id = "org.atrium.runtime.webcore", catalog = "atrium", publisher = "platform", abi = "1"`).
  - Trivial fixture worker binary + W1a VM gate script `scripts/webview-plumbing-vm-check.sh` (sources `scripts/lib/gate.sh`).
- **Done criteria:**
  1. `atrium-webview-core`, `atrium-web-pack`, and `atrium-webcore-runtime` host tests pass; `readelf -d libatrium_webcore.so.1` confirms clean `SONAME` and no `_start` / `Scrt1.o` leakage (`scripts/cross-link-vm-check.sh` rule).
  2. `scripts/webview-plumbing-vm-check.sh` passes on FreeBSD VM (`0` failed):
     - `ui.pack` regular-file `SEND_FD` accepted by unchanged `fdpass.rs`,
     - distinct per-`(persona, app)` worker UID verified from kernel,
     - `ECAPMODE` verified on worker,
     - real `tabulad` clipboard token accept on real press & refuse on forged/replayed token,
     - `SPEND_PRESS` accept & refuse (`NO_PRESS`) for `Monstrator`, `Scrinium`, and `Prelum`,
     - `ProvideBlob` (16 MiB) + chunked `files.saveChunk` roundtrip,
     - `localStorage` snapshot + commit persistence across restart,
     - `forum-bar` menu lifting + live `OP_APPEARANCE` Light/Dark switch.
  3. `licence-audit.py` clean; `aarch64` & `x86_64` FreeBSD cross-builds pass.

#### Track E — W1b `org.atrium.webview.engine` (Ladybird Integration)
- **Goal:** Build the fixed Ladybird worker bundle `org.atrium.webview.engine` speaking `limen::webview` + `atrium-uipack` + per-embed `nuntius` fetch socket, enforcing §4.1's locked content policy, and rendering native Fresco scenes via [`navigator-ladybird/painter.rs`](../../navigator-ladybird/painter.rs).
- **Owned files:**
  - `navigator-ladybird/` (new webview host target + bundle packaging script `scripts/webview-engine-bundle.sh`; reuses `painter.rs`, `video.rs`, `PinnedFonts.cpp`, `CheckConfinement.h`, `navigator-media` without regressing Navigator I0–I6 gates):
    - `atrium-bundle://<app-id>/...` synthetic origin served strictly from `ui.pack` regular-file fd (enters Capsicum immediately after receiving `Mount` + `ui_archive_fd` + fetch socket fd 1).
    - Injects `@atrium/tokens.css` & `@atrium/controls.css` and updates `:root` live on `SetAppearance`.
    - Enforces locked §4.1 content policy in engine C++/Rust loader (never relying on JS preload): scripts/WASM/Web Workers strictly from `ui.pack`, refuses remote `<script src>`, `eval`/`new Function`, `blob:`/`data:` Web Workers, Service Workers, remote `<iframe>`, and camera/mic/WebRTC/geolocation/BT/USB/MIDI/Serial/HID; bypasses browser CORS on manifest-granted `net-fetch` hosts (cookieless unless `Arca`-couriered).
    - Wires synchronous `localStorage` (initial snapshot + async `ls_commit`), `IndexedDB` & `Cache API` (to Core's `atrium-live-idb`), Web `Notification` → `notify.send`, `<video>`/`<audio>` → Limen `media-player`, and optional `LIMEN_WEBVIEW_STANDBY` standby pool.
    - Convenience `window.atrium` helper (explicitly non-authoritative).
- **Done criteria:**
  1. All existing Navigator I0–I6 tests and `navigator-ladybird` unit tests remain green.
  2. `scripts/navigator-i5-worker-audit.sh` passes on `org.atrium.webview.engine` (confirming `js_interpreter` + `wasm_interpreter` present and `0` `lib(js|wasm)_jit::` symbols).
  3. Worker boots under Capsicum (`ECAPMODE`), opens `ui.pack`, renders a native Fresco scene (`painter.rs`), and passes basic content-policy refusal checks (remote `<script>`, `eval`, `blob:` worker, Service Worker).

---

### Wave 3 — W1b Target Apps & Interpreter Benchmarks (Starts After W0 + Track D + Track E Green)

#### Track F — W1b Three Permissive Target Apps & Interpreter Performance Gate
- **Goal:** Prove the full W1b stack on **Excalidraw** (MIT), **StackEdit** (Apache-2.0), and **Hoppscotch** (MIT), and **measure interpreter-only `LibJS` start-up and interaction latency first** on native hardware (`arm64` HVF / `amd64` KVM — never TCG).
- **Owned files:**
  - App packager recipes/fixtures (gate-time fetched or vendored only per permissive audit): `scripts/webview-apps-vm-check.sh` (sources `scripts/lib/gate.sh`) + minimal pack configs for Excalidraw, StackEdit, and Hoppscotch.
  - Benchmark & measurement recording in [`../spec/atrium-webview.md`](../spec/atrium-webview.md) (new "W1b as-built & measurements" section) with evidence saved outside git (`~/atrium-vm/evidence/webview-w1b-<date>/`).
- **Execution order inside Track F:**
  1. **First measurement (before locking UX budgets):** Run ≥ 3 runs per arm on native HVF/KVM recording:
     - Cold & warm (`LIMEN_WEBVIEW_STANDBY`) **launch-to-settled-`Ready`** with non-blank rendered-UI pixel/text verification for all three apps.
     - **Interpreter-only `LibJS` interaction latency:** pointer-drag/shape draw-to-frame in **Excalidraw** and search/edit keystroke-to-frame in **StackEdit**.
     - Peak RSS (`<= 512 MiB` ceiling) per app.
     - Report numbers immediately to Orchestrator/Shankar (these empirical numbers also determine whether any future `atrium-dom` discussion is ever warranted under D0 condition 3).
  2. **Full functional gate (`scripts/webview-apps-vm-check.sh`):**
     - **Excalidraw (MIT):** Offline launch (no Service Worker, no `blob:` worker), draw shape, `Scrinium` save (chunked `RpcCall`) + reopen (`ProvideBlob`), `Tabula` copy/paste via embed activation token, live Light/Dark switch.
     - **StackEdit (Apache-2.0):** Offline launch, edit document, persist `IndexedDB` + `localStorage` across full app restart, keyboard search, external link → `SPEND_PRESS` → `Monstrator`, `Prelum` print sheet.
     - **Hoppscotch (MIT):** Networked `GET`/`POST`/`PUT`/`DELETE`/`PATCH` + streaming/SSE + >32 KiB upload against loopback/test API (manifest grant replacing CORS without proxy), `Arca` courier auth (verify token never enters worker memory/logs), `forum-bar` menu lifting, `Praeco` notification.
- **Done criteria:**
  1. `scripts/webview-apps-vm-check.sh` passes 100% on native `arm64` HVF or `amd64` KVM with reconciled check counts.
  2. 3-run median/p95 launch-to-`Ready`, interaction latency, and peak RSS (`<= 512 MiB`) recorded in `docs/spec/atrium-webview.md`.
  3. Zero AGPL or unaudited code committed to the repo or staged into any OS image.

---

### Wave 4 — Mandatory Ship Blocker (W2 Security, Fuzz & Adversarial Review)

#### Track R — Independent Adversarial Reviewer & W2 Security Gate
- **Goal:** Independently audit all Wave 1–3 diffs (reading actual code, never summaries) and pass the W2 hostile-UI security & fuzz gate before the lane is considered shippable (D0 condition 5).
- **Owned files:**
  - Fuzz harnesses & structured corpora: `limen::webview`, `atrium-uipack`, `atrium-webview-core` (RPC, `atrium-live-idb` commits, fetch broker) — ≥ 32,768 deterministic mutation cases each, `0` crashes, `0` panics, `0` OOM, plus Miri + Kani verification.
  - New security gate script `scripts/webview-security-vm-check.sh` (sources `scripts/lib/gate.sh`).
- **Mandatory verification checklist:**
  1. **Gesture & clipboard integrity:** Forged, stale (>1 s), wrong-window, and replayed 16 B clipboard tokens are refused by `tabulad`; unsolicited `links.open`, `files.pick*`, and `print.submit` without a real `web-view` press are refused by `limend` (`NO_PRESS`).
  2. **Confinement & content policy:** `org.atrium.webview.engine` runs under distinct per-`(persona, app)` UID with `ECAPMODE` verified, zero sockets of its own, `fdpass.rs` unchanged; hostile `ui.pack` payloads (path traversal, truncated headers, integer overflows) fail closed; remote `<script src>`, `eval()`, `new Function()`, `blob:`/`data:` Web Workers, Service Workers, remote `<iframe>`, and hardware APIs are all refused.
  3. **Secret isolation & network policy:** `Arca` courier bearer tokens never appear in worker address space or logs; `nuntius` refuses loopback/private LAN and unlisted hosts when `net-fetch-sites` is set.
  4. **Resource containment & recovery:** Triggering `rctl` OOM in the UI worker kills the worker cleanly while Core survives and can recover/relaunch cleanly.
  5. **Fenestra parity:** Capturing a `web-view` app through `fenestra-view` matches local Fresco output bit-for-bit.
  6. **Hygiene:** `python3 scripts/licence-audit.py` reports `0` failing across all touched/new crates; `scripts/navigator-i5-worker-audit.sh` passes; `aarch64-unknown-freebsd` and `x86_64-unknown-freebsd` release cross-builds pass; companion specs (`limen.md`, `nuntius.md`, `app-composition.md`, `HANDOFF.md`) are updated.

---

## 3. Recommended `/teamwork` Roster & Handoff Protocol

| Role | Assigned Track(s) | Parallelism |
|---|---|---|
| **Orchestrator** | Owns wave gating, merge ordering, `docs/HANDOFF.md` updates, Track A/B/C interface freeze sign-off, and escalating W0 audit / W1b benchmark findings to Shankar | Continuous |
| **Worker 1 (`ladybird-audit`)** | Track W0 (pinned Ladybird third-party C/C++/Rust license audit) | Wave 1 (immediate; blocks W1b merge) |
| **Worker 2 (`limen-fresco-role`)** | Track A (Limen `web-view` role, `REQUEST_WEBVIEW`, `SPEND_PRESS`, `frescod` activation, `portcullisd` per-app worker UID, `limen.md`/`app-composition.md` amends) | Wave 1 (immediate) |
| **Worker 3 (`storage-pack-tokens`)** | Track B (`atrium-live-idb`, `atrium-uipack`, `@atrium/{tokens,controls}.css` parity) → rolls into Track D (`org.atrium.runtime.webcore` + `atrium-web-pack` + W1a gate) | Wave 1 → Wave 2 |
| **Worker 4 (`nuntius-ext`)** | Track C (`nuntius` `PUT`/`DELETE`/`PATCH` + streaming/fd uploads + `nuntius.md` amend) → rolls into Track F (W1b 3 target apps & interpreter benchmarks) | Wave 1 → Wave 3 |
| **Worker 5 (`ladybird-engine`)** | Track E (`org.atrium.webview.engine` Ladybird integration + locked CSP/CORS + standby pool + I5 audit) | Wave 2 (starts on Track A/B/C freeze) |
| **Worker 6 (`reviewer-w2`)** | Track R (early review of Wave 1 contracts + Wave 4 W2 hostile-UI security/fuzz gate & full diff audit) | Wave 1 contract review → Wave 4 |

### Milestone Completion Criteria
1. **End of Wave 1:** W0 third-party license audit checked in (`0` failing); Tracks A, B, and C merged to `main` with host tests, Miri/Kani harnesses, `licence-audit.py`, FreeBSD cross-builds, and companion spec amendments (`limen.md`, `app-composition.md`, `nuntius.md`) green.
2. **End of Wave 2 (W1a Milestone):** `org.atrium.runtime.webcore` (`libatrium_webcore.so.1`), `bin/launch`, `atrium-web-pack`, and `scripts/webview-plumbing-vm-check.sh` 100% green on FreeBSD VM; `org.atrium.webview.engine` passing `scripts/navigator-i5-worker-audit.sh` and basic Capsicum/CSP checks.
3. **End of Wave 3 (W1b Milestone):** Excalidraw (MIT), StackEdit (Apache-2.0), and Hoppscotch (MIT) passing `scripts/webview-apps-vm-check.sh` with 3-run native HVF/KVM launch-to-`Ready`, interpreter interaction latency, and peak RSS (`<= 512 MiB`) recorded in `docs/spec/atrium-webview.md`.
4. **End of Wave 4 (W2 Ship Gate):** `scripts/webview-security-vm-check.sh` 100% pass, all fuzzers (32k+ cases, 0 crashes) + Miri/Kani green, Fenestra remote replay bit-exact, `0` open adversarial review findings, and `docs/HANDOFF.md` updated to ready-to-ship.
