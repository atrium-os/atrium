# Peregrinus — Windows & Linux Foreign-App Runtime on Atrium

Status: proposed design specification (2026-12-06); **revision 2 accepted 2026-12-26** (Shankar; §10). Where §10 and an earlier section differ, §10 wins. Section 12 (2026-12-27) supersedes §1's pixel-only UI non-goal for opt-in Windows Fresco scenegraph translation while preserving §10.1 Invariants I1–I6 in full.

Applies to:
- Atrium integration layer (`~/src/bsd/peregrinus/`): `peregrinus-wire`, `peregrinus-manifest`, `peregrinus-input`, `peregrinus-bridge`, `peregrinus-runtime` (`libperegrinus.so.1`), `peregrinus-launch`, `peregrinus-pack`, `peregrinus-wrap`
- Atrium platform specs (`~/src/bsd/docs/spec/`): [portcullis.md](portcullis.md), [opifex.md](opifex.md), [atrium-bundle-format.md](atrium-bundle-format.md), [app-composition.md](app-composition.md), [jail-sysfil.md](jail-sysfil.md), [fresco-surfaces.md](fresco-surfaces.md), [atrium-input.md](atrium-input.md), [tabula.md](tabula.md), [scrinium.md](scrinium.md), [lyra-v1.md](lyra-v1.md), [printing.md](printing.md), [opening-links.md](opening-links.md), [cli-and-headless.md](cli-and-headless.md), [dev-tools.md](dev-tools.md), [hospes.md](hospes.md)
- Upstream translator (`~/src/vaahana`, embedded as a library, **not forked**): `crates/vaahana-x86-user`, `crates/vaahana-x86`, `crates/vaahana-x86-sys`, `crates/vaahana-codegen-arm64`, `crates/vaahana-core`, `crates/vaahana-shim`, `crates/vaahana-emit`, `crates/vaahana-virt`, `crates/vaahana-audio`, `crates/vaahana-sandbox`, `crates/vaahana-usb` (`--no-default-features`)

---

## 1. Purpose, Non-Goals, and Repository Boundary

Atrium prefers native Rust applications built on Pergola, Fresco scenegraphs, and Aqueduct IPC. As a pragmatic stopgap for users who depend on existing **Windows** (PE32+) and **Linux** (ELF) CLI and GUI software, **Peregrinus** (`org.atrium.runtime.peregrinus`) runs foreign binaries inside signed `.insula` bundles as first-class jailed Atrium apps—without adding Linux/Windows ABIs to the FreeBSD kernel and without breaking Portcullis's capability and sandbox guarantees.

### Repository & Ownership Boundary: Peregrinus vs. Vaahana

- **Vaahana (`~/src/vaahana`) remains the upstream cross-platform translator embedded as a library (NOT forked).** FreeBSD host support (`rt/sys.rs`, `rt/signal.rs`, `rt/prof.rs`, `rt/win/host.rs`, `rt/syscall_freebsd.rs`, `SHM_ANON` W^X cache, in-tree `vaahana-emit`/`vaahana-codegen-arm64`) lives cleanly upstream in `vaahana`.
- **Peregrinus (`~/src/bsd/peregrinus/`) is the Atrium integration layer.** It owns the Atrium-specific wire framing (`peregrinus-wire`), strict bundle execution descriptor (`peregrinus-manifest` for `peregrinus.toml`), HID/HiDPI/Tabula activation mediation (`peregrinus-input`), Fresco/Tabula/Lyra/Scrinium/Monstrator service bridge (`peregrinus-bridge`), shared runtime `cdylib` (`peregrinus-runtime` -> `libperegrinus.so.1`), native stub launcher (`peregrinus-launch`), `.insula`/Opifex packager (`peregrinus-pack`), and sandboxed user-download wrapper (`peregrinus-wrap`).

### Feasibility Conclusion

Yes, this is feasible—and **Windows PE32+ apps are the cleanest Day-1 target**:
1. Vaahana's Windows user-mode runtime (`vaahana-x86-user/src/rt/win/*`, 36 MIT files, zero Wine) has **zero raw Linux syscall dependencies**: it requires only guest virtual memory reservation (`VirtualAlloc`), fault-safe guest copies (`copy_{from,to}_guest`), SEH/C++ exception unwinding via signal redirect, pthreads/`_umtx_op`, `FEN1` window/pixel events (`rt/win/fenestra.rs`), and PCM audio (`VAAHANA_AUDIO_SOCK`).
2. Atrium's `FEN1` wireframe and pixel model matches Fresco's explicit-texture path (**Path A** via `fresco-client`), requiring **zero `frescod` server changes** for Day-1 rasterization.
3. FreeBSD 16's `kern.elf64.allow_wx=0` (`MAP_WXORX`) permits W^X JITs via dual-mapped `shm_open(SHM_ANON)` (`PROT_READ|PROT_EXEC` + `PROT_READ|PROT_WRITE`, closing the fd immediately).

### Explicit Non-Goals

- **No FreeBSD kernel Linuxulator / `linuxkpi` / `COMPAT_FREEBSD32` / Wine / XWayland:** `sys/conf/std.atrium` intentionally strips `linux`, `linuxkpi`, `COMPAT_FREEBSD32`, `SYSV*`, `evdev/uinput` ([kernel-hardening.md](kernel-hardening.md), [2026-11-07-linux-compat-scoping.md](../reviews/2026-11-07-linux-compat-scoping.md)). All foreign syscall/API emulation stays inside the untrusted app jail.
- **No Pergola translation of foreign UIs:** Foreign apps keep their own rasterized pixel buffers framed by Atrium window chrome/bar/dock rules; we do not attempt Win32-to-Pergola or GTK/Qt-to-Pergola widget synthesis.
- **No Solum:** Solum was dropped (2026-12-01). Revisited 2026-12-20: `vmm.ko` is loadable again (kernel-hardening.md §2) so Vaahana's `vaahana user` micro-VM lane can run full Linux GUI apps (Electron, e.g. Claude desktop) that exceed the process emulator; only jails in jaild's `[vmm]` policy get `allow.vmm`, never `allow.vmm_ppt`.
- **No GPL/LGPL/OFL runtime components:** Zero Wine, zero LGPL Qt/GTK bundles shipped in the Atrium runtime, zero OFL/non-permissive fonts embedded in binaries (`vaahana-x86-user/fonts/` must be stripped/disabled—see §5.3 and [LICENSING-POLICY.md](../LICENSING-POLICY.md)).

### Relationship to Hospes

| Mechanism | Target | Isolation & Scope | Role |
| :--- | :--- | :--- | :--- |
| **Hospes** ([hospes.md](hospes.md)) | Native-ISA single ELF `ET_DYN` shared libraries | `#![no_std]` in-process sandbox + `hospes_trap.ko` syscall guard; no `PT_INTERP`, `fork`, `execve`, sockets, GUI | Embedded foreign *codecs/parsers* inside native Atrium apps |
| **Peregrinus** (this spec) | Complete Windows PE32+ and Linux ELF CLI & GUI programs | Full Portcullis jail + `jail-sysfil` (`mode = 2`) + vnet + overlay Tessera volume + `peregrinus-bridge` (or `[[workers]]` two-process split) | Complete third-party *applications & CLI tools* |

---

## 2. Host × Guest Architecture Matrix

Atrium targets both `aarch64` (primary) and `x86_64` (`amd64`, port in progress). Guest workloads are primarily `x86_64` (Windows PE32+ and Linux `x86_64` ELF), with optional `aarch64` ELF/PE64.

| Host (`Atrium / FreeBSD 16`) | Guest (`Foreign Binary`) | Execution Engine | Primary Notes |
| :--- | :--- | :--- | :--- |
| **`aarch64`** | **Windows x86-64 (PE32+)** | `vaahana-x86-user` (`vaahana-codegen-arm64`) + `rt/win/*` | **P0 Day-1 target.** Dynamic binary translation x86-64 -> arm64; Win32/GDI/User32 handled natively in Rust runtime. |
| **`aarch64`** | **Linux x86-64 (ELF)** | `vaahana-x86-user` (`vaahana-codegen-arm64`) + `rt/syscall_freebsd.rs` + `wayland_shim` | **P1 target.** Dynamic binary translation + in-process Linux-to-FreeBSD/Atrium syscall translator; GUI via Wayland -> `FEN1`. |
| **`aarch64`** | **Linux arm64 (ELF)** | Future `rt/arm64-linux` (`svc 0` `SIGSYS`/trap rewrite -> `rt/syscall_freebsd.rs`) | Low priority; requires replacing Linux `svc 0` (e.g. `SYS_PROCCTL`/trap or static `svc` binary rewrite) with Atrium syscalls. |
| **`amd64`** | **Windows x86-64 (PE32+)** | **Same-ISA host PE loader + SEH/`GS:` TEB shim + `rt/win/*`** | **P0/P1 parity target.** No cross-ISA JIT needed; trap `syscall`/exceptions, maintain guest `GS:` TEB via `amd64_set_gsbase` (`sysarch`), reuse `rt/win/*` unchanged. |
| **`amd64`** | **Linux x86-64 (ELF)** | Native execution; raw `syscall` instructions trap to the runtime through the Hospes K1 `procctl` hook (§10.4) -> `rt/syscall_freebsd.rs` | Revision 2: no instruction rewriting. Only for programs that pass; Linux apps in general use the VM lane (§10.2). |
| `amd64` / `aarch64` | 32-bit x86 (`PE32` / `i386` ELF) | Deferred (`WOW64`-style thunk or deferred) | Not in V0–V3; `COMPAT_FREEBSD32` remains disabled in the kernel. |

> **Key boundary:** Unlike macOS/Linux, `vaahana-x86-user` currently compiles only for `aarch64` hosts because `vaahana-x86` links `vaahana-codegen-arm64`. Porting the runtime cleanly means factoring `rt/win/*` and `rt/syscall*` behind a `GuestMemory + HostContext` trait so `arm64` JIT (`vaahana-codegen-arm64`) and `amd64` direct/rewrite execution share identical Win32, Linux, `FEN1`, and Fresco logic.

---

## 3. Custom App Rasterization & Input Flow in Fresco

Foreign GUI apps produce pixels (Win32 GDI `BitBlt`/DIB sections, Direct2D/software framebuffers, Linux `wl_shm` buffers), not Fresco `SceneNode` trees. Peregrinus bridges them cleanly inside the app's jail via **`peregrinus-bridge`** compiled into `libperegrinus.so.1` (and optionally split across a `[[workers]]` two-process boundary—see §7.5).

```
+-------------------------------------------------------------------+
|  App Jail (Portcullis uid, Tessera overlay, jail-sysfil mode=2)   |
|                                                                   |
|  +-----------------------+      in-process       +-------------+  |
|  | Foreign App + Vaahana | <--- FEN1 wire -----> | peregrinus- |  |
|  |  - rt/win/fenestra.rs |   (in-mem channel     |   bridge    |  |
|  |  - wayland_shim.rs    |    or socketpair)     |             |  |
|  +-----------------------+                       +------+------+  |
|   (or zero-cap [[workers]] child via socketpair — §7.5) |         |
+---------------------------------------------------------|---------+
                                                          | Aqueduct (fdpass + caps)
          +-----------------------+-----------------------+----------------------+
          v                       v                       v                      v
      frescod                  Tabula                  Lyra                 Scrinium
 (Slot + Window +          (Clipboard w/          (Audio stream        (File open/save
  HID / Resize)           activation token)       per persona)          via Portals)
```

Note: In the baseline single-process profile, `rt/win/fenestra.rs` (or `wayland_shim.rs`) and `peregrinus-bridge` live in the same sandboxed Portcullis jail (paired via in-memory channel or `socketpair` / `VAAHANA_FENESTRA_SOCK` compatibility mode) and talk to **`frescod` over the standard sandboxed Fresco socket**, preserving Fresco as the sole compositor. For high-isolation deployments, the `[[workers]]` option (§7.5) isolates the Vaahana translator in a zero-capability worker child across a `socketpair`.

### 3.1 Pixel Surface Flow: Path A (Day-1) vs Path B (`OP_VIDEO_LAYER_*`)

We evaluated the two existing pixel-ingest mechanisms in `frescod` ([fresco-surfaces.md](fresco-surfaces.md)):

| Criterion | **Path A: Explicit Texture Slot** (`OP_SLOT_SET` + `OP_SLOT_UPDATE_REGION`) | **Path B: Video Layer** (`OP_VIDEO_LAYER_*`) |
| :--- | :--- | :--- |
| **Backends supported** | **`Backend::Compute` AND `Backend::Gpu`** (plus remote Fenestra) | **`Backend::Compute` ONLY** (`takes_pixels()`; rejected/unavailable on GPU path) |
| **Damage / dirty rects** | **Yes** (`slot_update_region` `0x0022` + `window_present_with_damage` `0x0506`) | **No** (full-frame upload & resample every frame) |
| **Alpha / shaped popups** | **Yes** (`TextureFormat::Rgba8UnormSrgb`, supports ARGB splash/tooltips) | **No** (opaque `0xff00_0000` hardcoded in `frescod`) |
| **Per-client limit** | `MAX_TEXTURE_BYTES = 96 MiB` (`16 MiB` per `upload_blob` chunk) | `64 MiB` cap, max `2` layers/window, `4` layers/client |
| **Zero-copy IPC** | Copy via `upload_blob` (`<= 16 MiB`) Day-1; extensible with `OP_SLOT_SET_SHM` | Zero-copy sealed `memfd_create` (`F_SEAL_SHRINK\|GROW\|SEAL`) |

**Decision:**
- **Day-1 (V0–V2) uses Path A (`fresco-client` explicit texture slots + `OP_SLOT_SET` + `OP_SLOT_UPDATE_REGION` + `ATRIUM_CORE_TEXTURE` `0x1001` scene node + `window_present_with_damage`)**:
  - Works identically on both `Compute` and `Gpu` backends with **zero `frescod` changes**.
  - On `window_create` (`0x0500`), the bridge sets `WindowHints` and honors `scale_milli` from the reply (translating Win32 `GetDpiForWindow` / Wayland `wl_output::scale` and mapping between logical points and physical pixels via `Connection::in_device_px`).
  - Window resize triggers `EV_WINDOW_RESIZED` (`0x0580`), updating the backing slot texture atomically with the next `FEN1` frame (`SHM_SURFACE` / `BLOB` -> BGRA-to-RGBA swizzle if needed, upload, `window_present_with_damage`).
  - Large initial/full frames `> 16 MiB` (`aqueduct::envelope::MAX_PAYLOAD`, e.g., 4K 32-bit `3840×2160×4 = 33.17 MiB`) MUST be **tiled into `<= 16 MiB` horizontal bands** via `upload_blob` + `slot_update_region` before calling `window_present_with_damage` (already validated pattern in `frescod`).
  - Multi-window & popup support: Win32 owned popups/menus and Wayland `xdg_popup` map to either secondary `window_create` windows (for top-level dialogs) or Fresco `OP_POPUP_CREATE` (`0x0507`) / `OP_POPUP_PLACE` (`0x0508`) anchored popups (`EV_POPUP_PLACED` `0x058b`, `EV_POPUP_DISMISSED` `0x058c`), each with its own texture slot inside the `96 MiB` per-client budget.
