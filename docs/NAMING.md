# Atrium — naming reference

Canonical vocabulary for the Atrium platform. Every component in this table has a Latin / classical-architecture name and a clearly-defined scope. New components added to the platform should follow the same pattern.

## The OS and its core layers

| Component | Name | Latin meaning | Scope |
|---|---|---|---|
| **The OS** | **Atrium** | central courtyard of a Roman house | the integrated platform |
| **Display protocol** | **Fresco** | wall painting in lime plaster | retained-mode scenegraph protocol; what apps speak to render |
| **UI toolkit** | **Pergola** | ornamental garden structure with cross-beams | the framework apps grow widgets on; emits Fresco scenegraph messages |
| **IPC substrate** | **Aqueduct** | Roman water-distribution structure | OS-agnostic envelope + class registry + CAS upload that all Atrium services ride; portable across BSDs / Linux / non-POSIX |
| **Content-addressed filesystem** | **Tessera** | a single mosaic tile | per-file content-addressed dedup |
| **Microkernel** *(research track, design only, 2026-12-18)* | **Columen** | ridge beam of a roof; the mainstay | the new Rust capability microkernel ([spec](spec/atrium-microkernel.md)); FreeBSD remains the shipped kernel. Its isolation unit is the *cell* |
| **Log on Columen** *(proposed 2026-12-29)* | **Acta** | the *Acta diurna*, Rome's posted daily record | the cell that keeps the last lines of every service, `columen/cells/log` ([spec](spec/columen-log.md)) |
| **Machine description** *(proposed 2026-12-30)* | **Forma** | the Roman land surveyors' official map of a place | Atrium's own files that say what a board has, in place of device trees ([spec](spec/forma.md)) |
| **Kernel/userspace GPU ABI** | (unnamed; just "Atrium GPU ABI") | — | the boundary the Fresco server uses to talk to native FreeBSD GPU drivers |
| **Third-party app platform** | **Insula** | Roman multi-unit apartment building | the contract + services third-party apps target; umbrella over Limen / Tabellarius / Loculus / Concursus / Nomenclator |

## System services (daemons)