- **Phase 2 performance optimization (`OP_SLOT_SET_SHM` / `OP_SLOT_DAMAGE_SHM`)**:
  - Once GPU drivers are active or high-FPS games/video run under Peregrinus, add a sealed-`memfd` slot backing op (`OP_SLOT_SET_SHM`, `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, double/triple-buffered with `EV_SLOT_RELEASED`) modeled on `fresco_sink.rs`'s `ptr::read_volatile` copy pattern, usable on **both** `Compute` and `Gpu` texture slots without breaking Path A semantics or `MAX_TEXTURE_BYTES` accounting.
  - As built, the frames after the first for a slot bound with the same size and format replace its texels with no hash and no blob ([ludus.md](ludus.md) §9.32).

### 3.2 Window Chrome & Visual Language Alignment

- Native Atrium apps use `atrium-chrome` ([atrium-visual-language.md](../design/atrium-visual-language.md) §17). Foreign raster apps cannot draw Pergola chrome inside their client pixels cleanly, so:
  - **`frescod` / `forum-wm` draws server-side Atrium titlebars, close/minimize/maximize affordances, and focus rings** around foreign app surfaces (`WindowHints` non-CSD default; server-side decoration bit), keeping visual integration consistent with Forum without trusting the foreign pixel buffer for window controls.
  - Apps that draw custom client-side frames (rare stopgap cases) opt in via `peregrinus.toml` `[display] client_decorations = true`.
  - Window title updates, icon uploads (`FEN1` `SET_ICON`), cursor shapes (`FEN1` `SET_CURSOR`), and urgency/notification badges route cleanly through `frescod` / `Praeco` without leaking raw window handles across apps.

### 3.3 Input, HID Translation, Pointer Lock & Tabula Clipboard

Fresco does not expose X11 keysyms, evdev codes, or implicit server key-repeat translation to UTF-8 characters ([atrium-input.md](atrium-input.md)):

1. **Keyboard (`EV_INPUT_KEY = 0x0700`):**
   - Fresco delivers `hid_usage: u16` (USB HID Usage Page `0x07`), `pressed: bool`, `modifiers`, `repeat: bool`, and `activation: [u8; 16]`.
   - `peregrinus-input` maintains the single authoritative table:
     - `HID Page 0x07 -> Windows Virtual-Key (VK_*) + AT Set-1 scancode + ToUnicode UTF-16` (for `WM_KEYDOWN` / `WM_CHAR` in `rt/win/user32`), and
     - `HID Page 0x07 -> Linux evdev keycode` (offset `evdev + 8` for Wayland `wl_keyboard::key` + libxkbcommon keymap table in `wayland_shim`).
   - Current keymap layout is read from `Curia` (`input.keyboard.layout` read-only setting, or default US ANSI when ungranted).
2. **Pointer (`0x0701..0x0704`), Relative Capture, and Gamepad (`0x0706..0x070b`):**
   - Logical points (`f32`) are converted to physical client coordinates using `Connection::in_device_px` and current `scale_milli` before dispatching `WM_MOUSEMOVE` / `wl_pointer::motion`.
   - **`input.pointer_lock`**: Portcullis already declares `input.pointer_lock` in `portcullis-toml`; once `frescod` implements the `POINTER_LOCK` protocol op noted as pending in [atrium-input.md](atrium-input.md), `FEN1` `SET_POINTER_LOCK` maps directly to it rather than host-warping cursors.
   - **Gamepads**: Fresco already implements `OP_PAD_CLAIM` (`0x070b`) and `EV_GAMEPAD_*` (`0x0706..0x070a`), which `peregrinus-bridge` maps directly to Vaahana's `xinput` / `dinput` / Linux `evdev` game controller state—no host `hidapi` or raw `/dev/uhid*` access is ever granted (`vaahana-usb` is built with `--no-default-features`).
3. **Clipboard (`Tabula` + `activation` tokens):**
   - Per [tabula.md](tabula.md), `/atrium/sockets/clipboard/clipboard.sock` (`CLASS_CLIPBOARD = 2`) requires spending a fresh (`<= 1 s`) focused `activation: [u8; 16]` token from a copy-eligible or paste-eligible gesture (`Ctrl+C`/`Ctrl+V`/`Ctrl+X`/`Insert` or pointer press for edit menu paste).
   - **Rule:** `peregrinus-input`'s `ActivationLedger` caches the latest eligible `activation` token and timestamp from `EV_INPUT_KEY` / `EV_INPUT_POINTER_BUTTON` **outside** the guest's linear memory. When the guest invokes `SetClipboardData`/`GetClipboardData` or `wl_data_device`, `peregrinus-bridge` spends that host-held token ONLY if `age <= 1s` and the window holds focus (consuming it once); unsolicited background clipboard reads/writes by a foreign binary are denied (`EmptyClipboard` / zero bytes) and never forge `Tabula` requests.
   - Plain UTF-8 text and PNG/BMP image paste (`CF_UNICODETEXT` / `CF_DIB` <-> Tabula MIME `text/plain;charset=utf-8`, `image/png`) are supported; rich custom clipboard formats stay private inside the app process unless explicitly typed.

---

## 4. Atrium Capability Mediation & CLI Execution Model

Foreign apps run inside standard Portcullis jails (`portcullisd/src/launch.rs`) with **zero special escapes in `portcullisd`**. Every external resource is gated by the bundle's signed `atrium.toml` `[capabilities]` section:

### 4.1 Capability Mapping Table

| Foreign App Need | Atrium Service / Mechanism | `atrium.toml` Requirement | Mediation Behavior |
| :--- | :--- | :--- | :--- |
| **App install & own writable config/saves** | Tessera per-(person, persona, app) overlay unionfs (`0700` to `app_uid`) | Implicit `storage` quota (`256 MiB` default, declared in `atrium.toml`) | Mapped to guest `C:\Users\atrium\AppData` / Windows registry hive file, or Linux `$HOME` / `/var`. Read-only app payload at bundle mount; writes land only in persona-scoped encrypted overlay. |
| **Opening / saving user files** | `Scrinium` portal picker + `atrium-fdpass` ([scrinium.md](scrinium.md), [opening-files.md](opening-files.md)) | `files.portal = true` (no arbitrary filesystem paths) | Win32 `GetOpenFileNameW`/`GetSaveFileNameW` (`IFileDialog`) and Linux `xdg-desktop-portal` / `vaahana-agent` file-picker interceptors call Scrinium; only selected FDs are exposed via virtual `Z:\chosen\...` or `/run/portal/<id>/...` inside guest memory. |
| **Drag-and-drop / "Open With"** | `Monstrator` launch payload ([opening-files.md](opening-files.md)) | `files.handlers = [...]` | Only the dropped/passed file FD is staged in the jail's handoff descriptor. |
| **Audio output / capture** | `Lyra` ([lyra-v1.md](lyra-v1.md)) | `audio.playback = true`, `audio.capture = true` | `vaahana-audio` (`VAAHANA_AUDIO_SOCK`) bridges through `peregrinus-bridge` to `Lyra` client stream instead of `/dev/dsp`; silence/no-device returned when denied. |
| **Networking (TCP/UDP/DNS)** | App-specific `vnet` + `pf` (`portcullisd`) | `network.hosts = [...]` or `network.internet = true` | `rt/win/winsock` and `rt/syscall_freebsd.rs` socket calls execute inside the jail's own `vnet`; when `network` is omitted, the jail has no outbound vnet interface and Winsock/Linux sockets fail cleanly with `WSAENETDOWN`/`ENETUNREACH`. |
| **Printing** | `Prelum` ([printing.md](printing.md)) | `printing = true` | Virtual GDI/PostScript/PDF print driver emits a raster/PDF spool to `Prelum` (via `frescod` print dialog/portal), never raw USB/CUPS. |
| **Opening web links** | `Monstrator` ([opening-links.md](opening-links.md)) | `links.open = true` | `ShellExecuteW("https://...")` / `xdg-open` forwards validated `http:`/`https:` URLs (no control chars) to `Monstrator` rather than spawning a browser inside the jail. |
| **3D GPU (`Vulkan` / `D3D11`)** | `vaahana.gpu` / `frescod` `CLASS_GPU` (`aqueduct_gpu.rs`) | Future `gpu.compute = true` | **Out of scope for Day-1 (V0–V2)**: D3D/Vulkan stubs remain disabled (`~/src/vaahana/docs/windows-user.md`); 2D GDI / software raster covers V0–V2 cleanly. Phase 3 evaluates gated `CLASS_GPU` allowlist forwarding. |
| **Raw USB / Camera / Bluetooth / System Secrets** | Denied by default | Never granted to foreign stopgap apps without explicit spec update | `Arca` secrets are never readable; `vaahana-usb` built with `--no-default-features` (no raw USB / `hidapi`); `/dev` stays tightly restricted by `devfs` ruleset. |

### 4.2 CLI Execution Model

Foreign CLI programs (e.g., Windows console build/conversion tools or Linux CLI utilities) work via two existing Atrium mechanisms without changing `portcullisd`:
1. **Interactive / workspace invocation (Day-1, [cli-and-headless.md](cli-and-headless.md), [dev-tools.md](dev-tools.md)):**
   - Inside a terminal workspace jail (`ExecInJail`), stdin/stdout/stderr already connect to the caller's PTY (`PtyData`/pipes) and declared working directory paths are bound via Portcullis workspace grants.
   - `peregrinus-bridge` operates in headless CLI mode (`mode = "cli"` or when `display` capability is absent): skips `frescod` connection completely, disables Win32 `USER32`/`GDI32` window creation (headless console `AllocConsole` attaches to host stdio/PTY, translating ANSI/VT sequences via Win32 Console Host in `vaahana-x86-user`), and exits with the guest's exit code.
2. **Exported command binaries (Long-term, [dev-tools.md](dev-tools.md) § `kind = "command"`):**
   - Once Opifex `kind = "command"` bundles land, a foreign CLI app exposes a standard `peregrinus-launch` wrapper executable in `bin/<tool>` dynamically linked against `libperegrinus.so.1` to run `guest/<tool>.exe` (or `guest/rootfs.tar`), indistinguishable from a native command.

---

## 5. Opifex `.insula` Bundle Format, Shared Runtime & Packaging

### 5.1 Shared Runtime Package: `org.atrium.runtime.peregrinus`

Per `portcullis/opifex-catalog/src/runtime.rs` and `opifex/src/runtime.rs`:
- A `kind = "runtime"` Opifex package **only** exports `ET_DYN` shared libraries matching `lib<stem>.so[.<digits>] == DT_SONAME`, bounded at `<= 32 MiB` per `.so` and `<= 128 MiB` per archive.
- We define **`org.atrium.runtime.peregrinus`** (versioned, e.g. `abi = 1`) shipping:
  - `libperegrinus.so.1`: C-ABI entry point (`peregrinus_run_bundle(const char *toml_path, int argc, char **argv) -> int`) built from `peregrinus-runtime`, bundling the upstream `vaahana-x86-user` / `vaahana-codegen-arm64` translator library + `peregrinus-wire` + `peregrinus-manifest` + `peregrinus-input` + `peregrinus-bridge` + `vaahana-audio` Lyra client (`vaahana-usb` compiled with `--no-default-features`).
  - Estimated single `.so` size: ~`6–12 MiB` stripped `aarch64-unknown-freebsd` release binary—well below the `32 MiB` per-lib cap.
- Each foreign app `.insula` declares `[[shared-runtime]]` pointing to `org.atrium.runtime.peregrinus`, so Opifex hard-links `libperegrinus.so.1` into the app's read-only `/usr/lib/` (deduplicated once on disk across all installed foreign apps, and updated cleanly via existing Opifex runtime updates).

### 5.2 Foreign App `.insula` Layout, `peregrinus.toml`, `peregrinus-launch` & `peregrinus-pack`

Each app bundle contains:
```text
<app-bundle>/
  atrium.toml              # Signed Portcullis manifest + [[shared-runtime]] -> org.atrium.runtime.peregrinus
  peregrinus.toml          # Guest execution descriptor (validated by peregrinus-manifest!)
  bin/<app-id>             # Tiny (~30 KB) native FreeBSD peregrinus-launch stub ELF calling
                           #   peregrinus_run_bundle("/peregrinus.toml", argc, argv) via libperegrinus.so.1
  guest/                   # Guest payload (e.g. app.exe + DLLs, or packed guest/rootfs.tar)
```

- **`peregrinus-launch`**: Minimal native FreeBSD ELF (`bin/launch` / `bin/<app-id>`) dynamically linked against `/usr/lib/libperegrinus.so.1` (`DT_NEEDED = "libperegrinus.so.1"`), whose sole job is passing `"/peregrinus.toml"`, `argc`, and `argv` into `peregrinus_run_bundle(...)` and returning its exit status.
- **`peregrinus-pack`**: Developer/packager CLI producing both:
  1. the `kind = "runtime"` Opifex package directory/manifest for `org.atrium.runtime.peregrinus` (`libperegrinus.so.1`), and
  2. signed or stageable `.insula` app bundles containing `atrium.toml`, validated `peregrinus.toml`, `bin/launch` (`peregrinus-launch`), and `guest/` (`app.exe` or `guest/rootfs.tar`).
- **`peregrinus-wrap`**: End-user CLI for wrapping downloaded `.exe`/`.zip`/`setup.exe` artifacts inside a disposable networkless Portcullis jail (see §7.4).

`peregrinus.toml` schema (enforced by `peregrinus-manifest` with `serde::Deserialize` + `deny_unknown_fields`, strict relative-path validation—no `..`, no `.`, no leading `/`, no NUL, bounded string lengths):
- `schema = 1`
- `target = "windows-x86_64" | "linux-x86_64"`
- `mode = "gui" | "cli"`
- `entrypoint = "guest/bin/foo.exe"` (or relative path inside `guest/rootfs.tar`)
- `args = [...]` (optional bounded fixed flags prepended before passed CLI args / `%f` handoff)
- `guest_image = "guest/rootfs.tar"` (optional packed read-only container image, see §5.3)
- `[limits]`: `guest_mem_mib` (default `512`, capped by ceiling and jail memory limit), `jit_cache_mib` (default `64`), `max_threads` (default `64`), `max_processes` (default `1` for Windows single-process Day-1, up to `16` for multi-thread/sub-emulator)
- `[display]`: `logical_width`, `logical_height`, `client_decorations = false`, `hidpi_aware = true`

### 5.3 Linux Payload Container (`guest/rootfs.tar`) & Font Licensing

As verified in `portcullis/opifex/src/runtime.rs` (`elf_files()`): during `.insula` installation, Opifex scans **every** `\x7fELF` file inside the bundle tree and verifies that all its `DT_NEEDED` libraries exist either in the bundle, in `[[shared-runtime]]`, or in Atrium's FreeBSD base libraries—failing install if a library is missing!
- **Windows PE32+ bundles:** Unaffected (`.exe` / `.dll` start with `MZ`, not `\x7fELF`). Only `bin/<app-id>` (`peregrinus-launch`) is ELF and depends solely on `libperegrinus.so.1` + FreeBSD base libs.
- **Linux ELF bundles (`guest/rootfs.tar`):** Loose Linux ELFs under `guest/` carry Linux `DT_NEEDED` such as `libc.so.6` / `ld-linux-x86-64.so.2` which **do not exist** on FreeBSD and would fail installation. Therefore, Peregrinus **always packs Linux guest trees inside `guest/rootfs.tar`**, mounted/unpacked in memory or into the jail's private writable overlay at startup—requiring **zero Opifex ELF inspection relaxation** (`opifex/src/runtime.rs` remains strict for every bundle) and avoiding hundreds of tiny files per bundle.
- **Zero GPL/LGPL/OFL font embedding:** `vaahana-x86-user/fonts/` embeds OFL-1.1 Liberation TTFs, which do not meet Atrium's permissive-only licensing bar ([LICENSING-POLICY.md](../LICENSING-POLICY.md)). Inside `org.atrium.runtime.peregrinus`, embedded Liberation/OFL fonts are **stripped/disabled** at build time (`scripts/licence-audit.py` clean), and GDI/font fallback resolves against **Atrium's existing read-only `/usr/share/fonts` directory** inside the jail (plus permissive-only fallback metrics if needed).

---

## 6. FreeBSD 16 Host Porting Spec (`vaahana`)

Upstream porting of `vaahana-x86-user` from `aarch64-unknown-linux` to `aarch64-unknown-freebsd` breaks down cleanly into **7 localized areas**:

| # | Crate & File(s) | Current Linux Behavior | Required FreeBSD 16 Change |
| :--- | :--- | :--- | :--- |
| **1** | `vaahana-x86-user/src/rt/sys.rs` | Raw Linux `aarch64` `svc 0` syscalls, `memfd_create`, `MAP_FIXED_NOREPLACE`, `MAP_NORESERVE`, `process_vm_{readv,writev}`, `/proc/self/{maps,auxv,cmdline}` | Gate `mod linux` vs `mod freebsd` using `libc` FFI: `shm_open(SHM_ANON, O_RDWR\|O_CREAT, 0)`, `MAP_FIXED \| MAP_EXCL`, drop `MAP_NORESERVE` (FreeBSD lazy zero-fills anonymous `mmap` without swap-commit abort under default overcommit, or use `MAP_GUARD` for uncommitted reservations upgraded via `MAP_FIXED`!), `kinfo_getvmmap` / `sysctl(KERN_PROC_VMMAP)` instead of `/proc/self/maps`, `sysctl(KERN_PROC_ARGS)` for cmdline, **`mmap(MAP_FIXED \| MAP_ANON)` instead of `MADV_DONTNEED`** in `sys::discard` (FreeBSD `MADV_DONTNEED` does *not* guarantee zeroed private anon pages!), and fault-catching/thread-local `setjmp` or safe `vm_fault` probe for `copy_{from,to}_guest` (since `process_vm_readv` does not exist; self-process memory stays in the same address space anyway). |
| **2** | `vaahana-x86-user/src/rt/win/host.rs` | Linux `MAP_NORESERVE`, `MAP_FIXED_NOREPLACE`, `process_vm_{readv,writev}` | Same clean split: `MAP_GUARD` for `MEM_RESERVE` + `MAP_FIXED` on `MEM_COMMIT`, `MAP_FIXED \| MAP_EXCL` for fixed allocs, and safe host-guarded slice/fault-handler copy for `copy_{from,to}_guest`. **Note: Zero other changes needed across the 36 `rt/win/*` files.** |
| **3** | `vaahana-x86-user` + `vaahana-codegen-arm64` W^X JIT allocator | `memfd_create` / dual-map or `PROT_RWX` expectations | Comply strictly with FreeBSD `kern.elf64.allow_wx=0` (`sys/vm/vm_map.c` `MAP_WXORX`) via **dual-mapped `shm_open(SHM_ANON)`**: `shm_open(SHM_ANON)` -> `ftruncate` -> `mmap(PROT_READ\|PROT_WRITE)` (writable view) + `mmap(PROT_READ\|PROT_EXEC)` (RX execute view), then `close(shm_fd)` immediately (`shm_open(SHM_ANON)` needs zero filesystem path and avoids per-patch `mprotect` overhead; `mprotect` and `shm_open2` are both permitted in `jail-sysfil` `base`). |
| **4** | `vaahana-x86-user/src/rt/{signal.rs,prof.rs}` & `vaahana-x86/src/lib.rs` | Hardcoded Linux `aarch64` `ucontext_t` (`UC_REGS=184`, `UC_SP=432`, `UC_PC=440`), 8-byte `sigset_t`, Linux signals (`SIGBUS=7`, `SIGUSR1=10`, `SIGSYS=31`), `cfg(target_os = "linux")` on `icache` (`ctr_el0` + `dc cvau`/`ic ivau`) | Use `libc::ucontext_t` (`uc_mcontext.mc_gpregs.{gp_x, gp_sp, gp_lr, gp_elr, gp_spsr}` on FreeBSD `arm64`, 16-byte `__sigset_t`), OS-independent signal constants (`libc::SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGTRAP`, `SIGFPE`, `SIGALRM`), and enable `aarch64` `icache` flush on `cfg(any(target_os = "linux", target_os = "freebsd"))` (`ctr_el0`, `dc cvau`, `ic ivau` are standard unprivileged ARMv8 instructions supported on FreeBSD `arm64`). |
| **5** | `vaahana-x86-user/build.rs` & `.cargo/config.toml` & `vaahana-emit` | `build.rs` compiles `vaahana-emit/src/variadic_wrappers.c` with Linux/musl flags; binary pinned at `0xe0000000` (`VA_TOP` guest clearance) | Add `target_os = "freebsd"` branch in `build.rs` compiling `variadic_wrappers.c` against Atrium's FreeBSD sysroot; **remove `-Ttext-segment=0xe0000000` when building `libperegrinus.so.1` as PIE `ET_DYN`**—instead, reserve the low `0..GUEST_TOP` guest VA window (e.g. `0x10000..0x7fff_0000_0000` or dynamic `0x0000_0000_0000`..`0x0000_7fff_ffff_ffff` on a `48-bit` host VA space) via `MAP_GUARD` **at runtime startup** before loading guest sections, or pin only `peregrinus-launch` high while allowing ASLR for `libperegrinus.so.1` cleanly. |
| **6** | `vaahana-x86-user/src/rt/syscall*.rs` (Linux guests only) | ~145 Linux syscalls (`futex`, `epoll`, `eventfd2`, `timerfd`, `signalfd4`, `inotify`) | Factor Linux-guest emulation into `rt/syscall_freebsd.rs` translating: `futex` -> `_umtx_op(UMTX_OP_WAIT_UINT_PRIVATE / UMTX_OP_WAKE_PRIVATE)`; `epoll`/`eventfd`/`timerfd`/`signalfd` -> FreeBSD **`kqueue` (`EVFILT_USER`, `EVFILT_TIMER`, `EVFILT_SIGNAL`, `EVFILT_READ`, `EVFILT_VNODE`)**; `clone(CLONE_THREAD)` -> `pthread_create` (`thr_new`). |
| **7** | `vaahana-sandbox` + `vaahana-usb` | FreeBSD `cap_enter()` without `cap_rights_limit(2)`; `vaahana-usb` pulls `hidapi` by default | Keep Portcullis jail as primary outer sandbox; apply `cap_rights_limit` + `cap_enter()` inside zero-capability `[[workers]]` children (§7.5) after opening the bridge `socketpair`; always build `vaahana-usb` with **`--no-default-features`** (no raw USB / `hidapi`). |

### Special Attention: VA Reservation on ASLR + PIE `libperegrinus.so.1`

FreeBSD enables PIE + ASLR by default (`kern.elf64.aslr.pie_enable`). Because `libperegrinus.so.1` is an `ET_DYN` shared library loaded by `peregrinus-launch`:
- `peregrinus-launch` (or `libperegrinus.so.1` early `.init_array` / `peregrinus_run_bundle`) must account for host ASLR placing heap/libs above `0x0000_7fff_ffff_ffff` (`VA_BITS=48` gives user space `0..0x0000_ffff_ffff_ffff`, or `vaahana-x86-user`'s `GUEST_TOP = 1u64 << 47`).
- By placing the tiny stub text or pre-reserving `0x1_0000..0x7ffe_ffff_f000` with `MAP_GUARD | MAP_EXCL` (or lowering `VA_GUEST_TOP` e.g. `44`–`47` bits with fallback `MAP_GUARD` probing), Windows x86-64 / Linux x86-64 low-47-bit guest addresses stay collision-free with PIE/ASLR FreeBSD mappings.

---

## 7. Security, `jail-sysfil`, W^X / PAC / BTI, and Process Isolation

### 7.1 `etc/jaild.policy.toml` (`mode = 2` Enforcing) Audit

We audited `etc/jaild.policy.toml` (`app` and `networked` profiles, see [jail-sysfil.md](jail-sysfil.md)):

| Syscall Group Needed by Peregrinus / Vaahana | Status in `jail-sysfil` `base` / `app` | Notes / Required Action |
| :--- | :--- | :--- |
| `mmap`, `munmap`, `mprotect`, `madvise` | **Allowed in `base`** | Works Day-1. |
| `shm_open2`, `ftruncate`, `close`, `fstat` | **Allowed in `base`** | Enables dual-mapped `SHM_ANON` W^X JIT cache and sealed `memfd` buffers without filesystem paths. |
| `thr_new`, `thr_exit`, `thr_self`, `thr_kill`, `thr_wake`, `_umtx_op` | **Allowed in `base`** | Guest multi-threading & `futex` work Day-1. |
| `sigaltstack`, `sigaction`, `sigprocmask`, `sigreturn`, `getcontext`, `setcontext` | **Allowed in `base`** | SEH, hardware exception forwarding, and JIT fault recovery work Day-1. |
| `kqueue`, `kevent`, `poll`, `select`, `pipe2`, `socketpair`, `recvmsg`, `sendmsg` | **Allowed in `base`** | `epoll`/`eventfd` emulation, `[[workers]]` `socketpair`, & `atrium-fdpass` work Day-1. |
| `sysctl` (`__sysctl`, `__sysctlbyname`) | **Check exact sysfil `base` entries before V0** | Needed once at startup for `KERN_PROC_VMMAP` / `AT_PAGESIZE` / `ncpu`; if restricted in `base`, avoid `KERN_PROC_VMMAP` by tracking reservations solely in `vaahana-x86-user`'s allocator table (zero `sysctl` needed). |
| `fork`, `vfork`, `rfork`, `execve`, `wait4`, `wait6`, `pdfork` | **`fork`/`vfork`/`wait4`/`wait6` NOT allowed in `app`/`networked`** (`wait4` only in `terminal`; `pdfork` only in `networked`) | **Critical architectural boundary.** |

### 7.2 Multi-Process Foreign Apps (`fork` / `CreateProcess`)

Foreign apps (updaters, helper tools, installers, browser multi-process models) sometimes call `CreateProcessW` (Windows) or `fork`/`execve` (Linux):
- **Why `fork()` must NOT be blindly unlocked in `app`:** Expanding `jail-sysfil` `app` to allow arbitrary `fork`/`execve` weakens Atrium's strict process-model confinement and risks untrusted guest processes escaping memory/handle accounting or re-execing arbitrary paths.
- **Atrium-native model for child processes (recommended V0–V2 rule):**
  1. **V0–V2 (`max_processes = 1`, with explicit safe helpers):** Child execution requests (`CreateProcess` / `posix_spawn` / `execve`) targeting another binary **inside the same bundle's `guest/` tree** do NOT call host `fork()`/`execve()`. Instead, Vaahana spawns a **second isolated guest instance inside the same `libperegrinus` runtime address-space slot** (or denies external arbitrary commands: URL opens route via `Monstrator` when `ShellExecute("https://...")`, system commands fail closed).
  2. **Multi-process apps (V3):** If needed later for real apps (e.g. compiler drivers invoking `cc1`/`ld`), route child launches through Portcullis `[[workers]]` rather than raw `fork`/`execve` in `app` jails.

### 7.3 Hostile-Input & Security Invariants (Per `AGENTS.md`)

- **Untrusted guest != trusted host runtime:** Guest code is treated as hostile. Bounds-check every guest pointer, descriptor count, window title length, cursor hotspot/dimension (`w, h <= 256`, `checked_mul` for `w * h * 4`), texture dimension (`w * h * 4` via `checked_mul`, clamped against `MAX_TEXTURE_BYTES = 96 MiB` and `16 MiB` `MAX_PAYLOAD` framing), and `peregrinus.toml` token before calling Fresco/Tabula/Lyra/Scrinium.
- **No `SHM_ANON` fd leak into guest table:** Immediately `close(jit_shm_fd)` after creating the `RW` and `RX` mappings, and never expose JIT `RW` virtual addresses inside guest page tables or virtual fd tables.
- **Tabula `activation` isolation:** Store `activation: [u8; 16]` tokens strictly in `peregrinus-input`'s `ActivationLedger` outside the guest VA range (`[0..GUEST_TOP)`), and enforce single-use, `focused_window == Some(window_id)`, and `age <= 1s` before spending at `Tabula`.
- **Dual-mapped JIT W^X invariant:** JIT code emission buffers (`PROT_READ | PROT_WRITE`) live at separate virtual addresses from executable code (`PROT_READ | PROT_EXEC`). On `arm64`, validate BTI/PAC hygiene for `vaahana-codegen-arm64` host frames so signal unwind (`sigaltstack` + `setcontext`/`sigreturn`) preserves host control-flow integrity.

### 7.4 Sandboxed `peregrinus-wrap` Flow (User-Downloaded `.exe` / `.zip` / `setup.exe`)

Users frequently download standalone Windows/Linux binaries, ZIP archives, or installers (`setup.exe`, `.msi`) outside the signed Atrium catalog. **`peregrinus-wrap`** ensures that neither the host user session nor the outer packaging process ever parses or executes untrusted downloaded binaries directly:

```
  User-downloaded .exe / .zip / setup.exe (read-only FD passed into jail)
         |
         v
  +-------------------------------------------------------------------+
  |  Disposable Networkless Portcullis Wrap Jail                      |
  |   - network = "none", audio = false, files.portal = false         |
  |   - jail-sysfil mode = 2, no Arca secrets, bounded RAM/CPU/disk   |
  |   - Untrusted ZIP/PE/MSI inspection + setup.exe run under Vaahana |
  |   - Writes land ONLY in disposable private Tessera overlay        |
  +-------------------------------------------------------------------+
         |
         |  Extract ONLY validated overlay outputs -> guest/ (bounded size/paths,
         |  no symlinks escaping guest/, no raw host ELFs outside guest/rootfs.tar)
         v
  +-------------------------------------------------------------------+
  |  Generated .insula Bundle                                         |
  |   - atrium.toml: least-privilege (display + private overlay ONLY; |
  |       NO network, NO audio, NO file portal unless opted in)       |
  |   - peregrinus.toml + bin/launch (peregrinus-launch) + guest/     |
  |   - Signed with local-wrap P-256 key (distinct from catalog keys) |
  +-------------------------------------------------------------------+
```

1. **Untrusted inspection & installer execution in a disposable networkless jail:** `peregrinus-wrap` passes the user-selected download FD into a throwaway Portcullis jail with **`network = "none"`, no audio, no file portal, no Arca access, and strict CPU/RAM/storage ceilings**. Any `.zip` extraction, PE/MSI parsing, and `setup.exe` / installer execution run strictly inside that disposable jail.
2. **Overlay-only output capture into `guest/`:** Once the installer finishes (or the archive unpacks), `peregrinus-wrap` harvests **only** the newly created/modified application files from the disposable jail's private overlay into `guest/` (rejecting path traversal, escaping symlinks, and unbounded output). For Linux downloads, outputs are packed into `guest/rootfs.tar` (§5.3).
3. **Least-privilege `atrium.toml` defaults:** `peregrinus-wrap` generates an `atrium.toml` granting **only display (`graphics = "fresco"`) and a private Tessera overlay (`[storage]`)**—**no network, no audio, and no file portal** (`files.portal` disabled) unless the user explicitly opts in during wrapping or via Portcullis consent.
4. **Local-wrap signing key separation:** The resulting `.insula` bundle is signed with a **local-wrap key** generated on-device (distinct from official Atrium catalog root/publisher keys and verified third-party publisher keys in Opifex's `/etc/atrium/publishers`). Opifex installs it solely as a local wrapped app (never eligible for catalog auto-updates, never matching catalog publisher identities, and clearly labeled as locally wrapped in consent/install sheets).

### 7.5 `[[workers]]` Two-Process Hardening Option

In the baseline Day-1 layout (§3), `peregrinus-bridge` and Vaahana's translator share one Portcullis jail process, relying on `GUEST_TOP` VA fencing and in-process `FEN1` validation. For untrusted third-party binaries or defense-in-depth parity with native split-privilege Atrium apps ([app-composition.md](app-composition.md) §4), Peregrinus supports a **two-process `[[workers]]` hardening mode**:

```
  +-----------------------------------+        socketpair        +-------------------------------------+
  |  Trusted Core: peregrinus-bridge  | <====== FEN1 wire =====> |  [[workers]] Child: vaahana-worker  |
  |   - [bundle].entry                |   (+ sealed SHM bufs)    |   - capabilities = none (C3)        |
  |   - holds Aqueduct sockets:       |                          |   - separate Portcullis worker UID  |
  |     frescod, Tabula, Lyra,        |                          |   - jail-sysfil mode=2 + cap_enter()|
  |     Scrinium, Monstrator          |                          |   - runs Vaahana JIT + PE/ELF guest |
  |   - holds Tabula activation tokens|                          |   - ZERO Aqueduct sockets or tokens |
  +-----------------------------------+                          +-------------------------------------+
```

1. **Zero-capability `[[workers]]` translator child:** `atrium.toml` declares a `[[workers]]` entry (`capabilities = none`, separate per-(person, app, worker) UID under Portcullis, `lifetime = "session"`, bounded `memory` / `cpu`) that runs Vaahana's binary translator, guest VA space, PE/ELF loader, and `rt/win/*` or `rt/syscall_freebsd.rs`. After receiving its `socketpair` fd from Portcullis, the worker enters `cap_enter()` (`vaahana-sandbox`) and holds **zero** Aqueduct sockets, zero filesystem portals, and zero clipboard tokens.
2. **Small trusted `peregrinus-bridge` parent:** The `[bundle].entry` core runs `peregrinus-bridge` without linking Vaahana's JIT or guest memory space. It holds the app's granted Aqueduct sockets (`frescod`, `Tabula`, `Lyra`, `Scrinium`, `Monstrator`), validates every `FEN1` record (`peregrinus-wire`) arriving over the `socketpair` before allocating or forwarding, manages `ActivationLedger` (`peregrinus-input`) strictly in its own private address space, and enforces `MAX_TEXTURE_BYTES` and `Monstrator` URL validation.
3. **Containment boundary:** Even a full RCE or memory-corruption escape inside Vaahana's JIT or Win32/Linux runtime cannot directly invoke Aqueduct services, impersonate `frescod` calls, or scrape/replay `Tabula` `activation` tokens—all side effects must traverse the typed `FEN1` boundary checked by the separate bridge process.

---

## 8. Phased Delivery Plan & Acceptance Gates

| Phase | Deliverable | Gate / Verification |
| :--- | :--- | :--- |
| **V0: `vaahana-x86-user` FreeBSD 16 Host Bring-Up (CLI)** | Port upstream `rt/sys.rs`, `rt/signal.rs`, `rt/prof.rs`, `rt/win/host.rs`, `vaahana-shim` (`build.rs`), `vaahana-x86` `icache`, and dual-mapped `SHM_ANON` W^X JIT cache to `aarch64-unknown-freebsd`. Integrate `peregrinus-wire`, `peregrinus-manifest`, `peregrinus-input`, `peregrinus-bridge` (CLI), `peregrinus-runtime` (`libperegrinus.so.1`), `peregrinus-launch`, and `peregrinus-pack`. | Cross-build on macOS host -> stage into Atrium VM -> pass unit/integration suite running `peregrinus-launch` + `libperegrinus.so.1` on `peregrinus-mock-guest` and a real **Windows x86-64 CLI `.exe`** inside an enforcing Portcullis jail (`jail-sysfil mode = 2`, stdio + Tessera overlay write + crash/SEH unwinding). |
| **V1: Windows x86-64 GUI + `peregrinus-bridge` (Fresco Path A)** | Complete GUI `peregrinus-bridge` (`FEN1` -> `fresco-client` `OP_SLOT_SET` / `OP_SLOT_UPDATE_REGION` / `OP_WINDOW_PRESENT_DAMAGE`, `<= 16 MiB` horizontal-band tiling, HID `0x07` -> Win32 VK/UTF-16, `Tabula` `ActivationLedger`, `Lyra` audio sink, `Scrinium` portal, `Monstrator` URL filter). Package `org.atrium.runtime.peregrinus` (`libperegrinus.so.1`). | Boot Forum + `frescod` in Atrium VM (`vaahana-mac-gate.sh` / `peregrinus-vm-gate.sh`) -> launch signed Windows GUI `.insula` -> automated pixel verification, `> 16 MiB` tiled frame check, HID typing, HiDPI resize, Tabula activation-gated copy/paste, audio playback, `Scrinium` portal, all under `jail-sysfil mode = 2`. |
| **V2: Linux x86-64 CLI & Wayland GUI + `peregrinus-wrap` + `[[workers]]`** | Upstream `rt/syscall_freebsd.rs` (`_umtx_op`, `kqueue`) + `wayland_shim` -> `peregrinus-bridge`; packed `guest/rootfs.tar` bundles; sandboxed `peregrinus-wrap` (§7.4) and `[[workers]]` two-process hardening (§7.5). | Run Linux x86-64 CLI and `wl_shm` 2D GUI `.insula` bundles (`guest/rootfs.tar`, zero Opifex ELF relaxation), wrap an untrusted download with `peregrinus-wrap` in a networkless jail, and verify `[[workers]]` two-process split under `jail-sysfil mode = 2`. |
| **V3: `amd64` Host Parity + Phase 2 Zero-Copy `OP_SLOT_SET_SHM` + `OP_PAD_CLAIM`** | Add `amd64` FreeBSD host loader (`rt/win/*` + `amd64_set_gsbase` + same-ISA `iced-x86` syscall rewriter for Linux); optionally add `OP_SLOT_SET_SHM` in `frescod` for zero-copy high-FPS texture slots across `Compute` + `Gpu` + wire `EV_GAMEPAD_*`. | `ARCH=amd64` Vaahana gate (`scripts/run-vm.sh` / `vaahana x86-sys`) passing both Windows PE32+ and Linux x86-64 smoke GUI & CLI bundles; benchmark frame latency on 60 FPS raster loop. |
| **V4 (Optional): GPU Forwarding Assessment** | Evaluate `aqueduct_gpu.rs` (`CLASS_GPU`) + strict SPIR-V/command-buffer validation inside jail vs keeping software raster stopgap. | Separate security spec required before enabling `gpu.compute` for foreign apps. |

---

## 9. Architectural Decisions (Settled)

1. **Canonical Codename & Upstream Boundary:** **Peregrinus** (`org.atrium.runtime.peregrinus`, `libperegrinus.so.1`, `peregrinus.toml`, `peregrinus-launch`, `peregrinus-pack`, `peregrinus-wrap`) is the Atrium integration layer in `~/src/bsd/peregrinus/`; **Vaahana** (`~/src/vaahana`) remains the upstream cross-platform translator embedded as a library (never forked).
2. **V0/V1 Priority Order — Windows PE32+ First:** Ship **V0 (Windows CLI + Track A `peregrinus-mock-guest`) -> V1 (Windows GUI)** first (zero Linux syscalls needed in `rt/win/*`, 36 clean files ready today), then **V2 (Linux `rt/syscall_freebsd.rs` + `wayland_shim` + `peregrinus-wrap` + `[[workers]]`)**, then **V3 (`amd64` host parity)**.
3. **Linux Bundle Payload Packaging:** Pack Linux guest trees into **`guest/rootfs.tar`** mounted/extracted into the app's overlay—requiring **zero relaxation** of `portcullis/opifex/src/runtime.rs`'s strict FreeBSD ELF `DT_NEEDED` audit.
4. **W^X Strategy on FreeBSD (`kern.elf64.allow_wx=0`):** Use **dual-mapped `shm_open(SHM_ANON)`** (`RW` emit view + `RX` execution view, closing `fd` immediately)—zero `mprotect` syscall per JIT block patch, fully compliant with `MAP_WXORX`.
5. **Fresco Pixel Ingestion:** Ship **Day-1 (V1) with zero `frescod` changes** using **Path A** (`OP_SLOT_SET` + `OP_SLOT_UPDATE_REGION` + `OP_WINDOW_PRESENT_DAMAGE`, tiling `> 16 MiB` frames into `<= 16 MiB` horizontal bands), deferring zero-copy `OP_SLOT_SET_SHM` to Phase 2 / V3.
6. **Licensing & USB Hygiene:** Zero GPL/LGPL/OFL font embedding (strip/disable `vaahana-x86-user/fonts/` OFL-1.1 Liberation TTFs and resolve from Atrium's read-only `/usr/share/fonts`), and always build `vaahana-usb` with **`--no-default-features`** (`scripts/licence-audit.py` clean across every `peregrinus/` crate).

---

## 10. Revision 2 (accepted 2026-12-26)

From the study [2026-12-26-vaahana-in-atrium.md](../reviews/2026-12-26-vaahana-in-atrium.md),
whose decisions D1 to D9 Shankar accepted with one change (no X11). That study has the
reasoning; this section is the design that results.

### 10.1 The security rule and its invariants

The jail is the boundary. The runtime, the translator, the C shims and the guest are all
on the app's side of it and are never trusted. A foreign app that has taken over its
runtime must be able to do exactly what a hostile native app with the same `atrium.toml`
can do. The gate checks each of these:

| # | Invariant |
| --- | --- |
| I1 | The runtime's process holds only what the manifest granted. |
| I2 | No policy lives in `peregrinus-bridge`. Every rule it applies (clipboard activation, link validation, texture budgets, picked files only) is enforced again by the owning service. §3.3 and §7.3 describe convenience, not the guard. |
| I3 | No code in portcullisd or jaild exists for foreign apps. |
| I4 | Nothing writable is shared between two apps or two personas: translation caches, VM snapshots and warm VM pools are per app and per persona, or off. |
| I5 | Everything the app leaves at rest (overlay, translation cache, a VM's profile folder, any VM memory snapshot) is in the persona's key group or in memory only. |
| I6 | No kernel code is reachable only because an app is foreign. The exceptions are `vmm.ko`, reachable only from jails named in `[vmm]`, and `systrap(2)` (`hospes_trap.ko`), reachable from jails of the `windows` classes (§10.11). |

A request to loosen `kern.elf64.allow_wx`, to widen the `app` sysfil profile, or to give
any part of the runtime authority of its own is refused, not weighed.

### 10.2 Two lanes, fixed per bundle

`peregrinus.toml` gains `lane = "jail" | "vm"`. The packager (or `peregrinus-wrap`) sets
it. The runtime never guesses and never falls back from one lane to the other.

| Guest | Lane | Engine |
| --- | --- | --- |
| Windows x86-64 | jail | Vaahana's Win32 runtime: native on x86-64, translated on arm64 |
| Linux, command-line and simple programs that pass | jail | Vaahana's Linux layer over FreeBSD calls |
| Linux, everything else (Electron, toolkit desktops, anything with its own sandbox) | vm | a real Linux kernel in a micro-VM |
| Plain FreeBSD, same processor | jail | none (§10.5) |

`target` gains `"freebsd"`. The 2026-11-07 decision (Linux apps in a micro-VM) stays the
default for Linux; the in-jail Linux layer is an optimisation, never a promise.

### 10.3 Host order

x86-64 FreeBSD is the first host, arm64 the second. This reverses §2 and §8: V3 ("amd64
host parity") becomes the first step, and it is a port of Vaahana's existing native mode
(`rt/native/`, today x86-64 Linux only) to FreeBSD, not a new loader. The Vaahana pin moves
from `31d6c3b` to a current commit behind the gate.

### 10.4 System calls in the native lane

On x86-64 the guest's code runs untranslated, so its own `syscall` instructions would
reach the FreeBSD kernel with foreign numbers. The Hospes K1 `procctl` hook
([hospes.md](hospes.md), step K1) delivers `SIGSYS` for a `syscall` made from registered
address ranges. Peregrinus registers every range that holds guest code, so only the
runtime's own text makes system calls. A Windows guest's raw call gets
`STATUS_NOT_IMPLEMENTED`, as in the translated lane; a Linux guest's call is served by
`rt/syscall_freebsd.rs`. No instruction is rewritten. If the hook needs to become
"everything outside these ranges traps" to cover code the guest maps later, that is one
generic kernel change reviewed like sysfil, not a Peregrinus feature.

A guest page that is asked to be writable and executable is given one of the two at a
time and flipped on faults.

### 10.5 Plain FreeBSD apps

- Command-line programs run in workspaces as they do today ([homes.md](homes.md) §5).
- Graphical programs are **Wayland only**. Vaahana's Wayland-to-Fenestra shim runs as a
  process in the app's jail and feeds `peregrinus-bridge`. **No X11 and no Xwayland**
  (Shankar 2026-12-26: not unless there is a compelling reason).
- The FreeBSD userland the app needs is a user-installed Opifex layer, never in base.
- System V IPC, 32-bit compatibility and setuid stay off. Programs that need them do
  not run.

### 10.6 The VM lane

- The monitor (`vaahana user`) is the bundle's entry program, in a jail named in
  `[vmm]`, in capability mode after start. `allow.vmm_ppt` is never granted.
- Devices: console, filesystem share, entropy. Network only when the manifest has it;
  the monitor's user-mode network stack then runs inside the jail's own vnet, so the
  app's pf rules apply unchanged.
- Only descriptors that came from Scrinium or from picked workspaces
  ([pons.md](pons.md)) are exported to the guest.
- The guest's Wayland shim feeds `peregrinus-bridge`. Vaahana's own viewer is not used;
  forum-wm draws the chrome.
- One VM per app per persona. No warm pool across apps. Snapshots follow I5.
- The guest kernel and userland are a user-installed image, fetched and verified by
  Opifex on first use. Atrium never ships a Linux kernel.
- Needed in Vaahana: the x86-64 bhyve backend for micro-VMs.

### 10.7 Opening a foreign file

Opening an `.exe`, an AppImage or a FreeBSD package from Files hands it to
`peregrinus-wrap` (§7.4). It is never run in place. One consent sheet names the program,
says it is a foreign app and offers the grants; the default is a window and the app's own
storage, with no network, files or sound. The result is an ordinary installed app signed
with the device's local key. Each step has a command-line form.

### 10.8 Windows, 3D and secrets

- Every foreign window carries a visible mark in the chrome forum-wm draws. Consent
  sheets are always separate system windows.
- Foreign 3D goes through Atrium's own Vulkan driver with the ordinary `gpu` grant, where
  the client is already assumed hostile. No Mesa and no Venus in base. It starts when
  the driver reports the features DXVK and Vaahana's Direct3D 12 layer need. This
  replaces V4.
- A foreign app's credential store (DPAPI, credential manager, Secret Service) lives in
  its overlay for now. An Arca-backed per-app store is later work.

### 10.9 Order of work

| Step | Deliverable | Gate |
| --- | --- | --- |
| R1 | `rt/native/` and the Win32 shims on FreeBSD x86-64; pin moved; `libperegrinus.so.1` for amd64 | builds; Vaahana's Windows test programs pass on a FreeBSD amd64 guest |
| R2 | The trap hook wired for guest code ranges (§10.4) | a test program's raw `syscall` gets `STATUS_NOT_IMPLEMENTED` with `sysfil.denied` unchanged |
| R3 | Real programs in an enforcing jail: 7-Zip's `7z.exe`, then one window program (Notepad++ or SumatraPDF) | `scripts/peregrinus-vm-gate.sh` with those and one check per invariant I1 to I6 |
| R4 | `lane` and `target = "freebsd"` in `peregrinus-manifest`; the Wayland shim in a jail | one FreeBSD Wayland program in a window |
| R5 | The VM lane (§10.6) | one Linux graphical app in a micro-VM on bhyve |
| R6 | The foreign mark, the open-a-file flow (§10.7) | end to end from Files |

---

### 10.10 As built so far (2026-12-26)

- **R1 done.** Vaahana main e849cb6 (PRs 164 to 166): the Windows runtime and its C shims
  build and run on FreeBSD 16 amd64. `libperegrinus.so.1` for amd64 and the pin move are
  still open (the crates here pin 31d6c3b).
- **R3, command-line half, done.** `scripts/peregrinus-7z-vm-check.sh`, 16 of 16: unmodified
  7-Zip as a signed bundle through `portcullis launch`, on amd64 `kernel.atrium`, with the
  unchanged `app` sysfil class enforcing ([gate-amd64](../../peregrinus/gate-amd64/README.md)).
  Two things it showed: the `app` class has no fork, so one launch is one process and a
  program that calls `CreateProcess` needs a class with fork (a consent item, as `terminal`
  is); and the class has no extended attributes, which the runtime now does without.
- **R2, the mechanism, done; not yet reachable from an app jail.** §10.4 planned to list the
  guest's code ranges as trapped. Built the other way round, because guest code can appear
  anywhere and the callers the runtime trusts are few: `hospes_trap.ko` has *allow tables*
  ([hospes.md §13 R1](hospes.md)), and Vaahana's `rt/native/systrap.rs` (Vaahana PR 167)
  registers the text of the runtime and its libraries and answers `SIGSYS` from anywhere
  else with `STATUS_NOT_IMPLEMENTED`. In the guest, outside a jail: `winrawsys.exe` gets
  `c0000002` with the module and the host's pid without it; threads, exceptions and 7-Zip
  work with the trap armed. This is the same rule as Columen's trap page (§11).
- **Was open before R2's gate could run in a jail (now §10.11):** the runtime finds the module's system call
  with `modfind`/`modstat` and its number is assigned at load, and the `app` class allows
  none of the three. A Windows-lane class needs `modfind`, `modstat` and "the call of module
  `sys/hospes_trap`", which jaild would resolve to a number when it makes the jail; sysfil
  profiles cannot name a module's call today. That is a jaild and policy change to design
  and review, with the fork question above, as one class for the lane.

### 10.11 The system call classes for the Windows lane (accepted by Shankar 2026-12-26, built)

Why: the `app` class hides the trap module's call, so the runtime cannot seal its allow
table in an app jail (§10.10), and it has no fork. Revised after the code review thread's
reading of the first draft (2026-12-26).

**P1. A fixed call number, in our kernel.** Today the module's call takes the first free
loadable-module slot when it loads. A jail's filter is fixed at creation, so a filter that
allowed "the slot hospes_trap had" would let through whatever module took that slot after
an unload. Atrium owns the kernel: `hospes_trap` gets its own entry in freebsd-src's
`syscalls.master`, which calls the module through a hook and answers `ENOSYS` when the
module is not loaded. The number never changes and no other module can have it. A profile
then names it like any other call, and jaild needs no change.

**P2. Class `windows`** in `etc/jaild.policy.toml`: `include = ["app"]` plus
`hospes_trap`. Nothing else: no `modfind` or `modstat` (they would let a hostile app list
the loaded modules), since the runtime calls the fixed number directly.

**P3. Any signed manifest may ask for it** with `[capabilities] syscalls = "windows"`; the
wrap flow writes that line for a Windows bundle. No code in portcullisd looks at
`peregrinus.toml` (I3 holds). No consent item and no restriction: the class adds one call
that can only take system calls away from its caller, so a native app that asks for it
gains nothing.

**The I6 exception, stated plainly.** I6 says no kernel code is reachable only because an
app is foreign, with `vmm.ko` as the one exception. This adds a second piece of kernel code
that in practice only foreign apps will reach: `hospes_trap`'s call, five operations over a
table of at most 16 ranges in the caller's own process, about 200 lines of bounds-checked
Rust and the C around it, reviewed (hospes.md §13 R1). I6 would read: "...the exceptions
are `vmm.ko`, for jails named in `[vmm]`, and the `hospes_trap` call, for jails of the
`windows` classes."

**P4. Fork is separate: class `windows-spawn`** = `windows` plus `fork`, `vfork`, `rfork`,
`wait4`, `wait6`. It is a consent item like `terminal` ("Start other programs from its own
folder"), for Windows programs that call `CreateProcess`. Children share the jail, the
filter, the uid, the network and the rctl limits; the class requires a memory limit for
the jail next to `maxproc`, since fork multiplies memory. A forked child keeps the sealed
allow table; `execve` drops it, and the new program is the runtime again, which seals its
own before any Windows code runs.

**What this does not close**, stated so nobody relies on it: `execve` is in `base`, so
foreign code that jumps into libc can start a program with no allow table. Whether it can
run a native program it wrote itself depends on the app overlay being `noexec`; that is
not checked yet and the gate measures it. Either way such a program is inside the same
jail and filter, as a hostile native app would be: those are the boundary (I1), the trap
is the correctness guard.

**Gate for R2 with this in:** `winrawsys.exe` as a signed bundle through
`portcullis launch` returns `c0000002`; an `app`-class bundle calling the number gets
`ENOSYS`; with the module unloaded the call answers `ENOSYS` and the bundle still runs
(untrapped, and it says so); loading another call module never lands on the number; the
overlay `noexec` answer is recorded.

**As built (2026-12-26).** `systrap(2)` is call 608 in atrium-os/freebsd-src (branch
`claude/systrap-call`): the kernel holds a lock shared across the call and the module takes
it exclusively to register and to unload, so no call is in flight when the module goes. The
module, Hospes's own host library and the tests use the fixed number; nothing looks a
number up any more. `windows` is in `etc/jaild.policy.toml`, and so is `windows-spawn`
since it ran end to end (§10.14): the consent item "Start other programs from its own
folder"; a profile's `include = [..., "need:memory_limit"]`, which makes jaild give the
class only to a jail with a memory limit and makes a jaild that does not know the need
refuse the class. A launcher sets
`VAAHANA_SYSCALL_TRAP=require`, and the runtime then refuses to start when it cannot seal.
Gate: `scripts/peregrinus-rawsys-vm-check.sh`, 11 of 11 in the cloud amd64 guest: in a
`windows` jail the raw call returns `c0000002` and the program carries on; the same bundle
in the `app` class refuses to start and the kernel logs the refused `systrap`; with the
module unloaded the `windows` bundle refuses to start.

Found by the gate: **the app overlay is not `noexec`**: a program an app writes into its
own home runs. That is so for every app, not only foreign ones, and it is inside I1; it is
recorded here because it is what makes "jump into libc's `execve`" an exit from the trap.

`windows-spawn` end to end is §10.14. For later, from the review: a `need:` that mounts
the overlay `noexec` for the Windows classes, which closes fork plus `execve` of a freshly
written program. Also open: a Windows app that also needs the network (a
manifest's class replaces `networked`, so the two do not combine yet); loading
arm64. (`hospes_trap.ko` at boot in the image: done, §10.20.)

### 10.12 The window program on x86-64 (as built 2026-12-26; R3's second half)

An unmodified Windows program with a window runs as a signed app in an enforcing jail of the
`windows` class on the amd64 kernel.atrium, with the engine as the shared runtime
`libperegrinus.so.1`: it paints through frescod and receives a key press. Gate:
`scripts/peregrinus-window-vm-check.sh`, 16 of 16 in the cloud amd64 guest. With R2 (§10.11)
and the 7-Zip half (§10.10) that is R3 for the Windows lane.

- **Delivered the real way.** The gate publishes the runtime and two apps in a signed catalog
  (throwaway keys), opifexd syncs it, fetches the archives and links the one runtime file
  into each app; `portcullis launch` starts them. opifexd refuses the app until the new shared
  runtime is consented to (checked); the gate then approves as the administrator, standing in
  for the install sheet, after checking that the same approval from another uid is refused.
  The gate runs only in a guest marked disposable and takes its throwaway publisher key out
  of the guest's trust list when it ends. No Peregrinus gate did this before on either
  architecture.
- **One engine model for both architectures** (Shankar, 2026-12-26). On x86-64 the engine
  enters the program with every register the program's own; it used to reach its per-thread
  state through local-exec thread-local storage, which a shared object cannot hold, so
  `libperegrinus.so` did not link. Vaahana PR 168 moved that state to a fixed offset from
  `%gs`, in the thread block the engine makes for the Windows program. (A first version of
  this step linked the engine into each app's launcher instead; that is gone.)
- **Two engine revisions for now.** `peregrinus-runtime` takes Vaahana ff0dd51 on x86-64 and
  stays on 31d6c3b elsewhere, as two dependencies exclusive by architecture, until the arm64
  gate has been rerun on a newer Vaahana. The x86-64 one was built with `win-rt` only (no C
  shims) at this step; §10.13 turns the shims on.
- **The runtime requires the trap** on x86-64 (`vaahana_x86_user::require_syscall_trap()`
  before the program runs), so with `hospes_trap.ko` unloaded, or in a class without
  `systrap`, nothing starts (checked). `peregrinus-pack app --native-lane` writes
  `syscalls = "windows"`.
- The bridge and frescod are unchanged: the engine speaks to the in-process bridge over
  `VAAHANA_FENESTRA_SOCK` exactly as on arm64, and the app needs only `graphics = "fresco"`.

Not checked here: frescod ran headless with the compute renderer, started by the script, not
as the session's display server; the consent was the administrator's request, not a press on
the install sheet; the fetcher was `opifex-fetch --dir`, not the jailed network fetcher;
clipboard (tabulad), audio, the worker isolation mode and `peregrinus-wrap` were not run on
x86-64; the test program is the gate's own small one, not a shipped application.

Licence audit: `python3 scripts/licence-audit.py peregrinus/peregrinus-runtime` passes with
the second engine dependency (2026-12-26).

### 10.13 A real application: 7-Zip File Manager (as built 2026-12-26)

`scripts/peregrinus-7zfm-vm-check.sh` (15 checks; RUNBOOK-style header in the script) runs
7-Zip 24.09's File Manager, `7zFM.exe` with its `7z.dll`, unmodified from the official 64-bit
installer, as a signed app that opifexd installs from a catalog with the shared runtime, in an
enforcing `windows` jail. It checks, from the pictures frescod composed and from the guest's
file system: the window with its toolbar pictures; text in the menu bar and the folder list;
`sysfil.mode` 2; a double click that opens Documents; F7 and the Create Folder dialog as a
second window; a typed name and Enter; the new folder in the app's own data and nowhere else
in the guest; File, Exit and exit code 0; no "unimplemented API" from the engine; no refused
system call in the kernel log. 7-Zip is LGPL: it is the program under test, fetched by whoever
runs the check, never in the tree or an image.

What it took, beyond §10.12:

- **The C shims.** A real program needs Vaahana's C shims (`win-shims`): without them
  `7zFM.exe` stops at its first `GetStartupInfoA`. The x86-64 engine dependency now has
  `win-rt` and `win-shims`. Vaahana linked the shims into its own program only, so the first
  `libperegrinus.so` with them failed to load (`__vaahana_GlobalFree` undefined); Vaahana PR
  169 builds them into an archive the library links whole on FreeBSD. The gate scripts set
  `CC_x86_64_unknown_freebsd`/`CFLAGS_x86_64_unknown_freebsd` (`--sysroot`, `-fPIC`) for it.
- **Fonts.** An app jail's root is its bundle: it has no fonts, and the engine carries none
  (§5.3), so the first window had pictures and no text. The answer is the existing `fonts`
  capability (fonts.md §2): `peregrinus-pack app --system-fonts` (gui bundles only) adds
  `[capabilities.fonts] mode = "read-only" paths = ["/usr/share/fonts/atrium"]`, and
  `etc/jaild.policy.toml` lists that folder as a read-only mount source (it listed only
  `/usr/local/share/fonts`, which nothing installs the library into). The engine finds the
  library under `/usr/share/fonts`. The mount is read-only, `noexec` (`apply_fonts`) and
  `nosuid`, and the check finds no symbolic link in the folder. It is opt-in so that bundles packed without it, and the
  arm64 gate, are unchanged; a real GUI program should be packed with it.
- **No refused call.** Two calls the `app` class leaves out were made and logged
  (`sysfil: ... denied syscall`), harmlessly but on every launch: `symlink`, for the
  registry's `HKEY_USERS\<SID>` link, and `extattr_get_file`, for the hidden and system
  attributes. Vaahana PR 169 makes the link only when a program first opens HKEY_USERS, and
  adds `VAAHANA_NO_FILE_XATTR`, which the runtime sets on x86-64 (`run_vaahana_target`):
  those two attributes are then kept only as far as the file flag `UF_HIDDEN` goes. The
  class is unchanged.
- **Exit.** A program that exits right after its last frame closes its socket before the
  bridge has acknowledged the frame. `bridge_server::serve_stream` took the failed write for
  a bridge error and the launcher returned 1 in place of the program's 0. A closed guest
  socket during a reply now ends the stream like end-of-file (`guest_gone`; test
  `bridge_server_treats_a_guest_that_left_before_its_ack_as_gone`). frescod's side is
  unchanged: an error there is still an error (`bridge_server_still_fails_when_frescod_is_gone`).

Found and not changed:

- **The app's home is `/nonexistent`, as every Atrium app's is.** portcullisd gives an
  entry the home of its app account (`clean_env`, `HOME`), each app account is made with
  home `/nonexistent` (`ensure_passwd`), and the launcher makes that directory in the
  app's overlay and gives it to the app. So the registry, Documents and the rest land under
  `<overlay>/nonexistent/`: inside the app's own data, kept across launches, nothing
  leaks. It is not a fault of the Windows lane and nothing here changes it (an earlier
  version of this note said the launcher should give a Windows program its own home).
  [portcullis.md](portcullis.md)'s layout says `$HOME` is `<overlay>/home/`; making that
  true is a change for every app and its stored data, and about 35 check scripts name the
  present path. It is listed in HANDOFF under Peregrinus as a question for the portcullis
  owner, not as Peregrinus work.
- **An app's overlay cannot be removed with `rm -r` after the app deleted files in it**
  through the union mount: the whiteouts are hidden from readdir and the directory is "not
  empty" (the runtime's own socket folder under `.peregrinus` is enough). Whatever removes
  an app's data on uninstall has to handle that; `vm-console-check.sh` met the same. The
  check uses a new app id each run for this reason.
- The window is larger than the 1280x720 headless screen and is placed at the origin, and
  the dialog over it: there was no window manager in this run.
- The Create Folder dialog's text is not selected when it opens in the engine as it is on
  Windows (not checked which is right after a click; the folder is "New Foldermade").
- `tests/runtime_tests.rs` of `peregrinus-runtime` does not build on a Linux host
  (`arc4random_buf`); the new test was built for FreeBSD and run in the guest (8 of 8).

Add and Extract start `7zG.exe`; they are part of this check since §10.14. Not checked
here, in addition to §10.12's list: drag and drop; the clipboard; opening a file picked by
the person (the app has no file grant).

Licence audit: `python3 scripts/licence-audit.py peregrinus/peregrinus-runtime` passes with
`win-shims` on (108 crate versions).

### 10.14 A program that starts programs: `windows-spawn` (as built 2026-12-26)

P4 of §10.11, run end to end. A Windows program calls `CreateProcess`; the program it
names runs as a second process in the same jail.

**How a child starts.** The engine implements `CreateProcess` by running "this executable"
again with the program's host path as the first argument and the command line the program
is to see in `VAAHANA_CMDLINE`. In an Atrium bundle this executable is `bin/launch`, so
the launcher's runtime has a child mode (`peregrinus-runtime`, `child_start`): when
`VAAHANA_CMDLINE` is set it runs the first argument instead of the manifest's entry, takes
the variable out of the environment before any thread starts, and hands the line to the
engine, which gives it to the program unchanged (quoting included: 7-Zip parses its own
line). The program must be a regular file, named by its real path, under the bundle's
guest folder or the app's own home; the line is bounded (8300 bytes). Everything a child
can name is inside the app's jail, which is the boundary (I1): the check keeps a child
from being pointed at the rest of the jail's files and is not what confines it. Nor is it
free of a race: the path is checked and then opened by name, so an app that swaps a
symbolic link in between gets another of its own files run, which it could have started
anyway. (Opening by descriptor would close that; the engine takes a path today.) The child
is an ordinary process of the launcher: same jail, filter, uid and limits; `execve`
dropped the parent's allow table and the child seals its own before any Windows code runs
(`require_syscall_trap`, as for the entry); a child with a window opens its own connection
to frescod.

**The limits.** A class that may fork carries `need:memory_limit` in its profile. Two
things follow from the policy, never from the class's name:

- `[sysfil_class_limits.<class>]` in `etc/jaild.policy.toml` gives the class's ceilings:
  `memory_max_mb` (4096 for `windows-spawn`) and `maxproc` (64). A class with the need and
  no row is refused.
- portcullisd turns the manifest's `[resources] memory` into the jail's `memoryuse` limit
  when the manifest's class has the need (`launch_rctl`, the same function that limits
  background apps), and refuses the launch when the manifest names none or names more
  than `memory_max_mb`. It is refused, not clamped: the manifest chose the number. jaild
  checks the same row again on every request (also for an app under the debugger), and
  adds `maxproc` itself, so a portcullisd that gets it wrong fails closed.

`peregrinus-pack app --native-lane --start-programs <MiB>` writes such a manifest (class
`windows-spawn`, `[resources] memory`); `--arg` gives the entry fixed arguments.

The class is `windows` plus `fork`, `vfork`, `rfork`, `wait4` and `wait6`; `shm_unlink`,
first added here, is in `windows` itself since §10.15. It was found by the File Manager: two processes share a Windows named object (a file
mapping, an event) through a named shared memory object, and the last to close it removes
the name. The kernel keeps such names under the jail's own path, so the call reaches no
other jail's. Without it every name stayed until reboot, since `base` can make them
(`shm_open2`) and cannot remove them; that is so for every app class and is left open here.

**Checks** (cloud amd64 guest, enforcing):

- `scripts/peregrinus-spawn-vm-check.sh`, 20 of 20 (the last two checks are in §10.15), with Vaahana's test programs
  `winspawn.exe` and `winrawsys.exe`: before the person allows it the launch is refused
  and names "Start other programs from its own folder"; a person who is not root cannot
  skip that question with `--no-prompt`; a shared memory name made in one app's jail can
  be neither opened nor removed from another's (a probe that joins each jail; opening and
  removing it from its own jail is the control); a started program runs and its own
  `syscall` instruction returns `c0000002` there too; it sees the command line exactly as
  its parent wrote it; while the parent waits there are two `launch` processes in one jail
  with `sysfil.mode` 2, `memoryuse:sigkill` at the declared 512 MiB and `maxproc:deny=64`;
  the parent gets the child's exit code; a program that starts 200 children gets 63, then
  an error from `CreateProcess` for each of the rest, and ends cleanly; a child whose
  parent closed its handles without waiting is out of the process table once the next one
  has run; a program that touches 1 GiB under a 256 MiB limit is ended; a manifest asking for 8192 MiB is refused
  with the ceiling named; no call was refused by the filter in any of it; and the same
  program in the plain `windows` class cannot start anything (`CreateProcess` fails, the
  kernel logs the refused `rfork`). The guest answered a command over ssh within a second
  or two while each limit was being hit.
- `scripts/peregrinus-7zfm-vm-check.sh`, now 19 checks: the File Manager is packed with
  `--start-programs 1024` and `7zG.exe`. Add on the selected folder brings up 7zG's Add to
  Archive dialog (two processes in the jail); OK writes `New Foldermade.7z` into the app's
  data, and the host's own `7z` lists the folder in it; after View, Refresh the archive is
  in the list; Extract brings up 7zG's dialog, and OK unpacks the folder again. 19 of 19.
  The older checks are unchanged by all this: window 16 of 16, raw call 11 of 11.
- Unit tests: `jaild-policy` (the shipped class adds exactly those six calls and has its
  row; a need with no row refuses), `jaild` (`a_forking_class_needs_a_memory_limit_under_
  the_policys_ceiling`), `portcullisd` (`launch_rctl_tests`), `peregrinus-runtime`
  (`child_start_tests`), `peregrinus-pack`. The jaild, portcullisd and runtime tests do
  not build on a Linux host; they were built for FreeBSD and run in the guest.

**Found on the way.**

- **A library built with the tree's cross-link setup has its own, empty `environ`.**
  `.cargo/config.toml` and `scripts/cloud-vm.sh env` add the C start file (`Scrt1.o`) to
  every link, a `cdylib`'s too, and rustc's export list then makes that file's `environ`
  local to the library. Nothing sets it. In `libperegrinus.so` the engine's `CreateProcess`
  walked it and crashed; Rust's `std::env::vars` and a `Command`'s inherited environment
  read the same empty copy (`getenv` and `setenv` go through libc and are right). Fixed
  for the engine in Vaahana PR 170 (it asks the dynamic linker for the program's `environ`;
  the same PR hands the parent's command line to the library and reaps left children). The
  link itself was fixed on 2026-12-27: `.cargo/config.toml` names
  `scripts/cross-link/rust-lld` as the linker, a wrapper that runs the real rust-lld and
  leaves the start file out of a `-shared` link, so a library's `environ` is the program's.
  `scripts/cross-link-vm-check.sh` builds a probe library both ways and runs it in a guest
  (through the plain linker the library sees no environment: that is the control). A
  library built before that date, or with `-C linker=rust-lld` given by hand, still has
  the fault.
- **The memory limit is not a hard ceiling: an app is ended within about a second of
  passing it.** The kernel enforces `memoryuse` by looking
  about once a second and killing the process that is over. The hog reached 336 to 848 MiB
  under a 256 MiB limit in this (slow, emulated) guest before it was ended (848 is the most
  seen in about ten runs; the check prints the figure each time); on real
  hardware a program can touch far more in a second. It bounds what a runaway app costs
  over time, not at an instant, and it counts resident memory only (not swap). A hard
  limit would be `vmemoryuse`, which the engine's large address-space reservations rule
  out today. Background apps' limits have the same property.
  Measured under KVM on 2026-12-27 (girivs-ubuntu, 4 vCPU): the same program touched all
  1024 MiB and exited normally in 7 of 7 runs of about 0.17 s; the limit only ends a program
  that stays over it for about a second. A `swapuse:deny` rule added by hand denied the
  allocation at once and the Windows program saw an ordinary out-of-memory error. The row
  in docs/HANDOFF.md has the numbers. Built the same day: with `[resource_control]
  commit_percent` in the machine's jaild policy, jaild adds `swapuse:deny` at that share of
  the memory limit when it makes the jail. At 100 the spawn check's program is refused
  memory at 208 MiB (`ERROR_NOT_ENOUGH_MEMORY`) and exits by itself; the check sets the
  value for its run and fails without it.
  It is a mechanism that is off until a machine's policy sets it. What code review asked
  to know first, as tested on 2026-12-27 in the cloud amd64 guest
  (`scripts/commit-limit-vm-check.sh`, 9 checks, asks the kernel directly with a jail made
  by hand; the rest by running existing checks with the value set to 100):
  1. What `swapuse` counts. Heap and shared memory objects: counted, and refused at the
     limit. Pages of a file on a tmpfs: **not counted** (512 MiB written under a 256 MiB
     limit). An app jail's `/atrium` is a tmpfs, root-owned; that an app cannot write
     there was read from the code, not tried. A service's tmpfs volume has its own size
     cap. So a writable tmpfs is memory outside the limit, bounded by the mount's size.
  2. Fork needs the parent's private memory a second time: a native program holding
     96 MiB of heap (170 MiB reserved) is refused `fork` under 256 MiB and given it under
     512. `posix_spawn` is not affected, and that is how the Windows engine starts
     programs (the 7-Zip File Manager check, which starts `7zG.exe`, passes with the rule).
  3. A native Rust program reserves more than it touches: 64 MiB of heap in use read as
     129 MiB of `swapuse` (about 23 MiB of that before it allocates anything), so at 100
     the probe was refused at 160 MiB of a 256 MiB limit. Refused, it aborts (signal 6,
     "memory allocation of N bytes failed") unless it asks with `try_reserve`. The image
     decoder's workers (256 MiB) pass their check, 16 of 16, at 100. The background-app
     check could not run in this guest (its `_ostiarius` uid is taken by another
     account), so no background app has run with the rule.
  4. The commit limit is fixed at the jail's permanent memory limit and does not follow
     when memfed lowers `memoryuse` (SetRctl only matches `memoryuse`; unit test). It is
     an upper cap: below it, a jail whose `memoryuse` was lowered is still ended late.
  5. jaild restarted while a limited jail was alive: the jail kept running with the same
     three rules (`memoryuse`, `swapuse`, `maxproc`), none doubled, none lost.
  What follows: 100 fits the Windows lane (about 45 MiB reserved per process before use)
  but is tight for native programs, and any program that forks with a large heap needs
  twice its size, so one percentage for every class is a blunt tool. Built the same day
  (Shankar: per-class value): `[class_commit_percent]` in `etc/jaild.policy.toml` gives a
  system call class its own share, and ships with `windows = 100` and
  `windows-spawn = 100`. It says how much, not whether: only a machine whose
  `[resource_control]` sets `commit_percent` gives any jail a commit limit. A class row
  can only lower the share: the smaller of it and the machine's value applies, because a
  manifest can name some classes (`windows` is one) without consent and must not gain
  commit that way. A class with no row, and a jail made with no system call class at
  all, takes the machine's value. A row whose name is no sysfil profile stops the policy
  from loading. With the machine at 200 in the cloud guest, the
  spawn check's jails got `swapuse:deny` equal to their limit (the 256 MiB program is
  refused at 208 MiB) and an image decoder worker's 256 MiB jail got 512 MiB. No machine
  sets `commit_percent` yet. Under KVM on girivs-ubuntu the same day (main 67f1d79c,
  kernel.atrium f5c60bc84, 4 vCPU, 4 GiB, machine at 200): spawn check 20 of 20, the
  256 MiB program refused at 208 MiB in 0.1 s in 4 of 4 launches (it took all 1024 MiB
  there without the rule); `scripts/commit-limit-vm-check.sh` 9 of 9;
  `scripts/vm-background-check.sh` 33 of 33 with its 96 MiB jails at `swapuse:deny=192M`.
  An app cannot fill its `/atrium` tmpfs to dodge the count: the mount is 1 MiB,
  root-owned 0755, and a create as the app's uid inside the jail fails with EACCES.
  One fault showed there and in the cloud guest: a refused program did not leave by its
  own `ExitProcess` code. The program and the runtime draw on one budget, and a program
  refused at the very end of it left the runtime nothing: after a `VirtualAlloc` refusal
  four launches of five died on a jemalloc assertion (`Failed assertion: "ret"`; this
  16.0-CURRENT libc has jemalloc's assertions on, a production libc would return NULL and
  Rust would abort on the allocation error all the same), and after a `HeapAlloc` refusal
  every launch ended with the loader's `Out of memory`. Fixed in the engine (Vaahana PR
  176, `rt/win/host.rs`): on FreeBSD the runtime holds 16 MiB back, the program gets
  writable memory only while that spare is held, a refusal hands it to the runtime, and
  the program's next request takes it back or is refused too. The shims' `malloc` for the
  program asks the same gate. So a Windows process is refused 16 MiB short of its commit
  limit. The size is measured: after the handover the runtime maps 7.3 to 11.3 MiB on the
  way out (the loader's allocator, a thread stack, allocator extents for threads that
  allocate for the first time). The spawn check's checks 21 and 22 launch a program
  refused through `VirtualAlloc` and one refused through `HeapAlloc` five times each and
  want the program's own exit code every time; on the engine before the fix both fail.
  Two things about the kernel came out of it, both true for every app under the rule:
  - An anonymous `mmap` refused by `swapuse:deny` fails with EINVAL, not ENOMEM.
  - **Freeing the low part of a run of adjacent anonymous mappings gives nothing back to
    the limit.** In a jail at `swapuse:deny=256M`, a program mapped 1 MiB blocks until
    refused (233), unmapped the 100 lowest and could then map none; unmapping the highest
    16 gave 16 back, and a mapping the kernel had not merged with its neighbours
    (`MAP_NOCORE`) gave all of itself back (which is how the spare is mapped). So a
    long-running program that frees memory out of order loses budget for good until the
    whole run goes. This has to be understood in the kernel, or fixed there, before
    `commit_percent` is set on any machine (probe: `scripts/commit-limit/unmap-credit.c`;
    not yet a gate).
    Cause, from `vm_map_entry_delete` (`sys/vm/vm_map.c`, stock FreeBSD): adjacent
    anonymous mappings coalesce into one object that carries the swap charge, and the
    charge is given back only when the object's tail is unmapped or the object dies.
    A candidate kernel patch: for an object with one mapping, credit any removed range.
    Not started (Shankar's call).
  - **Freed heap is never given back either** (cloud guest, 2026-12-27,
    `scripts/commit-limit/heap-credit.c` in a jail at `swapuse:deny=256M`): a native
    program grew its heap to 150 MiB with `malloc`, freed all of it, and 15 s later the
    jail's `swapuse` had not moved (195 MiB) and 150 MiB asked of the kernel directly
    was refused; the heap itself could be grown again. The same with
    `MALLOC_CONF=retain:false`, with decay times of 0, and with both (179 to 195 MiB
    throughout). So under this rule `swapuse` bounds the most a program has ever
    reserved, not what it uses now. With the allocator giving memory back by `munmap`
    (`retain:false`) the unmap gap above still keeps the charge, so whether the kernel
    patch plus that setting would be enough can only be tested with the patch; with the
    default allocator the patch alone is not enough.
- **A child nobody waits for stayed in the process table.** The File Manager starts
  `7zG.exe` and closes its handles at once; the engine then had no way to wait for it, and
  each ended child stayed a zombie until the File Manager quit, counting against `maxproc`:
  64 Adds and the app could start nothing more. Fixed in Vaahana: such children are reaped
  before the next `CreateProcess` and on each process-handle close, so at most the ones that
  ended since the last start are in the table (the check allows one).
- `jaild.policy.toml` on a machine must have `[resource_control] allow_rctl = true` for any
  such launch (`deploy-portcullis.sh` keeps the machine's own value); with it off jaild
  refuses the jail (`rctl.disabled`), which is the right failure.
- `portcullis launch --no-prompt` skips the consent question, so the earlier gates (which
  run as root) never exercised it; the spawn check launches without it. Who may send it
  is portcullisd's decision, not the command's (`portcullis-policy`'s `launch_gate`): root
  on the host, or a person once root has made `/etc/atrium/developer-mode`; a jailed app
  never, and never for a capability only the system grants. The check asserts the refusal
  for a person.
- `peregrinus.toml`'s own `[limits] max_processes = 1` is not enforced by anything and is
  now untrue for these bundles.
- Starting a child takes about a second in this guest (a new engine each time); 63 children
  took 72 s. Not a product number.
- frescod's headless picture is not redrawn when a client's window goes away until the next
  input arrives (the Add dialog stayed in the picture after 7zG left).

Not done: a `noexec` home for the class (§10.11); a hard memory wall; a child started
through a path outside the two folders (refused, no use case yet); `ShellExecute` of a
document (it would need Monstrator, not a child process).

### 10.15 A second real application: AkelPad (as built 2026-12-26)

AkelPad 4.9.8 (x64, unmodified, BSD licence; the test subject is fetched by whoever runs
the check, not shipped) is a text editor: a multi-line edit control of its own, menus,
accelerators, the common file dialogs with the program's hook, settings in the registry.
It runs as an installed app in the plain `windows` class: one process, no memory limit,
no consent item beyond the launch.

`scripts/peregrinus-akelpad-vm-check.sh`, 15 of 15 in the cloud amd64 guest (14 of 14
before the Alt+F4 check below was added): published in a signed catalog and installed by opifexd with the program unchanged;
its window and menu bar on frescod's screen; typed keys appear as text; Ctrl+S brings up
the engine's Save dialog, a bare name typed there lands as `Documents/note.txt` in the
app's own data with the typed text, and nowhere else; nothing is written into the
installed program; File > Exit ends it with exit code 0; after a relaunch Ctrl+O and the
file's Windows path show the text again (through `C:\Users\user`, below); Esc (the editor's key for Exit) ends that run
with 0; no call refused by the filter in either run. Pictures: project files
`peregrinus/akelpad/`.

What it took:

- **`shm_unlink` moved from `windows-spawn` to `windows`.** One program alone makes and
  removes a named shared memory object (AkelPad at start, through a Windows named
  object); the plain class refused the removal and the name stayed. The reasoning of
  §10.14 holds unchanged (names are per jail; `peregrinus-spawn-vm-check.sh` asserts it),
  and `windows-spawn` includes `windows`.
- **Vaahana PR 171 (merged, main fcebafa), two faults in its file dialogs.** A dialog for which the
  program names no folder started in the current one, which for a bundle is the program's
  own read-only folder: Save there made AkelPad ask for "Administrator permission". It
  now starts in Documents (else the home) when the current folder cannot be written. And
  the dialog's Up button had the id Windows gives the places bar (0x4A0); AkelPad's hook
  stretches that control to the dialog's height, so the button covered Save and Cancel.

Two follow-ups (Vaahana branch `claude/home-shown-as`, PR 172):

- **The home is shown as `C:\Users\user`.** The Save dialog read
  `C:\nonexistent\Documents`: the engine shows the jail's path behind `C:`, and an app's
  home is `/nonexistent` (§10.13). The runtime now passes `VAAHANA_HOME_AS=/Users/user`
  and the engine's one path mapping applies it both ways: a path under the home is handed
  to the program under that name, and that name, in any letter case, leads back to the
  home. The files do not move, the jail's home does not change, and no native app is
  touched. The name is the same for every app and person, so it tells the program nothing
  it did not know (it never saw the person's account name, and still does not). The real
  path still works if a program has it stored. The name matches whole folder names only
  (`C:\Users\userX` is another folder), a path too long to rewrite is refused and not cut,
  and a real `/Users/user` in a jail would be hidden behind it (no bundle jail has one). A
  program the app starts is a new launcher process and gets the same name. The check opens the saved file as
  `c:\users\user\documents\note.txt` and the 7-Zip File Manager check passes unchanged
  (19 of 19).
- **A Windows program had an empty environment.** Found by the check above for a started
  program: `USERPROFILE` came back empty. The engine's C code read `environ` directly, and
  in `libperegrinus.so` that is the library's private copy that nothing sets (the cross-link
  fault in §10.14), so `GetEnvironmentVariable`, `GetEnvironmentStrings` and the C runtime's
  own table had nothing: no `USERPROFILE`, `APPDATA` or `TEMP` for any Windows program on
  Atrium, started or not. Programs fell back to their own folder or to nothing. The engine
  now asks the dynamic linker for the program's `environ` on every read. The spawn check
  (20 checks) runs Vaahana's `winhomeas.exe` as a started program and expects its profile
  folder to read `C:\Users\user` and its file to be in the app's own data. Now that the
  environment is real, the check also lists the names in it and fails on any outside a
  fixed list: the six portcullisd gives every app (`HOME`, `SHELL`, `USER`, `PATH`, `TERM`,
  `ATRIUM_APP_DATA`) and the engine's 28 fixed Windows names. The engine's own `VAAHANA_*`
  settings, the bridge's socket path among them, are not shown to the program. With the
  variables present the 7-Zip File Manager's start varied more in the emulated guest (once
  over the check's fixed 12 s), so that check now waits for the window, up to 60 s, and
  prints the time.
- **Alt+F4 closes the window.** With the keyboard in a control of the program's own (the
  editor's text area) the engine's default window procedure asked that control to close,
  and nothing happened. It now asks the top-level window. The check ends its third run
  that way.

Found and not changed:

- AkelPad names its own folder as the start of its Open dialog, so after a relaunch the
  person has to walk to Documents. That is the program's choice (it would remember the
  last folder if its settings said so), not the engine's.
- frescod's headless picture can lag a second or two behind a burst of keys: the check
  waits 5 s before the picture of the typed text.

### 10.16 The network for a Windows app (first step as built 2026-12-27)

A Windows class says how a program runs, not what it reaches. A manifest that names
`windows` or `windows-spawn` and has a `network` capability other than `none` used to get
the named class alone, which has no socket families, so no Windows app could use the
network. Now:

- `etc/jaild.policy.toml` has `windows-networked` and `windows-spawn-networked`: the
  Windows class plus `networked-sockets`, with `need:network`
  ([jail-sysfil.md §5.4](jail-sysfil.md)). `networked-sockets` is the part of `networked`
  that is the network itself: the socket families, the interface ioctls and the socket
  options, and no system call. `windows-spawn-networked` has the same
  ceilings row as `windows-spawn`.
- A manifest does not name them. `portcullis_jail::sysfil_class` picks the variant when
  the manifest names a Windows class and has the network capability; the person is asked
  for the network as for any app, and for "start other programs" as before. jaild gives
  the variant only to a jail that has a network, whoever asks.
- `peregrinus-pack app --network none|loopback|full` writes the capability.
- What it does not add (code review, 2026-12-27): the rest of `networked`. That class
  also carries `pdfork` and `setsid` (for the fetchers' libcasper) and the kernel module
  queries (`modfind`, `kldstat` and the like). With them a Windows app that asked only
  for the network could have made a process with no memory limit, which is the condition
  `windows-spawn` exists to enforce, and could have learned which modules are loaded.
  A profile that allows no system call is such a part and not a class: jaild refuses a
  jail that names one (`sysfil.part`), so no manifest gets `networked-sockets` by name.
  `windows-networked` has exactly the system calls of `windows`;
  `windows-spawn-networked` exactly those of `windows-spawn`. The other `networked` apps
  keep the module queries for now; narrowing that is a question for that class.
- jaild sets up a jail's interfaces with `ifconfig -n -j`: `ifconfig` runs inside the
  jail, under its filter, and without `-n` asks which modules are loaded and tries to
  load one. A jail can load nothing, so nothing is lost, and the class need not allow
  the questions.

Checked in the cloud amd64 guest (`scripts/peregrinus-spawn-vm-check.sh`, now 25
checks; `WINSOCK` = Vaahana's `tests/windows/winsock.exe`): with `network = "loopback"`
the Windows Sockets test passes 60 of 60 inside the jail (TCP and UDP over the jail's own
loopback, name lookups, select, events); the same program without the capability gets no
socket (33 checks fail, the kernel logs `denied family inet`). With `network = "full"`
the same test passes 60 of 60 in a routed jail (its own stack and address, pf between it
and the host; pf's Atrium rules do load on `kernel.atrium` for amd64), and no call of
the jail's setup is refused by the filter. Thirty more launches, fifteen of each kind,
all passed in full. jaild's tests cover the refusal of the class for a jail without a
network.

One engine fault came out: on FreeBSD a datagram socket's pending error (a port
unreachable) fired FD_READ without its error code, because FreeBSD's poll reports that
as readable, not POLLERR. And FreeBSD now and then ends a non-blocking loopback connect
inside the call, made or refused, where Windows always answers "would block" and then
reports through FD_CONNECT; about one launch in ten lost that event. Both fixed in
Vaahana (PR 177).

Reaching outside the machine (2026-12-27; spawn check now 28, `WINFETCH` = Vaahana's
`tests/windows/winfetch.exe`): with `network = "full"` a Windows program in its jail looks
up a public name and downloads 300 000 fresh random bytes from a server outside the guest,
and the sum matches; the machine it runs on stays out of reach (its sshd answers the guest
itself, and is silent to the app). With `network = "loopback"` the same steps look nothing
up, get "network unreachable", and the server sees no request.

Five more engine faults came out (Vaahana PR 178): a failed non-blocking connect's error
was used up by the runtime, so the program's own `getsockopt(SO_ERROR)` said the connect
had worked; `WSAPoll` on a non-blocking connect hung, and about one time in six called a
refused one made; a socket whose connect was refused could not connect again, which
Windows allows; and PR 177 had made a connect with no
route wait instead of failing in the call.

Not done yet: HTTPS for programs that leave it to Windows (§10.17); IPv6 from a routed jail.

### 10.17 A real networked Windows app: curl (as built 2026-12-27)

`scripts/peregrinus-curl-vm-check.sh` runs an unmodified curl 8.24.0 for Windows
(conda-forge's build, with its own libssh2, OpenSSL, zlib, libpsl and ICU) as signed,
installed apps of the `windows-networked` class: one process, no memory limit, no files,
no graphics. In the cloud amd64 guest, 15 of 15:

- HTTP and SFTP downloads from servers outside the guest arrive byte for byte. For SFTP the
  program checks the server's key and signs in with one of its own; with another key
  expected it refuses before signing in.
- The machine the app runs on stays out of reach, and with `network = "loopback"` the
  download fails and the server sees no request. The filter refuses none of its calls.

The guest holds a key to the test's SFTP server on the host, so that server is closed to all
but the download, and the check proves it: an unprivileged user in a chroot with the one file,
read-only, no forwarding of any kind, fresh keys and a random port each run, and no copy of
the key left in the guest or on the host afterwards.

The engine lacked one call, `_wsopen_s` (Vaahana PR 179).

Two things it showed:

- **HTTPS does not work with this build.** It leaves TLS to Windows (Schannel), and the
  engine answers that there are no credentials (`sspi.rs`). Programs that bring their own
  TLS library are not affected by that. §10.18 adds it.
- An app starts in the root of its bundle, not in the program's folder (`/guest`), so a
  relative file name on its command line is not found there. On Windows a shortcut usually
  starts a program in its own folder.

### 10.18 HTTPS for programs that leave it to Windows (steps 1 and 2 built 2026-12-27)

Status: designed, reviewed and accepted by Shankar on 2026-12-27. Steps 1 and 2 are
built; what was built and how it was checked is at the end of this section. Step 3 is not.

**The gap.** Windows programs get TLS in one of three ways: they bring a library of their own
(OpenSSL, NSS), they call Windows' TLS package (Schannel, through SSPI), or they call a Windows
HTTP client (WinHTTP, WinINet) that does it for them. Today only the first can work. Schannel
answers "no credentials" (`sspi.rs`), WinHTTP can't open a session, the certificate stores are
empty (`trust.rs`). All of them fail closed, and that must stay true at every step.

**Decision proposed: the engine implements Schannel's client side on rustls with `ring`**, the
one TLS stack Atrium uses ([../TLS.md](../TLS.md)), from its published interface.

#### Where it runs

In the engine library, so in the app's own process and jail. No service sees an app's traffic,
its keys or its list of sites, and a fault in the TLS code gives an attacker what that app
already had. It needs no new syscall, socket, device or class. The session keys are the app's
own, as with a program that brings OpenSSL; Arca is not involved.

Rejected: a shared TLS service (it would hold every app's plaintext, and is a new way from one
app to the next); `webpki-roots` built into the engine (it goes stale with the runtime and
ignores a root the machine has removed).

#### Whose trust store

The machine's: `/etc/ssl/cert.pem`, which `certctl` makes and TLS.md names as the one system
store. An app jail doesn't have that file today; each native bundle ships a copy of its own.

Proposed: every app jail with `network = "full"` gets that one file mounted read-only at
`/etc/ssl/cert.pem`, unless the signed bundle has an `etc/ssl` of its own. It comes with the
network and is not a capability: the file is public, so there is nothing to consent to. This is
not for Windows alone: it is the "one system root store" step of TLS.md (gap 4) for all apps.

- A mount and not a copy in the overlay, so that a root the machine removes is gone at the
  app's next start, and nothing the app can write is read as the machine's trust.
- `cert.pem` may be a link (a package can provide it). The resolved file is what gets mounted;
  it must be a regular file that only root can write, and jaild's mount list decides which
  resolved places are allowed.
- The engine caps the file's size and the number of roots before it parses. If it is missing,
  empty, unreadable or over the cap, every verification fails. No fallback list.
- A program can trust more for itself (its own CA file, a store in memory). That widens its
  own trust only. `CertAddCertificateContextToStore` on the machine's stores is refused.

#### What a program gets

| Windows call | Behaviour |
|---|---|
| `AcquireCredentialsHandle` for Schannel, client side | Works with `SCH_CREDENTIALS` and the older `SCHANNEL_CRED`. TLS 1.2 and 1.3 only. A program that allows only older versions, or only ciphers rustls lacks, is refused |
| `InitializeSecurityContext`, `EncryptMessage`, `DecryptMessage`, `QueryContextAttributes`, shutdown | The full client flow with ALPN and server name. Records may arrive in any split |
| Server certificate, automatic checking (Schannel's default) | Chain, dates, purpose and host name are checked inside the handshake, by rustls-webpki against the machine's roots. A failure ends the handshake with Windows' code for it |
| Server certificate, manual checking (the program asked to do it) | Refused in step 1, when the program asks for its credentials (`SEC_E_UNSUPPORTED_FUNCTION`), so no handshake completes unchecked. Step 2 allows it, once the calls such a program checks with are real. Until then .NET's HTTPS, `curl --cacert` and `curl -k` don't work |
| Server side, client certificates, Kerberos, NTLM | Refused, as today. Client keys belong in Arca and need a design of their own |

Two choices that differ from Windows:

- **No host name given, automatic checking: refused.** Windows then checks the chain and not
  the name.
- **Revocation is not looked up, even for a program that insists.** Atrium has no revocation
  service yet (TLS.md gap 1), for any app, so nothing can answer. Windows fails when a program
  asks for the check without allowing it to be skipped and it can't be done. The reviewer
  suggested refusing such programs, or saying why not. Why not: that is how curl asks by
  default (its "best effort" mode is an option one has to turn on), so refusing would refuse
  every site to a plain `curl https://...`. Step 1 goes on and logs one line per process. In
  step 2 the chain calls say "revocation status unknown", which is the truth, and the program
  decides. When Atrium gets a revocation source, both use it.
- **A stapled answer counts.** If the server itself sends an OCSP answer that marks its
  certificate revoked, the handshake is refused. The answer is read under a size limit, and is
  used only to refuse, never as a reason to accept.

#### Rules for the code

- Everything from the program (buffer lists, lengths, handles) and from the server is hostile.
  Handles are an index and a generation in a table, never a pointer. Buffer lists are bounded.
  Guest memory is read and written only through the checked helpers.
- The engine cuts the stream into records itself and gives rustls one whole record at a time. A
  declared length above the protocol's limit is refused before anything is buffered.
- Plaintext reaches the program only from a record that rustls has authenticated. A broken
  record ends the context, and every later call on it fails.
- One lock per context; a context used from two threads can't mix up its records.
- A connection cut without `close_notify` is never reported as a clean end.
- rustls may owe a small message of its own (a key update). `SecPkgContext_StreamSizes`
  reserves room for it in the trailer, so `EncryptMessage` never writes past what it announced.
- No key log, no early data, no session tickets on disk. No path answers "verified" without a
  verification. A certificate call that isn't implemented fails, and also writes a failing
  result (`CERT_E_UNTRUSTEDROOT`) into the caller's status structure: many programs clear
  `dwError` first and look only there, so a failure that leaves it alone would read as "fine".
- rustls 0.23.49 or later (0.23.46 fixed four advisories) and rustls-webpki 0.103.17 or later,
  behind an engine feature. `scripts/licence-audit.py` must pass on the runtime crate.

#### Steps, each reviewed on its own

1. **Schannel with automatic checking, and the trust store mount.** curl's HTTPS works.
2. **The certificate calls**: open and list the machine's ROOT store, build and judge a chain,
   the SSL policy with its host name, a program's own roots. This serves programs that check for
   themselves, and those that bring OpenSSL but read their roots from Windows.
3. **WinHTTP, then WinINet**, on the same TLS core. Many ordinary Windows programs use only
   these (updaters, development tools). They are an HTTP client each, so they get their own
   design and their own decision: §10.19.

#### What proves step 1

- A Windows test program against a test server on the host: the wrong name, an expired
  certificate, an unknown issuer, a self-signed one, a certificate not meant for servers, and
  TLS 1.1 only are each refused, with the code Windows gives. A right one passes beside each.
- The stream arriving one byte at a time and several records in one read; a changed byte in a
  record; an oversized record; a cut without `close_notify`; a key update from the server;
  random buffer lists and stale handles. The record cutter is fuzzed.
- With the trust store absent, empty or over the size cap, a site with a good certificate is
  refused. With `cert.pem` a link, the jail sees the resolved file.
- Names: the server name is sent; an address against a certificate for a name and the reverse;
  `*.a.b` fits neither `a.b` nor `x.y.a.b`; name constraints hold. A program that turns the
  name check off gets that, for itself only, and it is logged.
- Weak chains: SHA-1 signatures, RSA of 1024 bits and a chain over the depth limit are refused.
- The server asks to renegotiate, asks for a client certificate, or cuts the connection in the
  middle of the handshake: each ends in a clean error. So does a context used after
  `DeleteSecurityContext`.
- Manual checking is refused, and every certificate call that fails leaves a failing status in
  a structure the test cleared first. A stapled "revoked" is refused.
- In the jail, the curl check gains HTTPS: a page byte for byte from a server whose root the
  guest trusts, and a refusal once that root is taken out. A real public site is one more check,
  shown but not counted, since it depends on the network.
- An app can't write to the mounted store; an app without a network doesn't have it; a bundle
  with its own `etc/ssl` keeps it.

#### Step 1 as built

- **Engine** (Vaahana PR 180, merged as 842db8c8; feature `win-tls`): crate `vaahana-tls` (no unsafe code) holds
  the TLS session, the record cutter, the roots under their caps (4 MiB, 2000 certificates) and
  the reading of a stapled answer. `rt/win/schannel.rs` puts Windows' calls over it. `trust.rs`:
  the chain and policy calls fail and write a failing status.
- **The program can't choose the store**: the engine as a library always reads the machine's
  file (`VAAHANA_CA_FILE` is for the `vaahana-x86` test program, taken before the guest runs).
  At most 1024 contexts are open at once.
- **TLS 1.3 needs `SCH_CREDENTIALS`**, as on Windows; the older `SCHANNEL_CRED` gets TLS 1.2.
- **Trust store**: `portcullis-mounts`, `trust_store.rs`, for apps (their setup run too) and
  one-shot workers with `network = "full"`. The machine's file must be root's, writable by root
  alone, at most 4 MiB and, with links resolved, either `/etc/ssl/cert.pem` or
  `/usr/local/share/certs/ca-root-nss.crt`. Otherwise the app starts without a store and
  portcullisd logs it, and the published copy goes too, so running apps lose it as well. A
  store that is missing, empty or cut short is read a second time 200 ms later first, so that a
  tool rewriting it in place doesn't cause that.
- **A folder is mounted, not the file** (a change from the design above). A jail's root is a
  unionfs, which makes a new vnode for a file at every lookup, so a mount on a file there is
  listed and never crossed: the app read the empty placeholder. portcullisd keeps
  `/var/run/atrium/ssl`, root's, with only `cert.pem` in it, compares it with the machine's
  file before each launch with a network, and replaces it whole when they differ. That folder
  is mounted read-only at `/etc/ssl`, and is the one place added to jaild's mount list. An app
  that is running sees a changed store once another such app starts.
- **Checks**: the test program `tests/windows/winschan.c` with `schan_check.py`, and the
  session tests, in Vaahana, on Linux. Here `scripts/trust-store-vm-check.sh` (13, the mount
  with native apps) and `scripts/peregrinus-curl-vm-check.sh` (19, the unmodified curl for
  Windows over HTTPS in its jail: right, wrong name, root taken out). A real public site was
  reached only through a cloud gateway that signs with its own root: refused in the guest, as
  it should be, and downloaded on Linux with that root in the store.
- **Limits**: curl's `-w`, `--cacert` and `-k`, and .NET's HTTPS, wait for step 2. No post-quantum key exchange with `ring` (TLS.md gap 6). arm64 stays on its older engine.

#### Step 2 as built

- **Engine** (Vaahana main `2f658652`, PR 181; `rt/win/certs.rs` over `vaahana-tls`): stores in memory, from a
  file or a blob; the machine's ROOT store, which can be read and not changed; certificates,
  their names, extensions and properties; `CertGetCertificateChain` and the SSL policy with its
  host name. Every certificate, chain and store a program gets is a copy: what it writes there
  changes no answer, and an address it makes up is only a key that isn't in a table.
- **A program's own roots** count for the chains it asks for with them, and nowhere else. The
  machine's store, automatic checking and other programs don't see them.
- **Withdrawn certificates**: a program that asks gets "unknown, offline". curl then refuses
  unless told `--ssl-no-revoke` or `--ssl-revoke-best-effort`; .NET doesn't ask by default.
- **Manual checking** is allowed, per credential or per connection. The server's handshake
  signature is still verified and a stapled "revoked" still refused, a session is never resumed
  into another check, and one line per process says that the program checks for itself.
- **.NET 8** (a self-contained program) runs and does HTTPS with its default check, a callback
  or its own root. It needed more than certificates: managed libraries loaded as data; the
  unwinder telling where registers were saved, which its garbage collector writes to; handlers
  left by a jump of the program's own; and overlapped sockets with completion ports, which
  were missing (such calls used to block). Known gap: for an exception nothing catches it
  prints "Stack overflow." and not the exception.
- No new system call, class, device, mount or service.
- **Checked** in the cloud guest (amd64): `scripts/peregrinus-curl-vm-check.sh` 22 checks (its
  own root file accepted, a stranger's refused, the withdrawal question answered "unknown"), and
  three more with `DOTNET_WIN`: a .NET 8 program (source in `scripts/peregrinus-dotnet/`) downloads
  with its own root and refuses a stranger's and the machine's. Spawn check 28,
  7-Zip 19, AkelPad 15 (with the interface font in the guest, which §12's drawing needs). In Vaahana: 112 certificate and 96 TLS checks, `winiocp`, `winseh`.
- **Open**: once in 50 jailed runs, beside a compiler, the sockets test's `WSAPoll` missed a
  refused connection and SO_ERROR read 0. The test then printed neither the answer nor the
  events; it does now. Not a connection that reached itself: 0 of 7,170 in the guest.

### 10.19 WinHTTP and WinINet (HTTPS step 3, built 2026-12-28)

Status: accepted by Shankar 2026-12-28. Both parts are built, see "As built" below.

**The gap.** WinHTTP and WinINet are Windows' own HTTP clients. A program that uses them hands
Windows an address and gets the answer back; it never opens a socket itself. Today `WinHttpOpen`
fails and WinINet isn't there, so such a program reports that it is offline.

**Who uses them.** The import tables of 25 published Windows packages (2026-12-28):

| Library | Found in | Calls |
|---|---|---|
| WinHTTP, for requests | libgit2, Microsoft's C++ REST SDK, the Azure and AWS C++ SDKs (as pyarrow ships them), Chromium's embedded library, .NET's optional `WinHttpHandler` (wxWidgets too, loaded by name) | the same 12 to 20 calls |
| WinHTTP, only to ask for the proxy | Qt 6 (two builds) | `WinHttpOpen` and the proxy calls |
| WinINet | WinSparkle (a common updater), the AWS SDK, the NSIS installer maker | 21 calls between them |
| urlmon | an Electron installer | `URLDownloadToFileW` |

No package in the sample used WinHTTP's WebSockets or its own cookie calls. The sample is what
the package registries offer; installers and closed programs are not in it.

**What this does not give.** Sign-in windows (§10.18 named them, wrongly): those are an embedded
browser (WebView2, MSHTML), which is a separate question. Nor the COM objects over these
libraries (`WinHttp.WinHttpRequest.5.1`, `MSXML2.XMLHTTP`): they stay "not registered".

**Decision proposed: one small HTTP/1.1 client in the engine, on step 1's TLS core, with WinHTTP
over it first (3a) and WinINet and `URLDownloadToFile` over it next (3b).**

#### Where it runs

As §10.18: in the engine, in the app's own process and jail. No service sees the traffic. No new
system call, class, device, mount or service. An app without a network still has none.

- `vaahana-http`: a crate with no unsafe code and no sockets. Bytes go in and out of buffers, as
  in `vaahana-tls`. It holds addresses, headers, body framing, redirects and cookies. It starts
  from our own bounded reader in `navigator-fetch/src/http.rs`. The only library it adds is
  `miniz_oxide` (MIT, Zlib or Apache-2.0), which is in Vaahana's tree already.
- `rt/win/winhttp.rs` and `rt/win/wininet.rs`: Windows' calls, handles and notices over it.

Rejected: a shared download service (it would hold every app's traffic, and is a new way from
one app to the next); an existing Rust client (hyper, reqwest, ureq: each brings its own ideas of
redirects, cookies, connection reuse and threads, where here the program has to see and steer
each stage).

#### What a program gets

| Windows feature | Behaviour |
|---|---|
| Sessions, connections, requests; headers; bodies of known length or in chunks | Works, blocking or with notices (`WINHTTP_FLAG_ASYNC`, `INTERNET_FLAG_ASYNC`) |
| HTTP version | HTTP/1.1. A program may ask for HTTP/2 or 3, is given HTTP/1.1 and told so, as when a server lacks them. One that insists on HTTP/2 fails |
| Server certificate | Checked by default in the handshake, by step 1's code against the machine's roots. The certificate can be read afterwards |
| Turning a check off (`SECURITY_FLAG_IGNORE_*`) | Honoured for that request alone, and only for the fault named: ignoring a wrong name doesn't allow an unknown issuer. One line per process says so. This is what steps 1 and 2 already allow a program to do to itself |
| "Check for withdrawal" | As step 1's automatic check: not looked up, one line per process says so. A stapled "revoked" is refused |
| Redirects | Followed, 10 at most, to `http` and `https` only. From `https` down to `http` only if the program asked for that |
| Compressed answers | gzip and deflate, only if the program asked. Decoded as it reads |
| Password (Basic) | Sent only once the program sets it and only to the server that asked. Over plain `http` too, as on Windows |
| Kerberos, NTLM, Digest, "log on as the current user", client certificates, passport | Refused. The program can still read which schemes the server offered. Client keys belong in Arca |
| Proxy | "No proxy" is the answer to every question about the machine's setting, which is true. So the default, "none" and "automatic" access types of `WinHttpOpen` all go direct. A proxy that the program names itself is **refused** in 3a, never skipped: going direct would undo what the program asked for. It can be added when an app needs it |
| Automatic proxy (WPAD, PAC) | A question for one is answered "not found". Honouring it means running JavaScript that the network supplied |
| WebSockets | Refused at first |
| `ftp:` and `gopher:` | Refused |

WinINet, on top of that:

- **No cache.** Every request goes to the server. "Only from the cache" fails as "not found", and
  a seek in an answer fails.
- **Cookies are in memory, one jar per process** (WinHTTP: one per session), gone when it ends.
  Windows keeps WinINet's on disk for all the user's programs. A program that relies on them to
  stay signed in asks again after a restart. If that hurts a real app, its jar could be kept in
  its overlay; no app would ever share another's.
- **No dialogs.** `InternetErrorDlg` answers "cancelled", so nobody is asked to accept a bad
  certificate or to type a password into a window that is not the program's.

#### Notices and threads

This is where most of the risk is: the program gives buffers and a callback, then goes on.

- A blocking call does its work on the program's own thread. With notices, one host thread
  waits on all sockets, and callbacks run on the engine's existing thread pool, never on the host
  thread. Names are looked up off that thread, eight at a time.
- One request's notices come in order and one at a time. A call made inside a callback never calls
  back before it returns.
- A request has at most one read and one write open; a second is refused. So the queue of notices
  has a limit by construction, and **none is ever dropped** (the sound code may drop at 4096).
- Every accepted call ends in exactly one of "complete" or "error", also when the handle is
  closed under it.
- A call's notices use the callback and the context value that were set when the call was
  accepted. Changing either while it runs counts from the next call.
- `HANDLE_CLOSING` is the last notice, after any that is running. Once it is sent the engine
  touches neither the program's buffers nor its context value again.
- A buffer is written only when data is there, on whichever thread, through the checked helpers,
  with no lock held. If the program has freed it, the call ends in an error; memory it has reused
  is its own affair, as on Windows.

#### Rules for the code

- Handles are an index and a generation, with their kind. Closing a session makes its
  connections and requests unusable. Limits: 1024 handles, 256 connections in use, 64 kept idle.
- **Answers are hostile.** Headers 64 KiB at most in all (Windows' default; a program can lower
  it, or raise it to 1 MiB). At most 8 interim (1xx) answers. Chunk headers and trailers are
  bounded. A length is checked before anything is kept, and a body is never kept whole: at most
  64 KiB waits for the program to read.
- **One reading of where a body ends.** Both a length and chunks, two different lengths, a
  folded header, a line that isn't a header, a transfer coding other than `chunked` alone:
  refused, and the connection is not used again. Interim answers, 204, 304 and answers to HEAD
  have no body, whatever length they state. A
  body shorter than announced is an error, never an end. So is an answer without a length on a
  connection cut without `close_notify`.
- **A kept connection** is used again only within its session, for the same scheme, host, port
  and the same set of certificate checks. One made with a check off never serves a request with it on. It must have
  given its whole answer, after the whole request was sent, and have no spare bytes waiting. If it
  dies before the first byte of the next answer, GET and HEAD are tried once more on a new
  connection; nothing else is.
- **Another host after a redirect** (or another port or scheme) doesn't get the first one's
  password, `Authorization` or `Cookie` header, even one the program wrote itself, nor its
  relaxed checks. `Secure` cookies never go to `http`. A 307 or 308 sends the body again only if the engine still has it; else it
  fails.
- Control characters in a verb, host, path or header are refused, so that a name from elsewhere
  can't add a header or a second request. The engine adds `Host`, the length, `Connection` and,
  when asked, `Accept-Encoding`, and nothing that names Atrium, the machine or the person.
- Cookies: 50 a host, 1000 in all, 4 KiB each. `Secure` and `HttpOnly` hold. A cookie
  goes back only to the host that set it, also when it names a wider `Domain`: without a list of
  public suffixes, `evil.co.uk` could otherwise plant one for `bank.co.uk`. The cost is that
  `www.` and `api.` of one site don't share cookies. The usual list is MPL-2.0 data, so adding it
  is a licence decision for later.
- Decoding writes straight into the program's buffer, so a small answer that unpacks to
  gigabytes costs time and no memory. Closing the handle stops it.
- Time limits as Windows' defaults (60 s to connect, 30 s to send and to receive), and each
  covers the whole step: a server that sends a byte a second can't hold the headers for ever.
- An option or flag that isn't known fails and logs its number once. None is accepted silently
  if it asks for more safety than it would get.

#### Steps, each reviewed on its own

1. **3a: `vaahana-http` and WinHTTP**, blocking and with notices.
2. **3b: WinINet and `URLDownloadToFile`** on the same core.

#### What proves it

- `vaahana-http` alone: each refusal above beside a right answer that passes; every answer cut
  at every byte; the parser and the redirect code fuzzed.
- A Windows test program against a hostile test server on the host: the certificate cases of
  step 1; each `IGNORE` flag allows its own fault and no other; a kept connection made with a
  check off is not used with it on; no password or cookie reaches the second host.
- Notices: handles closed at every stage from another thread and from inside that handle's own
  callback, and callbacks and context values changed in between, 10,000 times, counting one ending for each call and one `HANDLE_CLOSING`, last.
- Real, unmodified code in its jail, in `scripts/peregrinus-curl-vm-check.sh`'s setting: libgit2
  clones over HTTPS (blocking), a .NET program with `WinHttpHandler` downloads (notices), and for
  3b WinSparkle reads its list of updates. Each also refuses once the root is taken out.
- The checks of steps 1 and 2 as they are. `scripts/licence-audit.py` on the runtime crate.

#### As built: 3a (Vaahana PR 183, main `2488cc77`)

`crates/vaahana-http`, and in `rt/win/`: `http.rs` (connections and requests), `http_io.rs`
(handles, calls, notices) and `winhttp.rs` (about 40 calls). WinINet is to use the first three.
Defaults were read in Microsoft's own documentation package (`microsoft.windows.sdk.win32docs`),
numbers in its `windows-sys` crate.

Where it differs from the text above, or says more:

- One call at a time runs on a request (above: one read and one write).
- One engine thread polls all the sockets of requests with notices and moves them on. It writes a
  program's buffer only through the checked helpers, under that one request's own lock and no other.
- A request goes out only after the program's callback for "about to send" has returned, and
  a redirect is followed only after the one for "redirect" has. So a program that looks at the certificate
  there can stop the request, and one that writes headers anew for the next server is heard. Such a new
  password or cookie header does go to the new server; the old value never does.
- Closing a session or connection leaves its open requests usable: they hold what they need.
- A time limit covers the whole step for connecting and for the head. For bodies it starts again with
  each piece that moves, as a download may take long.
- With a check turned off, the handshake is followed by the engine's own judgement of the same
  chain, which finds every fault and compares it with the ones the program allowed.
- A 307 or 308 whose body the program wrote in pieces fails with "resend the request".
- An answer that comes before the whole body was sent ends the sending.
- HTTP/2 options are taken and answered "HTTP/1.1 was used"; insisting on it fails.

Three faults of the engine that git's library met, none of them in HTTP:

- A failed host call inside a Win32 call changed the C runtime's `errno`; the clone stopped at its
  end on it.
- To a program running as root, its own files belonged to "Administrators". They are its user's now.
- Hiding a file called `chflags`, which an app jail's filter refuses. Where the runtime keeps no
  file attributes, hiding succeeds and does nothing.

Checked: 17 tests of the crate, one of them 200,000 broken answers read whole and in pieces;
`tests/windows/web_check.py` against its hostile servers, with 10,000 requests closed at every point;
seven deliberate faults in the engine, each caught; the checks of steps 1 and 2;
and in jails `scripts/peregrinus-curl-vm-check.sh` with `DOTNET_WIN` and `GIT2_WIN`
30 of 30.

#### As built: 3b (Vaahana PR 184, main `a0249044`)

`rt/win/wininet.rs` on 3a's connections and handles; what both libraries need of addresses, times,
headers and text is in `http_api.rs`. All calls that programs in the sample use, in their A and W forms,
and `URLDownloadToFile`. Where it says more than the text above:

- A read that needs no waiting is over when it returns and has no notice, as on Windows. WinSparkle
  takes "nothing read" for the end only from such a call and otherwise reads for ever.
- `URLDownloadToFile` writes beside the file and renames it once it is whole: a download that is cut
  off, or that the program stops, leaves what was there. Of `IBindStatusCallback` it calls
  `OnProgress` only.
- A program that turns a check of certificates off is named for it once on stderr (both libraries).
- Cookies marked `HttpOnly` go to the server and are not shown to the program.
- `MaskBlt` was missing; WinSparkle's "new version" window draws with it.

Checked: `tests/windows/web_check.py` with a program on the W calls and one on the A calls, 253 checks
each, 10,000 requests closed at every point; eleven deliberate faults, each caught; and in jails
`scripts/peregrinus-curl-vm-check.sh` with `SPARKLE_WIN` too: 33 of 33. WinSparkle finds a newer version
and goes on to its window, finds none for the newest, and reports an error, before any request, once
the root is taken out. Its installing of an update was not tried.

#### Open

- 3b.
- arm64 stays on its older engine, as in steps 1 and 2.

### 10.20 Windows apps on an installed system (built 2026-12-28)

Shankar picked this on 2026-12-28. The image now carries the trap module and the services that install
and start apps, and the installer turns them on (conditor.md §5.6). Before that, no app of any kind
could start on an installed system.

`scripts/installer-apps-vm-check.sh` (cloud amd64 guest) proves it from the image on:

1. The image builder makes the payload, FreeBSD included (conditor.md §5.7); every module carries a
   signature by a throwaway boot key. Nothing on the installed disk comes from a test machine.
2. `conditord` installs it on an empty disk.
3. That disk boots alone with `kern.kld.require_sig=1`. The module is loaded, the six services run, and
   the pf rules and memory accounting are on.
4. A Windows console program and a Windows window program install from a signed catalog and run in
   enforcing jails.
5. A copy of the module without its signature doesn't load, and without the module the Windows program
   doesn't start. The system's own start script then loads the signed one again.

6. Since the login screen and the desktop are in the image (conditor.md §5.8), the person chooses a
   passcode and signs in on an emulated keyboard, and the apps keep their data in that person's encrypted
   folder.
7. A small Windows program with standard controls and a menu (`scripts/peregrinus-desktop/winmenu.c`)
   shows §12 there: File and Help are in Forum's bar and what is chosen reaches the program, Fresco draws
   the controls, and a live switch to dark gives the same picture as a start in the dark.

What the check still adds itself is listed in its header.

The seventh found a fault in Vaahana. A control that Fresco draws was also painted into the window's own
picture, under it. For a label, a check box, a group box, a progress bar or a slider, which have no
background of their own there, both showed as soon as the control was repainted. Such a control now paints
only what is under it: the brush its parent chose, or the parent's background.

## 11. If Columen replaces FreeBSD

Asked by Shankar 2026-12-26: scope now what changes if Columen
([atrium-microkernel.md](atrium-microkernel.md), [atrium-microkernel-system.md](atrium-microkernel-system.md))
becomes the kernel. Columen already names Peregrinus: the `jit` grant (kernel §3.5, system
§4.6), trap dispatch (MK-D13, kernel §5.2) and the Linux and Windows personalities (system
§5.9). This section checks those against revision 2 and against what Vaahana's runtime
actually asks of a kernel.

### 11.1 What does not change

- The security rule and invariants I1 to I6 of §10.1. A jail becomes a cell; "what the
  manifest granted" becomes "the capabilities the cell holds". I6 gets stronger: there is
  no system-call surface to filter, so sysfil and its profiles disappear.
- `peregrinus-bridge`, the wire format, the bundle layout, `peregrinus.toml`, the wrap
  flow, the foreign mark. They speak Aqueduct and the SDK, which Columen keeps.
- The Win32 runtime and the guest-facing half of the Linux layer. They are source that
  uses POSIX through one host interface.
- The 3D path: the `gpu` grant against a driver that assumes a hostile client.

### 11.2 What changes, primitive by primitive

Everything the runtime asks of the FreeBSD kernel today, and what it becomes.

| The runtime uses (FreeBSD) | On Columen | Consequence |
| --- | --- | --- |
| Jail, sysfil, vnet, overlay volume | a cell and its capabilities; the persona's network stack cell; the store cell | simpler; the sysfil audit of §7.1 is void |
| Hospes `procctl` hook for raw `syscall` (§10.4) | the trap page, with trap dispatch on for the cell | better: trapping from outside the trap page is the default, not an add-on. Every Peregrinus cell asks for dispatch in its manifest. The hook itself is FreeBSD-only work |
| **Dual-mapped code cache** (one memory, a writable view and an executable view; §6 row 3, decision 4) | **forbidden.** A frame mapped executable anywhere is mapped writable nowhere. A JIT writes, unmaps, maps executable, and flips back to patch. The rule is per frame (up to 2 MiB), not per page: a flip takes the whole frame out of execution for every thread, and costs a call plus a shootdown on every core that ran the address space | the largest change. The translator patches code constantly (block chaining). On Columen it must batch emission and chain through writable *data* slots instead of patching instructions. Affects the translated (arm64) lane only |
| Native lane: guest code mapped from the PE or ELF image; write-or-execute pages flipped on faults (§10.4) | the same, under the `jit` grant | the grant is needed even though nothing is translated: the guest's code is unverified code. Columen's text names "Vaahana's translator"; it must mean every Peregrinus cell |
| Fault signals (`SIGSEGV`, `SIGBUS`) with register context, for Windows exceptions, guard pages, written-code detection and thread suspension | a fault message on the thread's fault endpoint (built: five words, instruction pointer, address, error, cause, count; the instruction re-runs after the reply); POSIX signals exist only as the personality library's emulation (system §5.4), which is slow | the runtime's fault path must not assume signals. On Columen it is a handler thread in the same cell reading fault messages. Exception-heavy programs make this a hot path: measure |
| Large sparse reservations, commit on demand, many `mprotect` calls (`VirtualAlloc`, the 47-bit guest range) | requests to the memory manager cell; page faults go through a user-space pager | the performance risk Columen already names, concentrated here. Measure with a real program at Columen's M3 |
| TEB pointer in the thread's GS base (`sysarch`, or `wrgsbase`) | `WRGSBASE` in the thread itself; FS and GS base are per-thread registers, saved and restored (built) | none |
| Threads and `_umtx_op` | the personality library (system §5.5) | none |
| `fork`, `execve` | spawn is native; `fork` is copy-on-write through the memory manager and slow (system §4.7) | Windows children are already guests inside one process. The Linux layer should prefer spawn |
| Files, sockets, `kqueue` | the personality library over the store and network cells | the Linux layer today emulates `epoll` on `kqueue`; on Columen that would be an emulation on an emulation. It should sit on a shared POSIX core beside the FreeBSD personality |
| Capsicum in the `[[workers]]` child | a second cell with fewer capabilities | simpler |
| **`vmm.ko` and the VM lane (§10.6)** | **nothing in Columen v1.** Hosting VMs is v2 (kernel §15.3): VCPU objects, a VM is a cell | see §11.3 |

### 11.3 The Linux decision turns over

On FreeBSD the VM lane is the default for Linux apps (§10.2) because a real kernel is the
cheap way to full compatibility. Columen v1 has no VM lane. So on Columen:

- The in-cell Linux personality becomes the main way Linux apps run, and its depth
  becomes a product question, as the 2026-12-21 personalities study said.
- Apps that need a real Linux kernel (Chromium's own sandbox, so every Electron app,
  Claude desktop and Pons among them) have no home until Columen v2, except Vaahana's
  software machine (`x86-soft`), which needs only the `jit` grant and is several times
  slower.
- When v2 comes, the monitor needs a Columen backend beside its KVM, HVF and bhyve ones.
  Vaahana's bhyve binding is about 1,300 lines, so this is small.

### 11.4 What to do now so that both kernels stay open

Rules for the design phase. Each is cheap today and expensive to retrofit.

1. **One host interface.** Everything the runtime asks of the kernel goes through
   Vaahana's host layer (`rt/sys.rs`, `rt/win/host.rs`), and the table in §11.2 is the
   list. A new primitive is added to the table, with its Columen form, in the commit
   that starts using it. Peregrinus's own crates use only Aqueduct and the SDK.
2. **Executable memory has one model: write, then execute, flip to patch.** The native
   lane is built that way from the start (§10.4 already says so). Dual mapping stays as
   a FreeBSD-only optimisation of the translated lane, never something correctness or
   the security argument depends on.
3. **Faults behind an interface.** The port of `rt/native/` to FreeBSD (R1) keeps the
   fault path as "a fault record arrives, a decision goes back", fed by a signal
   handler on FreeBSD.
4. **No `fork` in the jail lane.**
5. **The bridge is the same in both lanes,** so a Linux app can move from the VM lane to
   the in-cell personality with no service noticing. Nothing in base depends on the VM
   lane (Pons is the accepted exception and says so).
6. **Do not deepen FreeBSD-specific Linux emulation.** Until the POSIX core exists, the
   in-jail Linux layer stays at "programs that pass".

Asks put to the Columen design thread, with its answers of 2026-12-26 (x86-64 only is built):

| # | Ask | Answer |
| --- | --- | --- |
| C1 | The `jit` grant covers every Peregrinus cell, native lane included, not only the translator. | Fits. The grant is bound to an address space, not to a translator; kernel §3.5's wording will be changed. |
| C2 | A thread can set its own FS and GS base. | Covered and built: FSGSBASE is on, no kernel call. |
| C3 | A cost model for a cell with hundreds of megabytes of executable frames. | Not one slot per page: frames go up to 2 MiB, so 300 MB of code is about 150 frames and 150 grant copies, mapped with `MapBatch`. The real costs are that a flip stops the whole frame for every thread and that an unmap waits for the other cores (it can answer Busy once). Code and writable data cannot share a frame, so the edges of PE sections need small frames. |
| C4 | A fast path for a fault handled by another thread of the same cell. | Not there. It works today but changing the faulter's registers costs four kernel entries (fault, read registers, write registers, reply). A reply that carries registers is listed as open, to be decided on M3 numbers. |
| C5 | Trap dispatch by manifest for Peregrinus cells. | As specified (kernel §5.2, off unless the manifest asks); not built yet. Without it a foreign trap is a fault message. |
| C6 | Peregrinus's fault and memory paths among the M3 measurements. | Will be added. |

What the answers add to the rules above:

7. **Lay out guest code by how often it is patched.** On Columen the loader picks small
   frames where code is patched or sits beside writable data (the edges of PE sections,
   pages a guest rewrites) and large frames elsewhere. The runtime's region table
   (`rt/win/mem.rs`) already records each region's kind; keep page protections flowing
   through it so that this choice has one place to live.
8. **Count faults that change registers.** Each costs four kernel entries on Columen
   until C4 is settled. Windows exception dispatch and thread suspension are the two
   users; neither should grow new fault-driven tricks in the native lane.

---

## 12. Windows Native Scenegraph & Atrium Look-and-Feel

### 12.1 Scope & Supersession of §1

Section 1's pixel-only UI non-goal ("No Pergola translation of foreign UIs") is superseded specifically for Windows PE32+ GUI applications running under Vaahana's user-mode Windows runtime (`vaahana-x86-user/src/rt/win/`).

- **No in-guest Pergola synthesis:** Peregrinus still does not embed Pergola inside the guest or synthesize Win32/GTK/Qt Pergola widget trees. Instead, `vaahana-x86-user` emits native **Fresco scenegraph operations** over opt-in **FEN1 v2** wire extensions, styled with Atrium Visual Language (`docs/design/atrium-visual-language.md` §14, §17) Light and Dark `Semantic` tokens.
- **Zero privileged-daemon churn:** Every extension stays inside `peregrinus-wire`, `peregrinus-manifest`, `peregrinus-bridge`, `peregrinus-runtime`, and `vaahana-x86-user` (with §12.9 extending the same native Fresco scenegraph and Atrium look-and-feel architecture to Linux GTK4/libadwaita and GTK3 applications via `vaahana-agent`, pure-MIT `vaahana-gsk-preload`, and the generic Fresco `ATRIUM_CORE_TEXTURE_PERSP` primitive). Zero changes are made to `portcullisd`, `jaild`, `frescod` policy, or `forum-wm`.
- **Invariants preserved:** §10.1 Invariants I1–I6 hold unchanged (see §12.7 and §12.9.5).

### 12.2 FEN1 v2 Feature Gating & Backward Compatibility

FEN1 v2 extends `BEGIN.features` (`u32`) behind explicit opt-in bits alongside the existing v1/Vaahana feature flags:

| Bit | Constant | Meaning |
| --- | --- | --- |
| `1 << 0` | `FEATURE_MESH_VIEW` | Existing retained 2D/3D triangle mesh nodes (`0x0012`) |
| `1 << 1` | `FEATURE_SHM_SURFACE` | Existing local-VM scatter-gather `ShmSurface` (`tag = 7`) |
| `1 << 2` | `FEATURE_GPU_RESOURCE` | Existing zero-copy exported host GPU blob (`tag = 13`, reserved in `peregrinus-wire`) |
| `1 << 3` | `FEATURE_SCENE_V2` | Scene ops `0x0014..=0x001A` and font/text RPC tags `16..=18`, `0x85..=0x86` |
| `1 << 4` | `FEATURE_APPEARANCE` | Host→guest `TAG_APPEARANCE` (`0x84`) live scheme/contrast/accent/text-scale updates |
| `1 << 5` | `FEATURE_APP_MENU` | Top-level `HMENU` lifting via `TAG_APP_MENU` (`22`) ↔ `TAG_APP_MENU_PICKED` (`0x88`) |
| `1 << 6` | `FEATURE_POPUPS` | Fresco-placed popups via `TAG_POPUP_OPEN/PLACE/CLOSE` (`19..=21`) ↔ `TAG_POPUP_EVENT` (`0x87`) |
| `1 << 7` | `FEATURE_TEXTURE_PERSP` | Planar 3×3 homography textured quads via `NODE_SET_TEXTURE_PERSP` (`0x001C`) → `ATRIUM_CORE_TEXTURE_PERSP` (`0x100F`) |
| `1 << 8` | `FEATURE_GLYPH_RUN` | App-shaped glyph runs via `NODE_SET_GLYPH_RUN` (`0x001B`) → `ATRIUM_TEXT_GLYPH_RUN` (`0x2000`) and single-band `PixelFormat::R8` (`5`) glyph atlases |

Exact byte-offset tables, sizes, and validation rules for scene ops `0x0014..=0x001A`, guest→host tags `16..=22`, host→guest tags `0x84..=0x88`, and the backward-compatible 7th byte of `TAG_INPUT` `Focus` (`kind = 5`) are specified in `vaahana/docs/fenestra-wire-vaahana.md`; scene ops `0x001B`, `0x001C`, and `PixelFormat::R8` (`5`) are specified in §12.9.2. All wire bounds and validations are enforced in `peregrinus/peregrinus-wire`.

**Host-gated activation rule:** `vaahana-virt/src/fenestra.rs` rejects unknown tags and scene ops and is intentionally left untouched. Both `vaahana-x86-user` (Windows) and `vaahana-agent` (`wayland_shim.rs`, Linux GTK4/GTK3) therefore stay on FEN1 v1 by default and enable each FEN1 v2 feature bit strictly after receiving `TAG_APPEARANCE` (`0x84`) from `peregrinus-bridge` whose `host_features` bitmask advertises that feature bit (or under an explicit test override such as `VAAHANA_FENESTRA_SCENE_V2=1`).

### 12.3 Hybrid `Win.z` Compositing & `TEXTURE_XF` Fallback

- **Single compositing chokepoint (`user.rs::flush`):** `vaahana-x86-user/src/rt/win/user.rs::flush` snapshots the window and child `HWND` hierarchy under `st()`, releases `st()`, snapshots control state without nesting locks, and walks the tree in back-to-front `Win.z` order (`scene.rs`) to emit Fresco `GROUP` (`0x0015`) and `PLACE` (`0x0016`) records with zero locks held.
- **Native vector controls:** Standard `user32` controls (`BUTTON`, `STATIC`, `EDIT`, `LISTBOX`, `COMBOBOX`, `SCROLLBAR`, `#32770` dialogs) and `comctl32` controls (`SysListView32`, `SysTreeView32`, `SysTabControl32`, `ToolbarWindow32`, `SysHeader32`, `msctls_statusbar32`, `msctls_progress32`, `msctls_trackbar32`, `msctls_updown32`, `tooltips_class32`, `ReBarWindow32`, `SysDateTimePick32`/`SysMonthCal32`) emit native rounded rects (`0x0014`), filled paths (`0x0017`/`0x0018`), and server-shaped text runs (`0x001A` backed by `FONT_OPEN` / `TEXT_MEASURE`).
- **Automatic `TEXTURE_XF` fallback:** Any custom-painted (`WM_PAINT` / `custom_painted`) or owner-drawn (`BS_OWNERDRAW`, `LBS_OWNERDRAW*`, `CBS_OWNERDRAW*`, `MFT_OWNERDRAW`, `NM_CUSTOMDRAW`) `HWND` continues to rasterize into `w.surface` and is composited at its exact `Win.z` position above or below native controls via `NODE_SET_TEXTURE_XF` (`0x0019`) referencing a normalized `uv_rect` slice of the base surface slot (zero extra pixel buffers). `ToolbarWindow32` and `ImageList` icons use `NODE_SET_TEXTURE_XF` the same way.
- **Frame bracketing & geometry conventions:** `peregrinus-bridge` brackets FEN1 v2 scene frames with explicit `scene_frame_begin` / `scene_frame_end` calls on `fresco-client`. All clip rectangles (`0x0015`, `0x0017`, `0x0018`, `0x0019`) use half-open `[x0, y0, x1, y1)` corners matching `fresco-protocol` (with `x0 <= x1`, `y0 <= y1`, `|c[i]| <= 32768.0`). `NODE_SET_TEXTURE_XF` enforces `fresco-protocol::TextureXfParams` transform limits (`MAX_LINEAR = 64.0`, `MAX_COORD = 32768.0`, `|det| >= MIN_DET = 1.0 / 4096.0` in `f64`).

### 12.4 Color Space & Atrium Token Parity

- **Wire sRGB RGBA8, Fresco linear RGBA `f32`:** Every `[u8; 4]` color on the FEN1 v2 wire is straight-alpha **sRGB RGBA8**. When translating into `fresco-client`, `peregrinus-bridge` converts `[r, g, b]` through the IEC 61966-2-1 transfer function (`srgb_to_linear`, matching `pergola/src/color.rs`: `v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055)^2.4`, alpha `a / 255.0`) for `RectParams`, `FillPaint::Solid`, `TextRunInstallPayload`, and `GlyphRunParams`.
- **`GradientStop` sRGB exception:** `fresco-protocol` interpolates linear and radial gradient stops in sRGB space; `peregrinus-bridge` therefore maps `GradientStop.rgba` via `channel / 255.0` without linearization.
- **Token & metric parity:** Vaahana's Atrium Light/Dark palette (`theme_draw.rs`, `scene.rs`) pins exact `Semantic` tokens from `pergola/src/theme/tokens.rs` and §14 control metrics (`4/6/8/12/9999` radii, `1px` borders, `1.5px` `accent-fg` caret, `<= 1` `accent_fill` CTA per window, disabled controls drawn with dedicated muted tokens rather than whole-control alpha fade), verified by an automated parity test against `pergola`.

### 12.5 Popups, Top-Level `HMENU` Lifting & Coordinate Consistency

- **Popups in parent logical points:** `POPUP_OPEN` (`19`), `POPUP_PLACE` (`20`), and `POPUP_CLOSE` (`21`) translate to `fresco-client` `popup_create`, `popup_place`, and `window_destroy`. `anchor = [x, y, w, h]` (zero `w, h` permitted for pointer-anchored context menus) and `(width, height)` travel in **parent logical points**. `peregrinus-bridge` preserves `default_window` across `popup_create` and forwards `Event::PopupPlaced` / `Event::PopupDismissed` back to the guest via `TAG_POPUP_EVENT` (`0x87`).
- **Top-level `HMENU` lifting:** `ForumMenuClient` (`peregrinus-bridge/src/forum_menu.rs`) connects to `forum_ctl::status_socket_path()` (`/atrium/sockets/forum-status/forum-status.sock`) using a persistent stream (`ToStatus::SetAppMenu` ↔ `FromStatus::AppMenuPicked`). `peregrinus-bridge` sets `FEATURE_APP_MENU` in `TAG_APPEARANCE.host_features` only when that connection is open and accepted (requires `status-item = true` in the bundle's `atrium.toml`, which `peregrinus-pack app --bar-menu` writes).
- **Graceful fallback:** When `forum-status.sock` is absent (`ENOENT`), returns `Denied`, or a Win32 menu contains nested cascading submenus that exceed flat `AppMenuSection`s (`<= 8` sections, `<= 32` items), the guest falls back seamlessly to an Atrium-styled in-window menu bar plus Fresco popups.
- **After a restart of `forum-wm`:** a connection that was lost, not denied, is tried again each second. Once it is back, the bridge publishes the menus the guest sent last (the guest sends them only when they change) and offers `FEATURE_APP_MENU` again; until then the program draws its own menu bar.
- **Coordinate invariant:** Whenever a top-level `HMENU` is lifted to `forum-bar`, `user.rs::menu_h(hwnd)` MUST return `0` so `GetClientRect`, `WM_SIZE`, rendering, and pointer hit-testing agree; when the in-window fallback bar is active, `menu_h(hwnd)` returns the in-window bar height uniformly.

### 12.6 Live Appearance, Manifest Override & Keyboard-Only Focus Rings

- **Live appearance push:** On guest connection, `peregrinus-bridge` queries `fresco.appearance()` and immediately sends `TAG_APPEARANCE` (`0x84`) carrying `scheme`, `high_contrast`, `accent`, `text_size_milli`, and `host_features`. Subsequent `Event::Appearance` updates from `frescod` are forwarded live as `TAG_APPEARANCE`; `vaahana-x86-user` updates its live `ThemeMode` and broadcasts `WM_SYSCOLORCHANGE`, `WM_THEMECHANGED`, and `WM_SETTINGCHANGE` to top-level windows.
- **Manifest `appearance` override:** `peregrinus.toml` (`peregrinus-manifest`) accepts an optional top-level key preserving `#[serde(deny_unknown_fields)]`:
  - `appearance = "follow-system"` (default when omitted) — follows `frescod` `OP_APPEARANCE` live.
  - `appearance = "light-only"` — clamps reported `scheme` to `APPEARANCE_LIGHT` (`0`) for legacy Windows apps that assume a light canvas.
  - `PEREGRINUS_THEME` remains supported strictly as a test/debug override.
- **Keyboard-only focus rings (§14.1):** `peregrinus-bridge` forwards `Event::FocusChanged.cause` to the guest on the backward-compatible 7th byte of `TAG_INPUT` `Focus` (`kind = 5`, `focus_cause::KEYBOARD = 2`; omitted when `cause == 0` so legacy 6-byte parsers stay compatible). `vaahana-x86-user` tracks `UISF_HIDEFOCUS` (`WM_CHANGEUISTATE` / `WM_UPDATEUISTATE`) and emits the Atrium `+1px focus-ring` / `+3px accent-bg` halo strictly on keyboard focus (`cause == KEYBOARD` or Tab/mnemonic navigation), never on pointer clicks.

### 12.7 Bounds & Invariants I1–I6 Verification Table

| Invariant (§10.1) | How §12 Preserves It |
| --- | --- |
| **I1** (No capability outside manifest) | Runtime holds only manifest-granted sockets (`frescod`, plus optional `forum-status.sock` only when `atrium.toml` grants `status-item = true`); `forum-wm` denies unauthorized callers via `getpeereid(2)`. |
| **I2** (No security boundary in-process; server enforces authority) | Wire & bridge caps (`MAX_V2_NODES_PER_WINDOW = 16_384`, `MAX_V2_GROUPS_PER_WINDOW = 4_096`, `MAX_V2_GROUP_DEPTH = 32`, `MAX_V2_FONTS_PER_CONN = 64`, `MAX_V2_POPUPS_PER_CONN = 16`, `MAX_FILL_VERBS = 65_536`, `MAX_TEXT_RUN_BYTES = 16_384`) are convenience guards; `fresco-scene-server` (`MAX_NODES = 262_144`, `GROUP_MAX_COUNT = 4_096`, `GROUP_MAX_DEPTH = 32`, `FILL_MAX_VERBS = 262_144`, `MAX_ATLAS_PAGES = 32`, `POPUP_MAX_DEPTH = 8`) and `forum-wm` (`APP_MENU_MAX_MENUS = 8`, `APP_MENU_MAX_ITEMS = 32`) enforce authority server-side. |
| **I3** (Zero app-specific code in `portcullisd`/`jaild`) | Zero lines modified in `portcullisd`, `jaild`, `jaild.policy.toml`, or `portcullis-toml`. |
| **I4** (Strict per-(persona, app) isolation) | Scene state, font/measure caches, and `ForumMenuClient` live inside each jailed app's private process/connection with zero cross-app writable sharing. |
| **I5** (Persona data stays in persona key group) | Zero new on-disk persistence; all scenegraph, font, appearance, and menu state is in-memory only. |
| **I6** (No new kernel ABI / syscalls) | Zero kernel or kmod changes; operates purely over existing AF_UNIX / Aqueduct IPC. |

### 12.8 Custom Canvas Display-List Recording — GDI, GDI+, Direct2D

Section 12.3's `TEXTURE_XF` fallback is extended so custom-painted and owner-drawn Windows `HWND`s (such as AkelPad/Scintilla editors, PuTTY terminals, GDI+ charts, Direct2D UIs, and SumatraPDF vector/text overlays) record native Fresco vector, gradient, `ALPHA_MASK`, aux-slot `TEXTURE_XF`, and server-shaped `TEXT_RUN` commands in an in-guest display-list engine (`vaahana-x86-user/src/rt/win/canvas.rs`) with automatic taint fallback to `SceneBuilder::surface_slice`.

#### 12.8.1 M1 Dual-Write (Option A), Keys & Bitmap Recordability

- **M1 Dual-Write (Option A):** Every recorded GDI (`gdi.rs`, `gdi2.rs`, `shape.rs`, `theme.rs`), GDI Text (`text.rs`), GDI+ (`gdiplus_draw.rs`, `gdiplus_text.rs`), and Direct2D (`d2d.rs`) draw call preserves its existing pixel rasterization into `w.surface` / `Bitmap.bits` alongside `CanvasList` recording. This guarantees zero regressions for `GetPixel`, `WM_PRINT`, partial invalidation, and instant taint fallback. M2 lazy on-demand replay is explicitly deferred to a follow-up pass.
- **Keys & operations (`rt/win/canvas.rs`):** `CANVAS_STORE` tracks `CanvasList { ops, tainted, generation, clip_depth, mask_depth, set_pixel_count, scope_stack, paint_clip_depth }` keyed by `CanvasKey::{Hwnd(u64), Bitmap(u64)}`. Recorded entries are `CanvasOp::{Rect, Fill, TextRun, Image(Arc<[u8]>), PushClip, PopClip, PushPathMask, PopPathMask}`. `PushPathMask` emits a `GROUP_FLAG_ALPHA_MASK` group (`0x0015`) whose `order == 0` child is a solid white (`[255, 255, 255, 255]`) `NODE_SET_FILL` coverage mask followed by `order >= 1` masked content, closed by `PopPathMask`.
- **`Gdi.recordable_bitmaps` vs `Bitmap.owned`:** `Bitmap.owned: bool` tracks only heap ownership (`mem::free` vs section unmap) and is `true` for standard `CreateDIBSection(..., hSection == 0)` despite exposing a raw mutable guest pointer (`ppvBits`), so `Bitmap.owned` MUST NOT govern recordability. Recordability is tracked in `Gdi.recordable_bitmaps: HashSet<u64>`, populated strictly for `CreateCompatibleBitmap` / `CreateDiscardableBitmap` and blank `gdi::canvas` — never for `CreateDIBSection`, `CreateBitmap` with initial bits, `load_dib_section`, `load_bitmap`, `bitmap_from`, or `gdiplus::to_hbitmap`. `gdi::get_object` hides `bmBits` (`0`) and 104-byte `DIBSECTION` metadata for recordable DDBs; `canvas_bits`, `dib_bits`, `SetDIBits`, `SetDIBColorTable`, `GetBufferedPaintBits`, `BufferedPaintClear`, and `BufferedPaintSetAlpha` revoke recordability and taint outside `GDI`. Newly created recordable bitmaps (and `BPPF_ERASE` buffered-paint buffers) seed an initial opaque-black `[0, 0, 0, 255]` `CanvasOp::Rect` matching zero-filled pixel RAM 1:1 on partial blits.
- **Double-buffered splice vs DIB image:** `BitBlt`/`StretchBlt(SRCCOPY)` (and `EndBufferedPaint(BPPF_ERASE)`) from an untainted recordable `Bitmap` splice its recorded ops directly into the destination via `canvas::splice_bitmap` with `(dx - sx, dy - sy)` translation and blit-rect clip (validated atomically before mutating destination). Blits from tainted/DIB/scaled/flipped bitmaps (`CreateDIBSection`, `StretchDIBits`, `SetDIBitsToDevice`, `AlphaBlend`) emit a single `CanvasOp::Image` (`NODE_SET_TEXTURE_XF` via aux slot `1000..1032`) without tainting the destination `HWND`, allowing mixed raster-page + vector/text overlays.
- **Default-taint soundness net:** Instrumented writers call `gdi::draw_recorded` / `gdi::modify_recorded` (Dual-Write without tainting). Default `gdi::draw` / `gdi::modify` automatically taint the target `CanvasKey` outside all locks, ensuring uninstrumented pixel writers (`icon.rs`, `imagelist.rs`, `theme_draw.rs`, `ddraw.rs`) never leave stale vector state behind.

#### 12.8.2 Paint Lifecycle, Lock-Ordering DAG & Atomic Scene Emission

- **Full-client vs partial-rect `BeginPaint`:** `user::begin_paint` and `user::def_proc(WM_PAINT)` call `canvas::begin_paint(hwnd, update, client_size, erase)` and `user::end_paint` calls `canvas::end_paint(hwnd)`.
  - A full-client `update` (`cw > 0 && ch > 0` covering `0..cw × 0..ch`, regardless of `erase` so flicker-free `InvalidateRect(NULL, FALSE)` editors stay untainted) calls `canvas::reset(Hwnd(hwnd))`, clearing prior ops and taint for a fresh generation.
  - A partial sub-rect `update` taints `hwnd` if no prior untainted non-empty `CanvasList` exists (preserving unrepainted `w.surface` pixels via `surface_slice`); otherwise it pushes `PushClip(rcPaint)` closed by `PopClip` in `end_paint`.
- **ABA-safe teardown:** `user::remove_window` invokes `canvas::remove_hwnd(hwnd)` outside `user::STATE`. `gdi::delete(h)` drops `GDI`, calls `canvas::remove_bitmap(h)` and frees/unmaps pixel backing, and ONLY THEN recycles `h` back to `Gdi.free`.
- **Strict leaf-lock DAG:** `CANVAS_STORE` is a strict leaf lock — no code may acquire `user::STATE`, `gdi::GDI`, `gdiplus::THINGS`, `com::with`, `text::*`, `theme::THEMES`, `scene::PREV_FRAMES`, or `fenestra::*` while holding `CANVAS_STORE`. Callers always drop every higher lock before calling `canvas::*` or `fenestra::font_open` / `fenestra::text_measure`.
- **Lock-free flush & atomic emission:** `user::flush` snapshots `WinSnap` and drops `user::STATE`, takes a single brief leaf-lock snapshot via `canvas::snapshot_for_tree(&root_snap)` (cheap `Arc<[u8]>` image clones), and calls `scene::build_window_scene_with_canvases`. In `scene::emit_node`, exclusive routing dispatches native controls to `emit_native_control`, clean custom canvases to `canvas::emit_hwnd_scene(snap, list, b)`, and tainted/empty canvases to `b.surface_slice(snap.surface_rect)`. `emit_hwnd_scene` wraps emission in `SceneBuilder::checkpoint()` / `rollback()` (restoring all mutable builder state including `aux_slot_map` and `group_stack`), so any mid-list failure (group/leaf cap, aux-slot exhaustion, missing font, `ISOLATE_DEPTH` ceiling, invalid shifted clip) rolls back atomically to `surface_slice` with zero leaked nodes or slots.

#### 12.8.3 Caps, Affine Matrix Convention & Text Metric Lockstep

| Constant / Limit | Value | Enforcement / Rationale |
| --- | --- | --- |
| `MAX_CANVAS_OPS_HWND` | `2_048` | Per-`HWND` op ceiling before automatic taint fallback |
| `MAX_CANVAS_OPS_BITMAP` | `1_024` | Per-offscreen `HBITMAP` op ceiling before taint |
| `MAX_CANVAS_CLIP_DEPTH` | `8` | Max nested `PushClip`/`PopClip` depth (`<= MAX_V2_GROUP_DEPTH = 32`) |
| `MAX_CANVAS_MASK_DEPTH` | `3` | Strictly `< MAX_ISOLATE_DEPTH` / `fresco-compute::ISOLATE_DEPTH` (`4`) so `frescod` never drops masked subtrees |
| `MAX_SET_PIXEL_OPS` | `16` | Max `SetPixel`/`SetPixelV` 1×1 `Rect` ops before 17th auto-taints |
| `MAX_CANVAS_IMAGE_BYTES` / `MAX_BAND_BYTES` | `16_773_120` B (`16 MiB - 4 KiB`) | Max single RGBA8 aux-slot upload (Path A band limit) |
| `MAX_CANVAS_ENTRIES` | `8_192` | Bounded `CANVAS_STORE` map cap with untainted eviction + `untracked_tainted` overflow latch |
| `AUX_SLOT_BASE`..`AUX_SLOT_LIMIT` | `1000..1032` (`32` slots) | Per-frame auxiliary RGBA8 texture slots; leading `NodeClear`/`SlotClear` ops are framed before `prepared_slots` (`TAG_BEGIN` → leading clears → `TAG_SHM_SURFACE` / `TAG_BLOB` + `SlotSetBlob` → body ops → `TAG_END`), emitting shrunk-tail clears (`cur..prev`) normally or a full `0..prev` pre-clear whenever `peer_bytes + prev_aux_bytes + cur_aux_bytes + max(prev_base_fp, cur_base_fp) > 96 MiB` (plus leading `SlotClear(fen)` when dropping the base surface), where `peer_bytes` sums committed `aux_slot_bytes + (used_base_surface ? base_footprint : 0)` across all live sibling windows (`id != fen`) on the shared FEN1 connection |
| `MAX_AUX_SLOT_BYTES` / effective cap | `64 MiB` (`67_108_864` B) ceiling; `min(64 MiB, 96 MiB - peer_bytes - base_surface_footprint)` | Cumulative per-frame aux-slot RGBA8 byte budget accounting for live sibling windows (`peer_bytes`, reclaimed on `on_window_closed`) and the window's own `base_surface_footprint` (`w × h × 4` for Path A blobs or `2 × w × h × 4` when `should_use_gdi_shm`, matching `ShmSlotRing`'s `MIN_RING_BUFFERS = 2`) — retaining `64 MiB` at single-window `<= 1080p` and tightening dynamically for 4K SHM (`~32.72 MiB` / `34_308_096` B) or multi-window scenes so combined frames never exceed `96 MiB` |
| `BRIDGE_MAX_TEXTURE_BYTES` / `MAX_TEXTURE_BYTES` | `96 MiB` (`100_663_296` B) | Bridge per-client Path A texture budget (`TextureBudgetExceeded`) |
| `MAX_TEXT_RUN_BYTES` | `16_384` | Max UTF-8 bytes per `NODE_SET_TEXT_RUN` / `TAG_TEXT_MEASURE` |
| `MIN_TEXT_SIZE_PX`..`MAX_TEXT_SIZE_PX` | `1.0..=512.0` px | Valid font size range for `TextRun` and host metric lockstep |
| `MAX_FILL_STOPS` | `16` | Max linear/radial gradient stops (`1..=16`, unlinearized sRGB per §12.4) |
| `MAX_FILL_VERBS` / `MAX_FILL_POINTS` | `65_536` / `196_608` | Per-`NODE_SET_FILL` path verb & vertex limits |
| `MAX_SCENE_COORD` / `MAX_LINEAR_TRANSFORM` | `32_768.0` / `64.0` | Coordinate/translation and linear matrix element (`t[0..4]`) bounds |
| `MIN_TEXTURE_XF_DET` / `fresco-protocol::TextureXfParams::MIN_DET` / `fresco-compute::TURN_MIN_DET` | `1.0 / 4096.0` (in `f64`) | Minimum `\|det\|` magnitude for `NODE_SET_TEXTURE_XF` |
| `MAX_GRADIENT_TRI_PIXELS` | `16_777_216` (`4096 × 4096`) | Cumulative barycentric pixel budget for `GRADIENT_FILL_TRIANGLE` |
| `gdiplus_region::MAX_DEPTH` | `64` | Max GDI+ region boolean AST depth (at most `3` path masks) |
| `MAX_GEOMETRY_NODES` / `MAX_GEOMETRY_DEPTH` / `MAX_FLATTENED_POINTS` | `1_024` / `16` / `16_384` | Direct2D geometry DAG traversal & contour vertex budgets (`MAX_FLATTEN_DEPTH = 8`, `MAX_RT_DIM = 16_384`) |

- **1:1 2D affine matrix convention:** `[a, b, c, d, tx, ty]` maps `(x, y)` to `x' = a * x + c * y + tx`, `y' = b * x + d * y + ty` identically (zero transposition) across Vaahana (`canvas::affine_*`), GDI+ `geom::Matrix`, Direct2D `D2D1_MATRIX_3X2_F`, Win32 `XFORM`, `peregrinus-wire`, `peregrinus-bridge`, `fresco-protocol`, `fresco-render-core`, and `fresco-compute`. Path-space gradients (`FillPaint::Linear` / `FillPaint::Radial`) live in path space (`fresco-compute` applies the inverse fill transform), so translating a `Fill` shifts `transform[4..6]` only without mutating `paint` coordinates or path `points`.
- **`TA_TOP` em-box origin & host-gated `fenestra::text_measure` lockstep:** `CanvasOp::TextRun.y` is always the top of the em-box (`TA_TOP`). `text.rs` adjusts `TA_BASELINE` by subtracting `ascent` and `TA_BOTTOM` by subtracting `height` before recording; GDI+ `GdipDrawString` and DirectWrite `DrawText`/`DrawTextLayout` likewise emit cell-top `y`. Built-in families map via `canvas::map_builtin_font_alias` to `"system-mono"` (monospace families or fixed-pitch/modern `lfPitchAndFamily`) or `"system-sans"`. When `fenestra::scene_v2_enabled()` and `face.can_record()`, `text.rs` queries cached `fenestra::font_open` + `fenestra::text_measure` (`MAX_FONT_CACHE = 64`, `MAX_MEASURE_CACHE = 4_096`) so `GetTextExtentPoint32[A/W]`, `GetTextExtentExPoint`, `GetCharWidth32`, `GetCharABCWidths`, `GetTextMetrics`, `DrawText`, and `TabbedTextOut` stay metric-locked to server-rendered glyphs (falling back to offline `fontdue` metrics when `scene_v2` is disabled).

#### 12.8.4 Automatic Taint Trigger Matrix (GDI, GDI Text, GDI+, Direct2D)

| Subsystem | Automatic Taint Triggers (Fallback to `surface_slice` until next full-client redraw / full `Clear`) |
| --- | --- |
| **Core Engine (`canvas.rs`, `scene.rs`, `fenestra.rs`)** | `ops.len() >= MAX_CANVAS_OPS_HWND` (`2_048`) or `MAX_CANVAS_OPS_BITMAP` (`1_024`); `clip_depth >= 8`; `mask_depth >= 3` or `isolate_depth >= 4`; unbalanced `PopClip`/`PopPathMask`; `> 16` `SetPixel`/`SetPixelV`; non-finite or out-of-range coords, clips, transforms (`\|t[0..4]\| > 64.0`, `\|coords\| > 32_768.0`, `\|det\| < 1/4096`), UV rects, opacity, gradient stops (`0` or `> 16`), or path verbs (`> 65_536` verbs / `> 196_608` points / non-`MOVE` first verb); image `> MAX_CANVAS_IMAGE_BYTES` (`16_773_120` B); self-splice; partial `BeginPaint` with no prior untainted non-empty list; `CANVAS_STORE` overflow (`MAX_CANVAS_ENTRIES = 8_192`, `untracked_tainted` latch); atomic `emit_hwnd_scene` rollback (aux-slot `1000..1032` or cross-window/base-surface-aware effective aux cap `min(64 MiB, 96 MiB - peer_bytes - base_surface_footprint)` exhaustion, node/group cap, missing host font). Cross-frame and multi-window `TextureBudget` spikes are prevented by framing leading `NodeClear`/`SlotClear` ops strictly before `prepared_slots` in `present_scene_v2_on` and pre-clearing all `0..prev.aux_slot_count` whenever `peer_bytes + prev_aux_bytes + cur_aux_bytes + max(prev_base_fp, cur_base_fp) > 96 MiB`; `present_scene_v2` returns transactional `PresentV2Outcome::{Committed, NotSent, ClosedOrDead}` (with `ReaderDeadGuard` syncing `Conn.dead` on EOF) so post-write ACK timeouts still commit `PREV_FRAMES`, concurrent closes / dead streams suppress v1 fallback, and v1 fallback runs strictly on `NotSent`. |
| **GDI & BufferedPaint (`gdi.rs`, `gdi2.rs`, `shape.rs`, `theme.rs`)** | Uninstrumented `gdi::draw`/`gdi::modify` writers (`icon.rs`, `imagelist.rs`, `theme_draw.rs`, `ddraw.rs`); non-`SRCCOPY` ROPs (`SRCINVERT`, `DSTINVERT`, `NOTSRCCOPY`, `PatBlt` outside `BLACKNESS`/`WHITENESS`/`PATCOPY`); `rop2 != R2_COPYPEN`; `GetPixel` on top-level or child window DC (taints that `HWND` only); `FloodFill`/`ExtFloodFill`; `InvertRect`/`DrawFocusRect`; `> 16` `SetPixel`/`SetPixelV`; styled/dashed pens (`PS_DASH` etc.); non-solid brushes (`CreateHatchBrush`, `CreatePatternBrush`, `CreateBrushIndirect` `lbStyle >= 2`); non-identity `SetWorldTransform`/`ModifyWorldTransform`; interior/notch/split `ExcludeClipRect` (`Dc.non_rect_clip = true`); self-`BitBlt` or window-DC source `BitBlt`/`AlphaBlend`; `AlphaBlend` non-`AC_SRC_OVER`, `BlendFlags != 0`, unknown `AlphaFormat`, or super-luminous premultiplied `c > a`; `GRADIENT_FILL_TRIANGLE`; `SetDIBits`/`SetDIBColorTable`/`canvas_bits`/`dib_bits` (also revokes `recordable_bitmaps`); `!BPPF_ERASE` `EndBufferedPaint(TRUE)` or `BufferedPaintClear`/`BufferedPaintSetAlpha`/`GetBufferedPaintBits`. |
| **GDI Text (`text.rs`)** | Non-recordable bitmap targets; `rop2 != R2_COPYPEN`; private app-loaded fonts (`AddFontResourceEx`/`AddFontMemResourceEx`, `idx >= BUILTIN`); italic (`face.italic`); non-zero `escapement`; font size outside `1.0..=512.0` px; `ETO_GLYPH_INDEX`; `ETO_PDY`; non-uniform `lpDx`; non-zero `dt.extra`; negative advances; UTF-8 segment `> MAX_TEXT_RUN_BYTES` (`16_384`); uninstrumented `text::paint` callers. |
| **GDI+ (`gdiplus_draw.rs`, `gdiplus_text.rs`, `gdiplus_region.rs`)** | `Brush::Hatch`/`Texture`/`PathGrad`; linear gradients with `> 16` stops, tiling wrap modes, or `gamma == true`; `ColorMatrix` 5×5 or non-noop `ImageAttributes` (`!Attrs::is_noop`); `Region` clip modes `UNION`/`XOR`/`EXCLUDE`/`COMPLEMENT`, `RegionClass::Unsupported`, depth `> 64`, or `> 3` path masks; translucent `SourceCopy` (`GdipGraphicsClear` or draw/image with `alpha < 255`); `rop2 != R2_COPYPEN`; `GdipDrawString` with RTL/vertical format, non-solid brush, rotated/sheared/reflected/non-uniform transform, italic, private font, size outside `1.0..=512.0` px, or `> MAX_TEXT_RUN_BYTES`; `GdipDrawDriverString` (unconditional DC taint); `GdipDrawImage*` with `\|det\| < 1/4096` or oversized crop `> MAX_CANVAS_IMAGE_BYTES`; `geom::MAX_COORD` exceedance or `f64→f32` zero-area clip collapse. |
| **Direct2D (`d2d.rs`)** | Unsupported render-target ops (`DrawImage` effects, `DrawGdiMetafile`, `FillMesh`, `FillOpacityMask`, `DrawGlyphRun`); `ID2D1BitmapBrush` draw use; linear/radial gradient `> 16` stops; non-`SOURCE_OVER` blend mode; readback (`CopyFromRenderTarget`, `ID2D1Bitmap1::Map`); `PushLayer` with `opacityBrush != 0`, depth `> 3`, or scratch layer `> MAX_CANVAS_IMAGE_BYTES`; `StrokeStyle1` `FIXED`/`HAIRLINE` transform types; geometry traversal exceeding `MAX_GEOMETRY_NODES` (`1_024`) / `MAX_GEOMETRY_DEPTH` (`16`) / `MAX_FLATTENED_POINTS` (`16_384`); `DrawBitmap` with OOB `sourceRectangle`, `\|det\| < 1/4096`, or `> MAX_CANVAS_IMAGE_BYTES`; DirectWrite `DrawText`/`DrawTextLayout` with custom `IDWriteFontCollection`, `IDWriteInMemoryFontFileLoader` (`DWRITE_CUSTOM_FAMILIES`), `text::private_families()`, italic/oblique, `SetInlineObject`, per-range `SetFont*`/underline/strikethrough/drawing-effect overrides, non-solid brush, non-pure-translation transform, or invalid bounds; unbalanced `PushAxisAlignedClip`/`PushLayer` on `EndDraw`/`BeginDraw`/`BindDC`/`Drop` or across `ReleaseDC`/`SelectObject` target swaps (tracked via per-entry `pushed_key`). *(DXGI/D3D11 `ID2D1DeviceContext` targeting `ID2D1Bitmap1` stays strictly pixel-only.)* |
| **Cross-Track DC Non-Rect Clip (`gdi::dc_has_non_rect_clip`)** | Checked across all four recording tracks (GDI, GDI Text `text.rs`, GDI+ `resolve_dc_record`, and Direct2D `ID2D1DCRenderTarget`) so a memory DC reused after an interior `ExcludeClipRect` taints any newly selected bitmap cleanly until the clip is reset. |

#### 12.8.5 Zero Wire/Daemon Churn, Invariants I1–I6 & Verification

- **Zero wire, bridge, runtime, daemon, or VMM changes:** Custom canvas recording reuses the existing FEN1 v2 opcodes (`0x0014..=0x001A`, `SLOT_SET_BLOB`, `SLOT_CLEAR`, `FONT_OPEN`/`TEXT_MEASURE`) shipped in §12.1–§12.7 with zero edits to `peregrinus-wire`, `peregrinus-bridge`, `peregrinus-runtime`, `frescod`, `portcullisd`, `jaild`, or `vaahana-virt`.
- **Invariants I1–I6 preserved:** §10.1 Invariants `I1`–`I6` and §12.7 server-side authority boundaries hold unchanged: `CANVAS_STORE` and `recordable_bitmaps` are process-private, in-memory-only guest structures inside each jailed app (`I1`, `I3`, `I4`, `I5`, `I6`), while `peregrinus-wire`, `peregrinus-bridge`, and `fresco-scene-server` / `fresco-compute` remain the sole security and budget authority (`I2`).
- **Verification:** Opaque-box Tier-4 E2E scenarios `t4_s6`..`t4_s9` in `peregrinus/e2e-scenegraph/tests/tier4_scenarios.rs` (`scripts/peregrinus-e2e-runner.sh --tier all`, `111 / 111` tests) validate double-buffered editor lockstep (zero textures on Light & Dark frames), mixed 15 MiB aux-slot PDF image + vector/text overlays with `96 MiB` budget & `SLOT_CLEAR` reclamation, GDI+/Direct2D cubic paths, unlinearized sRGB gradients, depth-3 `GROUP_FLAG_ALPHA_MASK` chains, and partial-repaint / taint-fallback / raw-wire rejection / clean recovery, alongside cross-track Vaahana integration & concurrency stress tests in `vaahana-x86-user/src/rt/win/canvas_integration_tests.rs`.

### 12.9 GTK4/GTK3 Atrium Integration & GSK Native Scenegraph

Linux GTK4/libadwaita and GTK3 applications running inside Vaahana micro-VMs integrate with Atrium in two layered phases across `vaahana-agent`, pure-MIT `vaahana-gsk-preload` (`libatrium_gsk.so`), `peregrinus-wire`, `peregrinus-bridge`, and Fresco's generic `ATRIUM_CORE_TEXTURE_PERSP` (`0x100F`) primitive. **Phase 1** (Atrium Guest Presentation Layer, **ON by default**, opt-out via `ATRIUM_THEME=0`) delivers server-side decorations, fractional HiDPI, compositor-placed popups, live `org.freedesktop.portal.Settings` theme/accent/font sync, `org.gtk.Menus` lifting into `forum-bar`, and Atrium CSS/fonts/Phosphor icons for both GTK4 and GTK3. **Phase 2** (GTK4 GSK → Fresco Native Scenegraph, **opt-in** via `vaahana.gsk_scenegraph=1` / `ATRIUM_GSK=1`) translates GTK4's retained `GskRenderNode` tree directly into native `FEN1` v2 vector, shaped glyph-run (`0x001B`), and planar projective-quad (`0x001C`) commands with tight per-node Cairo fallback.

#### 12.9.1 Phase 1 — Atrium Guest Presentation Layer (GTK4, libadwaita & GTK3)

- **Wayland shim (`vaahana-agent/src/wayland_shim.rs`):**
  - Host-gated `FEN1` v2 feature negotiation (`FEATURE_SCENE_V2..FEATURE_GLYPH_RUN`, `1 << 3..1 << 8`; host→guest `0x84` `TAG_APPEARANCE`, `0x87` `TAG_POPUP_EVENT`, `0x88` `TAG_APP_MENU_PICKED`).
  - **Server-side decorations (`zxdg_decoration_manager_v1`):** Always configures `SERVER_SIDE = 2` so `forum-wm` owns titlebars and GTK drops redundant CSD borders and outer shadows.
  - **Fractional HiDPI (`wp_fractional_scale_manager_v1` + `wl_output.scale`):** Reports `preferred_scale = round(dpi_scale * 120)` for GTK4 and dynamic integer `ceil(dpi_scale)` on `wl_output.scale` for GTK3.
  - **Compositor-placed popups:** Translates `xdg_popup` + `xdg_positioner` into `POPUP_OPEN (19)` / `POPUP_PLACE (20)` / `POPUP_CLOSE (21)` ↔ `POPUP_EVENT (0x87)` (`Placed` → `xdg_popup.configure` + `xdg_surface.configure`; `Dismissed` → `xdg_popup.popup_done`), automatically falling back to client-local placement when the host does not advertise `FEATURE_POPUPS` (preserving `vaahana-viewer` compatibility).
  - **Peer PID & portal bridge IPC:** Captures client `SO_PEERCRED` PID on `accept()`, invokes a decoupled `SidebandStore` commit hook on `wl_surface.commit`, and bridges live appearance and menu events to the dropped-privilege `portal_main()` process over `/run/vaahana-portal-bridge.sock` (`0o600`, `chown`ed in `prepare_run_as`, passed via `VAAHANA_PORTAL_BRIDGE_SOCK`, `<= 64 KiB` framed records: `1 = Appearance (17 B)`, `2 = AppMenuPicked (12 B)`, `3 = AppMenu (var)`).
- **Session bus & portals (`vaahana-agent/src/{session_bus.rs, dbus_wire.rs}`):**
  - **`org.freedesktop.portal.Settings`** (`Read`, `ReadOne`, `ReadAll`, `version = 2`, live `SettingChanged` signal on `TAG_APPEARANCE`): serves `org.freedesktop.appearance` (`color-scheme`, `accent-color` with `accent == 0` mapped to Atrium bronze `#9E6628`, `contrast`), `org.gnome.desktop.interface` (`color-scheme`, `gtk-theme = "Atrium"/"Atrium-Dark"`, `icon-theme = "Atrium-Phosphor"`, `font-name = "IBM Plex Sans 10.5"`, `monospace-font-name = "IBM Plex Mono 10"`, `text-scaling-factor`, `enable-animations`), and `org.gnome.desktop.wm.preferences` (`button-layout = ""` so SSD windows never draw duplicate CSD window controls).
  - **Global menu lifting (`org.gtk.Menus` / `org.gtk.Actions`):** Watches exported `GMenuModel` structures, parses bounded `a(uuaa{sv})` payloads into `FEN_TAG_APP_MENU (22)` → `peregrinus-bridge` → `forum-bar` `SetAppMenu`, and dispatches `TAG_APP_MENU_PICKED (0x88)` back to `org.gtk.Actions.Activate`.
- **Atrium theme, fontconfig & icon staging (`vaahana-agent/src/{atrium_theme.rs, guest_setup.rs, main.rs}`):**
  - Stages ephemeral Atrium Light/Dark `gtk-4.0/gtk.css` (`@media (prefers-color-scheme: dark)` overriding libadwaita CSS variables to `pergola/src/theme/tokens.rs` `Semantic` stone & bronze tokens, `box-shadow: none; filter: none;` to eliminate unnecessary shadow/blur fallback nodes, and collapsed `windowcontrols`), `gtk-3.0/gtk.css`, `gtk-{3,4}.0/settings.ini`, `fontconfig/conf.d/99-atrium.conf` (`IBM Plex Sans` / `IBM Plex Mono` / `IBM Plex Serif`), and `icons/Atrium-Phosphor` (MIT Phosphor symbolic SVGs extracted from Atrium's MIT `fonts/phosphor/Phosphor.ttf`, `Inherits=Adwaita,hicolor`).
  - Enabled by default (`ATRIUM_THEME=0` opts out). Setting `vaahana.gsk_scenegraph=1` or `ATRIUM_GSK=1` enables Phase 2 (`GSK_RENDERER=cairo`, `ATRIUM_GSK_SOCK`, `LD_PRELOAD=/usr/lib/vaahana/libatrium_gsk.so`).

#### 12.9.2 Phase 2 Wire & Bridge Extensions (`PixelFormat::R8`, `0x001B`, `0x001C`)

- **`PixelFormat::R8 = 5` (1 B/px coverage mask):**
  - Accepted on `SLOT_SET_BLOB (0x0001)` and `SLOT_UPDATE_REGION (0x0003)` **only** when `BEGIN.features` includes `FEATURE_GLYPH_RUN (1 << 8)` (fail-closed otherwise).
  - **Rejected on `ShmSurfaceDesc` (`tag = 7`)** in both `ShmSurfaceDesc::validate()` and `ShmSurfaceDesc::decode()` (before segment allocation), keeping `ShmSurfaceDesc` strictly 32-bit (`stride % 4 == 0`, preserving Kani proof `prove_shm_surface_validation_and_roundtrip`).
  - Bound in `peregrinus-bridge` as a **single-band** `fresco_protocol::TextureFormat::R8Unorm` slot (`width * height <= MAX_BAND_BYTES = 16_773_120` B; never band-split; always bypasses `ShmSlotRing` and `convert_to_rgba8`; never auto-installs `ATRIUM_CORE_TEXTURE`; accounted at `1 B/px` in `TextureBudget` with full rollback on error).
  - `SlotUpdateRegion` enforces exact format parity with the bound slot (`PixelFormat::R8` ↔ `R8Unorm` with `FEATURE_GLYPH_RUN`; 32-bit formats ↔ `Rgba8UnormSrgb`), enforces `pixels.len() <= MAX_BAND_BYTES`, rolls back the pixel cache atomically on Fresco error, and marks `scene_ops_dirty = true` (`pending_damage = None`) so full-window present picks up the updated atlas.
  - `NodeSetSurface`, `NodeSetTextureXf`, and `NodeSetTexturePersp` reject `R8Unorm` slots so glyph atlases are never sampled as opaque-red RGBA quads.
- **`NODE_SET_GLYPH_RUN` (`op = 0x001B`, gated by `FEATURE_GLYPH_RUN`):**
  - **Wire layout (`34 + glyph_count × 32` B LE, max `131_106` B):**
    - Header (`34` B): `0..2 op (0x001B)` | `2..6 node_id u32` | `6..10 x f32` | `10..14 y f32` | `14..18 atlas_slot_id u32` | `18..22 atlas_width u32 (1..=8192)` | `22..26 atlas_height u32 (1..=8192)` | `26..30 rgba [u8; 4]` (sRGB straight alpha) | `30..34 glyph_count u32 (<= 4096)`.
    - Per glyph (`32` B): `+0 dx f32` | `+4 dy f32` | `+8 atlas_u u32` (bit 31 = `GLYPH_COLOR_FLAG = 0x8000_0000`) | `+12 atlas_v u32` | `+16 atlas_w u32` | `+20 atlas_h u32` | `+24 bearing_x f32` | `+28 bearing_y f32`.
  - **Hostile validation (`peregrinus-wire`):** Checks `b.len() >= 34`, `glyph_count <= MAX_GLYPH_RUN_GLYPHS (4096)`, and exact `b.len() == 34 + glyph_count * 32` **before** `Vec::with_capacity`; requires finite coordinates within `±MAX_SCENE_COORD (32_768.0)`; validates `(atlas_u & !GLYPH_COLOR_FLAG) + atlas_w <= eff_w` and `atlas_v + atlas_h <= eff_h` with checked `u32` addition, where `(eff_w, eff_h) = (atlas_width / 2, atlas_height / 2)` when `GLYPH_COLOR_FLAG` is set (`fresco_protocol::color_atlas_dims`) and `(atlas_width, atlas_height)` otherwise.
  - **Bridge translation (`peregrinus-bridge`):** Requires `FEATURE_GLYPH_RUN`, verifies `atlas_slot_id` is bound in the same window as a single-band `R8Unorm` slot matching `(atlas_width, atlas_height)`, linearizes `rgba` via IEC 61966-2-1 (`srgb_to_linear_rgba`), calls `scene_v2.plan_leaf` before allocating/opening a Fresco frame, emits `fresco.scene_node_glyph_run(fnode, GlyphRunParams)` (`ATRIUM_TEXT_GLYPH_RUN = 0x2000`), and commits `NodeKind::GlyphRun`.
  - **Color-emoji twin slot pairing (`COLOR_ATLAS_SLOT_XOR = 0x0800_0000`):** `fresco-scene-server` strips `GLYPH_COLOR` unless the RGBA8 color-emoji atlas is bound in the same window at `fresco_protocol::color_atlas_slot(r8_fslot) = r8_fslot ^ 0x0800_0000`. `peregrinus-bridge` caps `alloc_fresco_slot()` strictly `< 0x0800_0000` (so base slots `1..0x0800_0000` and XOR twin slots `0x0800_0001..0x1000_0000` are globally disjoint), binds single-band `guest_slot` at `twin_fslot ^ 0x0800_0000` whenever `guest_slot ^ 0x0800_0000` is already bound in the same window (order-independent involution, suppressing redundant `slot_clear` on in-place rebinds), and bypasses `ShmSlotRing` for an RGBA8 slot whose twin is an `R8Unorm` atlas so incremental `SlotUpdateRegion` patches on the color atlas work even when `use_shm_slots = true`.
- **`NODE_SET_TEXTURE_PERSP` (`op = 0x001C`, gated by `FEATURE_TEXTURE_PERSP`):**
  - **Wire layout (`83` B exact LE):** `0..2 op (0x001C)` | `2..6 node_id u32` | `6..10 slot_id u32` | `10..46 homography [f32; 9]` (row-major forward $H: [0,1]^2 \times \{1\} \to (X, Y, W)$) | `46..62 uv_rect [f32; 4]` | `62..66 opacity f32` | `66..67 has_clip u8 (0|1)` | `67..83 clip [f32; 4]` (zeroed when `has_clip == 0`).
  - **Hostile validation (bit-for-bit identical to `fresco_protocol::TexturePerspParams::validate()`):** All 9 homography entries, 4 `uv_rect`, `opacity`, and optional 4 `clip` floats finite; `|h[6..9]| <= 64.0`; `|h[0..6]| <= 2_097_152.0` (`32_768.0 * 64.0`); `|det_f64(H)| >= 1.0 / 4096.0`; for all 4 unit-square corners `(0,0), (1,0), (0,1), (1,1)` in `f64`, `W >= 1e-3_f64`, `|X/W| <= 32_768.0`, `|Y/W| <= 32_768.0`, and non-empty projected AABB (`max_x > min_x && max_y > min_y`); `uv_rect` in `[0, 1]` non-inverted; `opacity` in `[0, 1]`; optional `clip` in `[-32_768.0, 32_768.0]` non-inverted.
  - **Bridge translation (`peregrinus-bridge`):** Requires `FEATURE_TEXTURE_PERSP`, resolves `(fresco_slot_id, eff_uv)` via `resolve_texture_xf_slot` (supporting single-band RGBA8, `ShmSlotRing`, and band-contained multi-band UV remapping while rejecting `R8Unorm` and band-straddling UVs), validates `TexturePerspParams`, calls `scene_v2.plan_leaf` before allocating/opening a Fresco frame, emits `fresco.scene_node_texture_persp(fnode, params)` (`ATRIUM_CORE_TEXTURE_PERSP = 0x100F`, inline in Fresco's 80-byte `Op` as `KIND_TEXTURE_PERSP = 10u`, `meta.w = floatBitsToUint(m22)`, 0 RDNA4 VGPR scratch spill, CPU reference == Tier-2 SPIR-V bit-exact parity), and commits `NodeKind::TexturePersp`.

#### 12.9.3 Authenticated Sideband Channel (`gsk_sideband.rs`) & Pure-MIT GSK Preload (`vaahana-gsk-preload`)

- **Sideband channel (`vaahana-agent/src/gsk_sideband.rs`):** Listens on `/run/atrium-gsk.sock` (`0o600`, symlinked to `$XDG_RUNTIME_DIR/atrium-gsk.sock`, advertised via `ATRIUM_GSK_SOCK`). Authenticates every client with `SO_PEERCRED` (`pid`, `uid`). Packet layout: 20 B LE header (`packet_len u32 [16..=16 MiB]`, `wl_surface_id u32 (!= 0)`, `width u32 [1..=8192]`, `height u32 [1..=8192]`, `scale_120 u32 [30..=1200]`) + body of strictly `FEN_TAG_BLOB (3)` and `FEN_TAG_OP (2)` records, from which the server derives the required feature mask. Multiple unconsumed frames for the same `(peer_pid, wl_surface_id)` on the same persistent connection (`conn_id != 0`) are **coalesced** in arrival order (appending delta records, unioning `required_features`, and keeping latest-wins `width`/`height`/`scale_120`) within `MAX_RECORDS_PER_FRAME` (`16_384`), `MAX_SIDEBAND_FRAME_BYTES` (`16 MiB`), and `MAX_STORE_BYTES` (`64 MiB`), failing closed (disconnecting the peer and clearing its buffered frames so `SidebandClient` reconnects and resets retained state) if any cap is exceeded; frames arriving on a fresh connection replace any buffered entry. On `wl_surface.commit`, if a matching `(peer_pid, wl_surface_id, width, height)` frame is pending and all required feature bits are advertised by the host, `wayland_shim` emits the retained `FEN1` v2 frame instead of uploading SHM pixels and fires `wl_callback.done` on host `FEN_TAG_ACK`; otherwise it falls back transparently to Wayland SHM/GPU.
- **Pure-MIT interposer (`vaahana/crates/vaahana-gsk-preload`, `libatrium_gsk.so`):** `license = "MIT"`, `libc`-only runtime dependency, zero build-time GTK/Cairo/Pango `DT_NEEDED` linkage (verified via `readelf -d`). Lazily resolves `gsk_renderer_render`, `gsk_renderer_get_surface`, `gdk_wayland_surface_get_wl_surface`, `wl_proxy_get_id`, `gsk_render_node_*`, `gsk_render_node_draw`, and minimal Cairo/Pango getters via `dlsym` (optional GTK 4.14+ path symbols); transparently forwards to `real_gsk_renderer_render` if any required symbol is unavailable.
- **`GskRenderNode` walker & per-node fallback:** Decoupled behind a `NodeApi` trait for 100% host unit testability:
  - `CONTAINER` → `GROUP` + ordered `PLACE`; `COLOR` → `RECT_ROUNDED (r = 0)`.
  - `ROUNDED_CLIP` → uniform-radius single-`COLOR` child folds to `RECT_ROUNDED (r)`, else `GROUP(ALPHA_MASK)` + cubic-Bézier rounded-rect `FILL`.
  - `CLIP` → `GROUP` with `clip`; `OPACITY` → `GROUP(ISOLATE, opacity)`.
  - `TRANSFORM` → 2D (`IDENTITY`/`2D_TRANSLATE`/`2D_AFFINE`) to `GROUP` 2×3 affine; 3D/projective collapsed to $z = 0$ planar homography $H$ → `NODE_SET_TEXTURE_PERSP (0x001C)` (direct child `TEXTURE` pass-through or subtree rasterization).
  - `BORDER` → `FILL` (outer minus inner rounded-rect ring); `LINEAR_GRADIENT`/`RADIAL_GRADIENT` → `FILL` gradient paint; `FILL`/`STROKE` (GTK 4.14+) → `FILL` (`gsk_path_foreach`).
  - `TEXTURE`/`TEXTURE_SCALE` → cached slot + `TEXTURE_XF`.
  - `TEXT` → `NODE_SET_GLYPH_RUN (0x001B)` backed by per-process shelf-packed `R8` (monochrome) + `RGBA8` (`^ 0x0800_0000` color-emoji) glyph atlases incrementally updated via `SLOT_UPDATE_REGION`.
  - `CAIRO`/`BLUR`/`OUTSET_SHADOW`/`INSET_SHADOW`/`BLEND`/`GL_SHADER`/unknown → **per-node** `gsk_render_node_draw` into a tight node-bounds slot + `TEXTURE_XF` (zero whole-window taint), preserving stable structural/pointer-identity retained node IDs across frames.

#### 12.9.4 Bounds & Caps Table

| Constant / Limit | Value | Enforcement Layer |
| --- | --- | --- |
| `MAX_GLYPH_RUN_GLYPHS` | `4_096` (`34 + 4096 × 32 = 131_106` B) | `peregrinus-wire` (`0x001B` decode & validate) |
| `GLYPH_COLOR_FLAG` | `0x8000_0000` | `peregrinus-wire` / `fresco-protocol::GLYPH_COLOR` |
| `COLOR_ATLAS_SLOT_XOR` | `0x0800_0000` | `peregrinus-bridge` (`next_fresco_slot < 0x0800_0000`) / `fresco-protocol::color_atlas_slot` |
| `R8` atlas max single-band size | `MAX_BAND_BYTES` (`16_773_120` B; dims `1..=8192`) | `peregrinus-bridge` (`SlotSetBlob` / `SlotUpdateRegion`) |
| `TexturePersp` `MAX_COORD` / `MAX_PROJ` / `MAX_HOMOG_XY` | `32_768.0` / `64.0` / `2_097_152.0` | `peregrinus-wire` (`0x001C`) & `fresco-protocol::TexturePerspParams` |
| `TexturePersp` `MIN_DET` / `W_MIN` | `1.0 / 4096.0` / `1e-3` (in `f64`) | `peregrinus-wire` (`0x001C`) & `fresco-protocol::TexturePerspParams` |
| Sideband packet size (`atrium-gsk.sock`) | `16..=16 MiB` (`16_777_216` B) | `vaahana-agent/src/gsk_sideband.rs` |
| Sideband concurrency & queues | `64` conns, `64` surfaces/PID, `1` pending slot/surface (same-conn bounded delta coalescing `<= 16_384` recs / `16 MiB` frame / `64 MiB` store, fail-closed disconnect+reset on overflow; cross-conn replaces) | `vaahana-agent/src/gsk_sideband.rs` |
| Portal IPC frame (`vaahana-portal-bridge.sock`) | `<= 64 KiB` | `vaahana-agent` (`wayland_shim` ↔ `session_bus`) |

#### 12.9.5 Licensing, Invariants I1–I6 & Verification

- **Permissive licensing:** Zero GPL, LGPL, or OFL code or build-time dependencies in Atrium base, `peregrinus-*`, `vaahana-agent`, or `vaahana-gsk-preload` (pure-MIT `cdylib` with `libc`-only `DT_NEEDED` and runtime `dlsym` against user-installed guest GTK4; icons sourced from Atrium's MIT `fonts/phosphor/Phosphor.ttf`; verified via `python3 scripts/licence-audit.py`).
- **Invariants I1–I6 preserved:**
  - `I1`/`I3`: Zero changes to `portcullisd`, `jaild`, `jaild.policy.toml`, `portcullis-toml`, or `vaahana-virt`. `ATRIUM_CORE_TEXTURE_PERSP (0x100F)` is a generic Fresco primitive (also exposed in Pergola as `Node::ImagePersp`), not a foreign-app special case.
  - `I2`: `peregrinus-wire`, `peregrinus-bridge`, `fresco-scene-server`, and `fresco-compute` enforce all wire, geometry, slot-format, twin-slot, and `96 MiB` texture budget bounds server-side; the guest sideband channel is `SO_PEERCRED`-authenticated per PID/UID inside the guest micro-VM.
  - `I4`/`I5`: Ephemeral theme, fontconfig, and icon staging lives strictly inside each guest micro-VM's ephemeral `$XDG_CONFIG_HOME` / `$XDG_DATA_HOME` with zero cross-persona host state.
  - `I6`: Zero kernel or kmod changes.
- **Verification:** `peregrinus-wire`, `peregrinus-bridge`, and `peregrinus-runtime` unit/hostile suites; `fresco-compute/tests/texture_persp.rs` (CPU reference == Tier-2 SPIR-V bit-exact parity + `rdna4_regs` 0 scratch dwords); `pergola/tests/atrium_token_parity.rs` (including GTK CSS and Qt QPalette/QSS token parity); `scripts/peregrinus-scenegraph-ui-check.sh`; `scripts/peregrinus-e2e-runner.sh --tier all` (with GTK4 GSK / `GLYPH_RUN` / `TEXTURE_PERSP` / `portal.Settings` / `org.gtk.Menus` E2E scenarios); `vaahana-agent` & `vaahana-gsk-preload` suites + `readelf -d`; and `python3 scripts/licence-audit.py`.

### 12.10 Qt 6 / Qt 5 & KDE/Kirigami Atrium Integration

Linux Qt 6, Qt 5 (Widgets and Qt Quick / QML), and KDE/Kirigami applications running inside Vaahana micro-VMs share the exact same host `FEN1` v2 wire, `peregrinus-bridge`, `frescod`, and `forum-bar` / `forum-wm` infrastructure introduced in §12 and §12.9 with **zero host wire or bridge protocol changes** for Phase 1.

#### 12.10.1 Phase 1 — Wayland Protocols, DBusMenu Lifting & Atrium Qt Staging (Pure MIT, ON by Default)

- **Wayland protocol completion (`vaahana-agent/src/wayland_shim.rs`):**
  - **`wp_viewporter` (v1, registry global `13`):** Implements `get_viewport`, `set_source`, `set_destination`, and `destroy` with strict protocol validation (`viewport_exists = 0`, `bad_value = 0`, `no_surface = 2`, `-1` reset, bounded by `MAX_SURFACE_DIM`) and double-buffered logical-size latching on `wl_surface::commit`, paired with `wp_fractional_scale_manager_v1` (global `12`) so Qt 6.5+ fractional HiDPI activates cleanly.
  - **`org_kde_kwin_appmenu_manager` (v1, registry global `14`):** Implements `create`, `set_address(service_name, object_path)`, and `release` with strict D-Bus bus-name and object-path validation (`<= 255` B, ASCII, no control chars). Forwards registrations over `portal-bridge.sock` via `PORTAL_MSG_DBUSMENU_REGISTER = 4` / `PORTAL_MSG_DBUSMENU_UNREGISTER = 5` (bounded cache `<= 64` windows with replay to late-connecting portal clients and automatic cleanup on `release`, `wl_surface::destroy`, and client disconnect).
  - **Server-side decorations (`zxdg_decoration_manager_v1`):** Qt Wayland prefers `SERVER_SIDE = 2` natively; `QT_WAYLAND_DISABLE_WINDOWDECORATION=1` acts as a secondary guard.
- **Global DBusMenu lifting (`vaahana-agent/src/{dbus_wire.rs,session_bus.rs}`):**
  - Bounded recursive `com.canonical.dbusmenu` `GetLayout` (`u(ia{sv}av)`) decoder (`MAX_DBUSMENU_DEPTH = 4`, `MAX_DBUSMENU_NODES = 256`, `MAX_DBUSMENU_BYTES = 65_536`, `MAX_DBUSMENU_SHORTCUT_PARTS = 8`) in `dbus_wire.rs`.
  - Owns `com.canonical.AppMenu.Registrar` (`/com/canonical/AppMenu/Registrar`) alongside `org.freedesktop.portal.Desktop`, serving `RegisterWindow`, `UnregisterWindow` (owner-checked against `sender` to prevent cross-client spoofing), and `GetMenuForWindow`.
  - Handles both Wayland `PORTAL_MSG_DBUSMENU_REGISTER` and D-Bus `RegisterWindow`, subscribes to `com.canonical.dbusmenu.{LayoutUpdated,ItemsPropertiesUpdated}` with per-window in-flight/dirty `GetLayout` coalescing (capping concurrent `GetLayout` RPCs at 1 per window so bursty menu construction never trips `dbus-daemon`'s `max_replies_per_connection`), translates Qt `&` mnemonics, separators, checkmark/radio toggles, and `aas` shortcuts (`["Control", "S"]` → `"Ctrl+S"`) into `FEN_TAG_APP_MENU`, dispatches `FEN_TAG_APP_MENU_PICKED` back as `com.canonical.dbusmenu.Event(item_id, "clicked", Variant(""), 0)`, and clears active menus on unique-name `NameOwnerChanged` disconnect. (This also lifts Electron / Chromium `com.canonical.dbusmenu` bars automatically.)
- **Atrium Qt/KDE presentation staging (`vaahana-agent/src/{atrium_qt_theme.rs,atrium_theme.rs}`):**
  - Consumes `LIGHT_PALETTE` and `DARK_PALETTE` directly from `atrium_theme.rs` (single source of truth locked by `pergola/tests/atrium_token_parity.rs::qt_atrium_theme_token_parity`).
  - Stages world-readable (`0755`/`0644`) `qt6ct/{qt6ct.conf,colors/Atrium-{Light,Dark}.conf,qss/{atrium-{light,dark}.qss,check-on-accent.svg,radio-on-accent.svg,caret-down-{light,dark}.svg}}`, matching `qt5ct/` files, `qtquickcontrols2.conf` (`Style=Fusion` + `[Fusion\Palette]`), and `kdeglobals` (`KColorScheme` + `IBM Plex Sans`/`Mono` at Qt5/Qt6-compatible legacy Regular weight `50` + `Atrium-Phosphor` + `widgetStyle=Fusion`), symlinked into ephemeral `$XDG_CONFIG_HOME` without modifying `$HOME/.config` and flipped live on `FEN_TAG_APPEARANCE` via `atrium_theme::sync_active_theme_mode(dark)`.
  - Sets `QT_QPA_PLATFORM=wayland`, `QT_STYLE_OVERRIDE=Fusion`, `QT_QUICK_CONTROLS_STYLE=Fusion`, `QT_QUICK_CONTROLS_CONF`, `QT_WAYLAND_DISABLE_WINDOWDECORATION=1`, and auto-detects `QT_QPA_PLATFORMTHEME` in strict installed-plugin priority order (`qt6ct` → `gtk3` → `xdgdesktopportal`, or `qt5ct` on Qt5-only guests), respecting caller overrides and never naming an uninstalled plugin.
- **Licensing & verification:** Phase 1 (Vaahana `main` `9d1308c`) is 100% pure MIT Rust inside `vaahana-agent` with zero Qt build-time linkage or LGPL/GPL dependencies (`python3 scripts/licence-audit.py`: 0 failing). Verified with `vaahana-agent` **132/132**, `pergola` token parity **9/9**, `scripts/peregrinus-scenegraph-ui-check.sh` **11/11**, and live Ubuntu 24.04 Light & Dark captures through `vaahana-agent` → `peregrinus-bridge` → `fresco-compute` (Qt 6 controls showcase, unmodified `/usr/bin/qt6ct`, and live `FEN_TAG_APP_MENU` lifting for Qt 6 and unmodified Qt 5 `/usr/bin/featherpad`).

#### 12.10.2 Phase 2A — Opt-In Pure-MIT Qt 6 `QPainter` → Fresco Vector Scenegraph Sideband (Vaahana `main` `fa63523`)

- **Shared pure-MIT sideband crate (`vaahana/crates/vaahana-scene-sideband`):** Extracted the common FEN1 v2 wire encoder (`wire.rs`), SHA-256 content hasher (`sha256.rs`), dual shelf-packed R8 + paired RGBA8 color-emoji glyph atlas (`atlas.rs`), structural retained-node/slot cache (`retained.rs`), `MSG_NOSIGNAL` Unix-stream client (`sideband_client.rs`), pixel converters (`pixel.rs`), and primitive types (`types.rs`) out of `vaahana-gsk-preload`, reused by both `vaahana-gsk-preload` (`libatrium_gsk.so`) and `vaahana-qt-preload` (`libatrium_qt.so`) with zero duplicated wire/atlas logic (**19/19** unit tests).
- **Pure-MIT Qt 6 interposer (`vaahana/crates/vaahana-qt-preload`, `libatrium_qt.so`):**
  - `license = "MIT"`, `libc`-only runtime linkage (`readelf -d`: `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, `ld-linux-x86-64.so.2`; zero `libQt6*`, zero `libstdc++`, zero `libwayland*`, zero Qt headers or LGPL/GPL dependencies).
  - **Opt-in activation (OFF by default):** Enabled only when `ATRIUM_QT_SCENEGRAPH=1` (via guest kernel cmdline `vaahana.qt_scenegraph=1` or explicit env), wired in `vaahana-agent/src/{guest_setup.rs,main.rs}` with composable `LD_PRELOAD` merging alongside `libatrium_gsk.so` and opt-in `QT_QUICK_BACKEND=software` (respecting caller overrides). Targets Qt 6 only (`@@Qt_6` versioned public symbols); Qt 5 and non-Qt processes pass through untouched.
  - **Load-time vtable verification & Dual-Write `QBackingStore` proxy:** Verifies `_ZTV12QPaintDevice`, `_ZTV12QPaintEngine`, and `_ZTV24QPlatformNativeInterface` against public `@@Qt_6` slot addresses at load time (failing closed permanently to passthrough hooks on any mismatch). Interposes `QBackingStore::{beginPaint,paintDevice,endPaint,scroll,flush,~QBackingStore}` and `QPainter::{save,restore,setRenderHint,setRenderHints}`, driving a Dual-Write proxy `QPaintEngine` that simultaneously forwards every draw to Qt's backing `QImage` (for zero-flicker automatic SHM fallback on any taint or unsupported op) while recording a bounded vector display list (`MAX_QT_OPS = 2048`, `MAX_PARTIAL_LAYERS = 8`, bounded single- and multi-rect partial `QRegion` clips via `QPainterPath::addRegion` → `GROUP_FLAG_ALPHA_MASK`).
  - **Native vector & glyph translation (`paint_engine.rs`, `glyphs.rs`, `translator.rs`):** Translates rounded rects (`RECT_ROUNDED`), arbitrary fills and `QPainterPathStroker` strokes (`FILL` / `FILL_TRANSFORM` with solid, linear, and radial gradients), affine/projective `QImage`/`QPixmap` draws (`TEXTURE_XF` / `TEXTURE_PERSP`), opacity/clip scopes (`GROUP`), and `drawTextItem` via `QTextLayout` + `QRawFont::alphaMapForGlyph` into integer physical-pixel-snapped `NODE_SET_GLYPH_RUN` (`0x001B`) backed by the R8 + paired color-emoji RGBA8 twin atlas (`SLOT_UPDATE_REGION`).
- **Cross-socket ordering & pipelined commit synchronization (`vaahana-agent/src/{gsk_sideband.rs,wayland_shim.rs}`):**
  - `GskSidebandServer::take_frame` checks per-PID `in_flight` / readable socket state and pending accepts with a bounded `Condvar` sync barrier (`50 ms` max; `0 µs` for idle/non-sideband peers) so `wl_surface::commit` on `wayland-0` never races ahead of `atrium-gsk.sock`.
  - Tracks `coalesced_count` / `consume_absorbed_commit` across pipelined double-buffered commits and ignores post-attach metadata-only `wl_surface::commit()` (no buffer, no damage, no frame callback), eliminating spurious SHM fallbacks on both Qt 6 and GTK4 while disconnecting immediately on tainted frames.
- **Verification & zero host changes:** Zero changes to `peregrinus-*`, `fresco-*`, `portcullisd`, `jaild`, or `vaahana-virt`. Host suites (`RUSTFLAGS="-D warnings"`): `vaahana-scene-sideband` **19/19**, `vaahana-gsk-preload` **22/22** integration + unit tests, `vaahana-qt-preload` **61/61** unit + **13/13** sideband roundtrip tests, `vaahana-agent` **141/141**, `scripts/peregrinus-scenegraph-ui-check.sh` **11/11** (`pergola` **9/9** + `peregrinus-bridge` **74/74**), and `python3 scripts/licence-audit.py --offline` (**0** failing across both Atrium `pergola` and `vaahana`). Live Ubuntu 24.04 Qt 6.4.2 end-to-end captures through `libatrium_qt.so` → `vaahana-agent` → `peregrinus-bridge` → `fresco-compute` verified **`texture: 0`** pure native Fresco vector rendering + crisp pixel-snapped typography on all 4 captures: `qt6_atrium_showcase.py` Light (`840×578`, `rect: 321`, `fill: 635`, `group: 187`, `place: 1069`, `glyph_run: 101`, `texture_xf: 12`, `APP_MENU` lifted) & Dark (`840×574`, identical vector counts + `APP_MENU`), and unmodified `/usr/bin/qt6ct` Light (`735×636`, `rect: 295`, `fill: 764`, `group: 213`, `place: 1190`, `glyph_run: 110`, `texture_xf: 38`) & Dark (`735×640`, `rect: 168`, `fill: 440`, `group: 118`, `place: 693`, `glyph_run: 62`, `texture_xf: 23`).