| Service | Name | Latin meaning | Role |
|---|---|---|---|
| **Jail launcher** | **Portcullis** | (medieval English) heavy iron gate | reads `atrium.toml` manifest, builds the jail, enforces capability gating |
| **System IPC bus** | **Castellum** | aqueduct distribution junction | message bus between system services and apps; capability-gated, per-slot ring shape |
| **Login screen** | **Vestibulum** | entry hall | the login UI (Insula app): collects credentials. GUI on Fresco + a CLI frontend (tty/serial, the display-down fallback) |
| **Session manager** | **Ostiarius** | the Roman doorkeeper who guarded the entrance & controlled who came in | the privileged display-manager / orchestrator (a trusted system service, NOT an Insula app): on auth, binds the seat + requests Portcullis→jaild to launch the session (Forum + Choragus + apps for GUI; a zsh console-shell for CLI). Never execs — jaild is the sole launcher. *Vestibulum is the entrance hall; the Ostiarius admits you and sets up your stay.* |
| **Audio server** | **Lyra** | stringed instrument | per-stream submission, content-addressed sample buffers |
| **Audio policy / session layer** | **Choragus** | the citizen who organised, arranged & directed the chorus in Greek theatre | the "audio window manager" — routing, ducking, per-app volume, hotplug-follow, exclusive-claim; mechanism/policy split from lyrad (the RT engine). *Lyra plays; the Choragus arranges who plays.* |
| **Calendar store** | **Fasti** | Roman calendar | Per-persona local appointments and holds for Calendar. [Calendar spec](spec/calendar.md) |
| **Contacts store** | **Album** (proposed) | Roman public list of names | Per-persona contacts; the window, the contact picker and completion go through it. [Contacts spec](spec/contacts.md) |
| **Clipboard** | **Tabula** | wax tablet | clipboard service; entries are CAS blobs, multi-format |
| **Notifications** | **Praeco** | town crier / herald | toast notifications + history |
| **Package manager** | **Opifex** | craftsman / maker | fetch + verify + install + rollback of jail trees |
| **Source-build & recipe orchestrator** *(proposed 2026-12-06)* | **Fabrica** | Roman workshop / manufactory | unified Rust source-build and catalog-rebuild tool (`portcullis/fabrica`, CLI `fabrica`, no daemon): air-gapped 4-phase builds from declarative `recipe.toml` or signed `Release.source` provenance (`opifex source <id>`), always emitting unsigned `.insula` bundles for offline signing or verified local rebuilds. *Fabrica builds the bundle; Opifex verifies and installs it.* See `docs/spec/fabrica.md` |
| **OS installer** | **Conditor** | founder / builder of a house or city | live-media-only OS installer: privileged host daemon `conditord` (never enabled on installed OS), jailed Pergola GUI `atrium-install`, and serial/console fallback `atrium-install-tui`, plus first-boot OOBE handoff (`atrium-oobe` / `ostiarius` + `arcad`). *Conditor founds the machine; Opifex tends its packages.* See `docs/spec/conditor.md` |
| **Settings** | **Curia** | senate house | system + per-app settings store |
| **Performance & posture broker** *(proposed 2026-12-08)* | **Moderamen** | control, governance, helm (*moderāmen*) | `moderamend` (`_moderamen`, unprivileged): session performance, power posture, and Game Mode `FocusLease` coordinator across Laminar (`/dev/laminar-ctl`), `frescod`, `choragusd`, `memfed`, `jaild` (`rctl`/`dummynet`), and `praecod` (fd + TTL-scoped, fail-closed; zero game logic in `portcullisd`). See `docs/spec/game-mode.md` and `docs/spec/atrium-power-posture.md` |
| **File manager** | **Scrinium** | document chest | jailed file picker + browser |
| **Shell (wallpaper + statusbar + dock)** | **Forum** | public plaza | the visible desktop chrome |
| **Persistent session service** | **Stoa** | (Greek) covered colonnade — public gathering space where people came and went | long-lived shell sessions on the host; clients attach/detach/roam, scrollback persists in Tessera; subsumes terminal emulator + remote-shell client |
| **Embed broker** | **Limen** | threshold, doorway | mediates cross-jail Fresco surface composition (Insula's iframe replacement); typed embed roles, capability-gated launch |
| **Push broker** | **Tabellarius** | Roman courier / letter-carrier | device-wide push relay; decrypts remote pushes, delivers via Aqueduct to target Insula app |
| **Wallet** | **Loculus** | small carried purse / box for valuables | user-curated data items (addresses, payment methods, profiles); powerbox autofill — apps see only items the user picked |
| **Secret store** *(proposed 2026-11-05)* | **Arca** | strongbox | the one system store for every secret: keys (used, never released), passwords, cookies, tokens; bearer secrets reach only their bound server through a courier. See `docs/spec/arca.md` |
| **Hypervisor** *(dropped 2026-12-01)* | **Solum** | ground, floor | retired before implementation in favor of native FreeBSD security primitives (`tpm-boot.md`, in-kernel IOMMU, `jail-sysfil`). Historical spec: `docs/spec/solum.md` |
| **Sandboxed fetcher** *(accepted 2026-11-06)* | **Nuntius** | messenger | the system's jailed URL fetcher: one instance per client, address-pinned, no LAN unless granted, no credentials (Arca's courier presents those); streams, ranges with resume, timeouts and retries. Grew out of navigator-fetchd. See `docs/spec/nuntius.md` |
| **Bluetooth service** *(accepted 2026-11-07)* | **Vinculum** | bond, link (what pairing makes) | the system Bluetooth stack, all user space, Rust: `vinculum-hci` (per-controller transport + firmware), `vinculumd` (host: pairing, L2CAP, GATT, per-device profile permissions), `vinculum-audio` (A2DP/AVRCP/HFP/LE Audio to Lyra); HID goes to Tactus. Usable on stock FreeBSD as a port. See `docs/spec/bluetooth.md` |
| **Identity verification** *(accepted 2026-11-13)* | **Sigillum** | a personal seal, pressed into wax to prove a document was yours | security keys (FIDO2/U2F), smartcards and USB tokens (PIV, OpenPGP), fingerprint sensors: `sigillumd` (broker, no devices), one jailed driver per device (`sigillum-fido`, `sigillum-ccid`, `sigillum-bio`), `sigillum-ui` (trusted sheets, PIN entry). Keys Atrium holds stay in Arca. See `docs/spec/sigillum.md` |
| **Wi-Fi** *(accepted 2026-11-13)* | **Aura** | breeze, the moving air | Atrium's own Wi-Fi stack: Rust kmods per chip family (`aura_mt79`, `aura_intel`, `aura_sim`) over a shared data-path core `aura_wlan`; jailed `aura-mlme` (all frame/IE parsing, no secrets) and `aura-keys` (WPA2/WPA3 handshakes, credentials from Arca); configured only through `atrium-net`. No net80211, no wpa_supplicant. See `docs/spec/wifi.md` |
| **VPN** *(proposed 2026-11-15)* | **Crypta** | a covered, hidden passage (the Roman *cryptoporticus*) | VPN client: `cryptad` (manager, profiles, no network), one jailed user-space engine per tunnel (`crypta-wg`, `crypta-ac`, `crypta-gp`, later `crypta-ike`) on `tun`; keys in Arca, host changes applied by `atrium-net`. See `docs/spec/vpn.md` |
| **Backup** *(proposed 2026-12-22)* | **Horreum** | a Roman storehouse, where grain was kept safe for later | hourly sealed backups of each persona to an attached disk and restore: `horreumd` (own uid, no key, no network), tessera_fs sealed SEND/RECEIVE, a Curia pane and `backup` command. See `docs/spec/backup.md` |
| **Device assignment** *(accepted 2026-11-13)* | **Dispensator** | the household steward who handed out the stores | `dispensatord`: reads typed device events, matches each device against `devices.d` rules and gives it to exactly one owner (a jailed driver started through jaild, or one node shown to a service); unmatched devices go to nobody. See [spec/device-assignment.md](spec/device-assignment.md) |
| **Removable-media filesystems** *(D5b, 2026-11-13)* | **Capsa** | the cylindrical case a Roman carried scrolls in | jailed Rust readers/writers for media the machine does not trust: FAT12/16/32 and exFAT read-write, read-only Tessera, behind FUSE servers that jaild mounts from outside. Crates under `capsa/` (`capsa-fat` first). See [spec/device-assignment.md](spec/device-assignment.md) §4.6, §6.4 |
| **Foreign-library host** *(accepted 2026-11-11)* | **Hospes** | host, and guest: the one who takes in a stranger under house rules | runs one closed Linux `.so` (Cisco's OpenH264, the Widevine CDM) in a libc-free, capability-mode Rust process with its own ELF loader and glibc-ABI shim; no Linux ABI in the kernel. See `docs/spec/hospes.md` |
| **Foreign-app runtime** *(proposed 2026-12-06)* | **Peregrinus** | foreigner, stranger, traveler from abroad | runs complete Windows (PE32+) and Linux (ELF) CLI & GUI apps inside signed `.insula` Portcullis jails using upstream Vaahana embedded as a library (not forked) via `libperegrinus.so.1` (`org.atrium.runtime.peregrinus`), bridging `FEN1` to Fresco/Tabula/Lyra/Scrinium and wrapping downloads via `peregrinus-wrap`; no Linux ABI in the kernel. See `docs/spec/peregrinus.md` |
| **VM app bridge** *(accepted 2026-12-20)* | **Pons** | bridge | lets an app running in a Vaahana micro-VM (Claude desktop) work on the workspaces the person picked for it: shares their files into the VM and runs commands in their jails through `WorkspaceExec`, via an in-VM MCP server and Vaahana's host side. See `docs/spec/pons.md` |
| **Peer broker** | **Concursus** | a coming-together | symmetric device-to-device channel broker; STUN/TURN-equivalent + signaling + typed role messages |
| **Remote compositor** *(accepted 2026-11-26)* | **Fenestra** | a window, the opening in a wall you look through into another room | remote viewing that streams the Fresco scene, not pixels: `fenestrad` (host: mints, session table, no network), one `fenestra-session` jail per session (QUIC, keys pinned over SSH), `fenestra-net` + `fenestra-view` (viewer, portable to macOS and Linux). See `docs/spec/fenestra.md` |
| **Link opener** *(accepted 2026-11-15)* | **Monstrator** | the guide who showed a visitor the way | `monstratord`: jailed, as `_monstrator`; takes every "open this link in another app" (a press each), picks the app from manifests' `[[links]]` and the person's defaults, asks when there is a choice, and has portcullisd deliver it. See `docs/spec/opening-links.md` |
| **Printing** *(accepted 2026-11-17)* | **Prelum** | a press; in Neo-Latin the printing press (*sub prelo*, "in the press") | driverless printing: `prelumd` (queues and saved printers, parses nothing), per-job `prelum-render` (Folium → rewritten PDF or PWG Raster/URF, no network), per-printer `prelum-ipp` (IPP/IPPS to one pinned address), `prelum-browse` (mDNS, only while looking), `prelum-usb` (IPP over USB), `prelum-sheet` (the `print` Limen role). See `docs/spec/printing.md` |
| **Name resolver** | **Nomenclator** | the Roman servant who whispered names to his master | resolves `atrium-doc://` / `atrium-app://` names through publisher manifests to content hashes |
| **IDE (reference dev environment)** | **Artifex** | skilled artisan / maker — "one who makes," paired with Opifex (the maker of packages) | reference Insula IDE — native Pergola app, Limen-extension model, LSP/DAP host, Stoa-embedded terminal; flagship demonstrator of the no-Electron pitch (§10.9 of insula spec) |
| **Office suite engine** *(accepted 2026-11-14)* | **Officina** | workshop | shared crates (document core, rich text, grid and formulas, drawing, diagramming, converters, PDF) behind the plain-named apps `atrium-write`, `atrium-sheets`, `atrium-slides`, `atrium-diagram`. See `docs/spec/officina.md` and `docs/spec/officina-diagram.md` |
| **Native game engine** *(accepted 2026-12-23)* | **Ludus** | a game; the school where one trains | the runtime games built for Atrium link (`ludus`), its retained scene API (`ludus-scene`) and asset cooker (`ludus-cook`); drawing is `fresco-3d`'s. Existing engines use their own Vulkan as a texture. See `docs/spec/ludus.md` |
| **Web-UI compatibility lane** *(D0–D8 accepted 2026-12-31)* | *(plain names: `web-view`, `org.atrium.webview.engine`, `org.atrium.runtime.webcore`, `atrium-web-pack`)* | — | compatibility lane for existing HTML/CSS/JS apps packaged as signed `.insula` bundles: fixed zero-cap JIT-off Ladybird Limen worker (`web-view` role, per-`(persona, app)` worker uid) reading `ui.pack` via regular-file `SEND_FD` and emitting native Fresco scenes, paired with `libatrium_webcore.so.1` (`org.atrium.runtime.webcore`) or a custom native Core; first-party apps never use it. See `docs/spec/atrium-webview.md` |

## Foundation apps

User-facing apps don't take Latin names — they keep plain descriptive names with an `atrium-` prefix to namespace their binaries:

- `atrium-edit` — text editor
- `atrium-term` — graphical terminal (implemented as `stoactl-gui` against Stoa; see [`spec/stoa.md`](spec/stoa.md))
- `atrium-files` — file browser (built atop Scrinium)
- `atrium-image` — image viewer
- `atrium-pdf` — PDF viewer
- `atrium-calendar` — Calendar. [Calendar spec](spec/calendar.md)
- `atrium-mail` — email (Mail); see [`spec/mail.md`](spec/mail.md)
- `atrium-doc` — document viewer (HTML/Markdown/PDF) — see [`spec/insula.md`](spec/insula.md) §10.6
- `atrium-install` — graphical OS installer (paired with `atrium-install-tui` serial/console fallback, backed by `conditord`); see [`spec/conditor.md`](spec/conditor.md)
- `atrium-oobe` — first-boot setup, TPM/Arca enrollment, and primary persona handoff; see [`spec/conditor.md`](spec/conditor.md)
- `atrium-clock` — clock widget
- ...

The user-facing display name can be unprefixed ("Edit", "Term", "Files"); the binary and package always use the prefix to avoid PATH collisions with traditional Unix tools.

**Exception — platform-demonstrator apps take Latin names.** A user-facing app that is also a *reference implementation / flagship demonstrator* for platform primitives is elevated and gets a Latin name. Current members:

- **Forum** — shell / dock / statusbar (demonstrates Pergola at the chrome layer).
- **Stoa** — persistent sessions (demonstrates long-lived service shape).
- **Artifex** — Insula reference IDE (demonstrates Limen extensions, LSP/DAP-as-Aqueduct, native dev experience without Electron).

These are tagged in the system-services table above; the Latin name signals their dual role as platform-load-bearing applications.

## Cdevs and well-known paths

| Path | Owned by | Purpose |
|---|---|---|
| `/dev/fresco0` | kernel module | transport cdev for the Fresco protocol; jailed apps connect here |
| `/dev/atrium-gpu0` | kernel module | GPU memory + command submission (privileged) |
| `/dev/atrium-display0` | kernel module | modesetting + scanout (privileged) |
| `/dev/atrium-bootfb0` | kernel module | safe-mode linear boot framebuffer (`atrium_bootfb.ko`, GOP/VBE/simplefb) |
| `/dev/atrium-display-tap0` | future, capability-gated | read-only display capture |
| `/dev/atrium-gpu-compute0` | future, capability-gated | per-jail compute access |
| `/var/run/atrium/portcullisd.sock` | Portcullis | jail-management IPC |
| `/var/run/atrium/castellumd.sock` | Castellum | bus admin |
| `/var/run/atrium/{lyrad,choragusd,tabulad,praecod,opifexd,curiad,scriniumd,vestibulumd,stoad}.sock` | respective services | service-specific |
| `/var/run/atrium/moderamen-wm/moderamend-wm.sock` | Moderamen | `forum-wm` Focus Lease IPC (`0666` in `_moderamen`-owned dir outside `/atrium/sockets/`, mounted exclusively into `forum-wm`, planned) |
| `/var/run/atrium/moderamen-status/moderamend-status.sock` | Moderamen | read-only Game Mode status (`0666` in `_moderamen`-owned dir) for cooperative batch daemons and `memoryd` (planned) |
| `/var/run/atrium/{limend,tabellariusd,loculusd,concursusd,nomenclatord}.sock` | Insula services | service-specific (planned) |
| `/atrium/sockets/installer/conditord.sock` | Conditor | live-media-only installer IPC (`0660 root:_installer`, `CLASS_INSTALLER = 22`) |
| `/var/db/atrium/stoa/<user>/<sess>/` | Stoa | per-session metadata + WAL pointers (blobs live in Tessera) |
| `~/.local/share/atrium/apps/*.toml` | user | installed-app manifests |
| `/var/lib/tessera/cas/*` | Tessera | content-addressed blob store |
| `/etc/atrium/` | system | platform-wide config |

## Service users / groups

| User | Purpose |
|---|---|
| `_atrium` | core platform services (display server, Portcullis, Castellum, etc.) |
| `_tessera` | tessera-fs daemon if FUSE-shaped |
| `_installer` | jailed installer UI clients (`atrium-install`, `atrium-install-tui`) on live media |
| `_fabrica` | unprivileged build UID inside disposable air-gapped Fabrica build jails |
| jail UIDs | per-jail isolation; assigned by Portcullis from a configurable range |

Root is needed only for initial hardware bring-up; services drop to `_atrium` at the earliest opportunity.

## Wire-format constant prefixes

| Prefix | What it labels | Scope |
|---|---|---|
| `FRESCO_*` | Fresco protocol opcodes, completion types, blob types, status codes | protocol layer |
| `ATRIUM_*` | platform-level kernel ABI: GPU ioctl numbers, BO flags, display structs | kernel/userspace boundary |

So:
- `FRESCO_CMD_UPLOAD_DMA` (protocol opcode — what apps send)
- `ATRIUM_GPU_IOC_SUBMIT` (kernel ABI — what the server invokes)

These two layers are independent. Apps never touch `ATRIUM_*` names; the kernel never sees `FRESCO_*` opcodes (the server translates).

## Repository names

GitHub org: **`atrium-os`**. Repo names mirror service names where applicable.

| Repo | Contains |
|---|---|
| `atrium-os/atrium` | platform integration: docs, rc.d scripts, default config, `atrium-info` CLI, the umbrella |
| `atrium-os/fresco` | Fresco protocol implementation: server, libfresco, fresco-rs, fresco-text, examples |
| `atrium-os/fresco-spec` | wire-format spec + conformance tests (for vendors implementing Fresco) |
| `atrium-os/atrium-kmod` | platform kernel modules (Fresco transport cdev, GPU drivers, display, Tessera) |
| `atrium-os/portcullis` | jail launcher |
| `atrium-os/castellum` | IPC bus |
| `atrium-os/vestibulum` | display manager / login |
| `atrium-os/lyra` | audio server |
| `atrium-os/choragus` | audio policy / session layer |
| `atrium-os/tabula` | clipboard |
| `atrium-os/praeco` | notifications |
| `atrium-os/opifex` | package manager |
| `atrium-os/curia` | settings |
| `atrium-os/scrinium` | file manager |
| `atrium-os/forum` | shell |
| `atrium-os/tessera` | CAS-FS userspace tooling |
| `atrium-os/atrium-edit`, `-term`, etc. | foundation apps |
| `atrium-os/insula` | Insula umbrella: shared `libatrium.so`, contract docs, conformance tests |
| `atrium-os/limen`, `tabellarius`, `loculus`, `concursus`, `nomenclator` | Insula services |
| `atrium-os/artifex` | reference Insula IDE |
| `atrium-os/freebsd-ports` | fork with Atrium ports added |

## Style guide

- **System services use Latin names.** They feel coherent and grep-able.
- **User-facing apps use plain descriptive names with `atrium-` prefix.** Avoids PATH collisions, doesn't burden users with vocabulary.
- **Cdevs and ioctls use `atrium-` / `ATRIUM_*` prefix.** They're platform-level, not protocol-level.
- **Fresco stays "Fresco" — it's the protocol, not the OS.** When in doubt, ask: is this about how apps render, or how the platform is configured? Rendering = Fresco, platform = Atrium.
- **Daemons end in `d`.** `portcullisd`, `castellumd`, `lyrad`, `choragusd`, `tabulad`, `praecod`, `opifexd`, `conditord`, `curiad`, `scriniumd`, `vestibulumd`, `stoad`, `moderamend`, `limend`, `tabellariusd`, `loculusd`, `concursusd`, `nomenclatord`. The dock is a UI app, no `d` suffix needed for `forum`.

## How this reads to a user

```
$ atrium-info
  OS:           Atrium 0.1
  Kernel:       FreeBSD 16.0-CURRENT
  Display:      Fresco 0.1.0 via fresco-virtio-gpu
  Storage:      Tessera (12,847 tesserae, 4.2 GB unique, 18.7 GB referenced)
  Sandboxing:   Portcullis (3 jails active: edit-1.2.3, term-1.0.1, files-2.1.0)
  IPC:          Castellum, 8 services registered
  Audio:        Lyra
  Notifications: Praeco
  Package mgmt: Opifex (last sync: 2 hours ago)

$ doas service portcullisd start

$ ls /var/run/atrium/
  castellumd.sock   lyrad.sock        portcullisd.sock     vestibulumd.sock
  praecod.sock      tabulad.sock      scriniumd.sock       curiad.sock
  opifexd.sock      stoad.sock

$ pkg install atrium-edit
  Installing atrium-edit-1.2.3...
  Tessera: 47 new tesserae, 312 referenced.
  Manifest installed at ~/.local/share/atrium/apps/atrium-edit.toml.
```

Reads with personality, stays grep-able, and the vocabulary tells you what something does once you've learned the metaphor.
