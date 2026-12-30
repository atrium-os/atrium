# Fabrica Recipe Catalog (`recipes/`)

Declarative, zero-shell-hook build recipes and recipe sets for **Fabrica**
(`portcullis/fabrica`; design specification in
[`docs/spec/fabrica.md`](../docs/spec/fabrica.md)).

Fabrica recipes never contain Makefiles, `sh -c` hooks, or user-supplied
`RUSTFLAGS`. Every recipe pins its source revision, primary and companion
`[[build.extra_crates]]` lockfile/build-definition SHA-256 (`Cargo.lock`,
`CMakeLists.txt`, or `meson.build`), signed toolchain layers, bounded resource
limits, and permissive SPDX license expression
([`docs/LICENSING-POLICY.md`](../docs/LICENSING-POLICY.md)).

## Layout and repository boundary

| Path | Ownership & purpose |
|---|---|
| `recipes/org.atrium.<name>/` | **First-party Atrium desktop app recipes** (`kind = "app"`, 30 recipes). Each builds an unsigned `.insula` app bundle (`atrium.toml` + `content.index` + `components.index`) including any jailed companion worker binaries via `[[build.extra_crates]]`. |
| `recipes/org.atrium.system.<name>/` | **First-party Atrium system daemon, C-ABI library, `no_std_static` host, & base tool recipes** (`kind = "system"`, 65 recipes). Each builds an unsigned `atrium-system-pkg/1` tree (`system.toml` + `content.index` + `components.index` + `bin/*` and/or `lib/*`) for bootstrap userspace, live installer, jailed OS services, C SDK, and Hospes. |
| `recipes/sets/*.toml` | **Declarative recipe sets** (11 sets) consumed by `fabrica check-set`, `fabrica vendor`, `fabrica build-set`, and Atrium production build/deploy scripts (`scripts/lib/fabrica-build.sh`). |
| `recipes/examples/<name>/` | **Reference templates** (2 runnable fixtures) demonstrating C/CMake and C/Meson `[build.configure]`, private `[output].libs`, and out-of-tree `atrium.toml` overlays. |
| `atrium-os/fabrica-recipes` *(future)* | **Community third-party recipes** will split into a dedicated repository once the v1 `recipe.toml` schema freezes and third-party submissions begin, while `portcullis/fabrica`, `recipes/org.atrium.*`, and `recipes/sets/` remain here. |

## Declarative recipe sets (`recipes/sets/`)

| Set manifest | Recipes | Outputs | Scope & purpose |
|---|---:|---|---|
| [`sets/bootstrap-userspace.toml`](sets/bootstrap-userspace.toml) | 13 | 26 bins | Exact parity with `scripts/bootstrap-atrium.sh` `ph_userspace()`: `portcullisd` (+ 4 helpers), `portcullis-cli`, `opifex` (+ `opifexd`, `opifex-check`, `opifex-fetch`), `fabrica`, `jaild`, `atrium-volumes`, `frescod` (+ `fresco-renderer`), `forum-wm`, `forum-bar`, `forum-dock`, `tessera-tools`, `liveupd`, `klp`. |
| [`sets/live-installer.toml`](sets/live-installer.toml) | 15 | 32 bins | Live installer ISO/USB cohort matching `scripts/build-live-installer.sh` (all 13 staged live-installer binaries + companion tools): `conditor`, `oobe`, `frescod`, `tactus`, `tessera-tools`, `liveupd`, `klp`, `atrium-tpm`, `arcad`; and the installed system's app platform: `portcullisd`, `portcullis-cli`, `opifex`, `jaild`, `atrium-volumes`, `dispensator`. |
| [`sets/portcullis-stack.toml`](sets/portcullis-stack.toml) | 7 | 15 bins | Confinement, volume, login, and device-assignment stack matching `scripts/deploy-portcullis.sh`: `portcullisd`, `portcullis-cli`, `opifex`, `jaild`, `atrium-volumes`, `ostiarius`, `dispensator`. |
| [`sets/runtime-clients.toml`](sets/runtime-clients.toml) | 6 | 14 bins | Shared-runtime target client binaries matching `scripts/opifex-runtime-clients.sh`: `portcullisd`, `portcullis-cli`, `opifex`, `frescod`, `curia`, `opifex-sheetd`. |
| [`sets/runtime-host-tools.toml`](sets/runtime-host-tools.toml) | 2 | 6 bins | Host-native packaging & SDK CLI tools (`--target host`): `opifex` (+ `opifexd`, `opifex-check`, `opifex-fetch`), `sdk-tools` (`cargo-atrium`, `atrium-schema`). |
| [`sets/prelum-r7.toml`](sets/prelum-r7.toml) | 11 | 28 unique bins | Desktop IPPS printing cohort matching `scripts/prelum-r7-build.sh` (with identical-companion deduplication on `officina-convert` across `sheets`/`slides`). |
| [`sets/c-sdk.toml`](sets/c-sdk.toml) | 1 | `libatrium.so`, `libatrium.a` | Atrium C-ABI platform library (`SONAME = libatrium.so.0` + static archive) matching `scripts/install-c-sdk.sh`. |
| [`sets/hospes.toml`](sets/hospes.toml) | 2 | 4 bins | Static `#![no_std]` Hospes foreign-library hosts (`hospes-codec`, `hospes-cdm`, `sigillum-p11`) + `hospes-install` matching `scripts/hospes-build.sh`. |
| [`sets/system-services.toml`](sets/system-services.toml) | 65 | 134 bins, 2 `.so`, 1 `.a` | All first-party `kind = "system"` daemons, brokers, jailed workers, C-ABI libraries, `no_std_static` hosts, and base tools (0 filename collisions). |
| [`sets/desktop-apps.toml`](sets/desktop-apps.toml) | 30 | 41 unique bins | All first-party `kind = "app"` desktop applications, the everyday apps (Image, Text Editor, Calculator, Screenshot, System Monitor, Passwords, Notes, Clock, Archive, Contacts), Officina suite apps (deduped `officina-convert`), Mail (+ 3 workers), Artifex IDE, Calendar, Terminal, and Forum shell components. |
| [`sets/all.toml`](sets/all.toml) | 95 | 175 unique bins, 2 `.so`, 1 `.a` | Complete first-party Atrium catalog (`system-services.toml` ∪ `desktop-apps.toml`). |

## Catalog (97 recipes: 30 `app` + 65 `system` + 2 runnable examples)

### First-party desktop apps (`kind = "app"`, 30 recipes)

| Recipe | Package ID | Toolchain layers | Binaries (`[build].bins` + `extra_crates`) | Source subdir(s) |
|---|---|---|---|---|
| [`org.atrium.artifex/recipe.toml`](org.atrium.artifex/recipe.toml) | `org.atrium.artifex` | `rust@1.100.0`, `c-dev@2026.11` | `artifex` | `artifex` (`-p artifex`, `app/atrium.toml`) |
| [`org.atrium.calendar/recipe.toml`](org.atrium.calendar/recipe.toml) | `org.atrium.calendar` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-calendar`, `calendar-ical` | `atrium-calendar` |
| [`org.atrium.curia/recipe.toml`](org.atrium.curia/recipe.toml) | `org.atrium.curia` | `rust@1.100.0`, `c-dev@2026.11` | `curia` | `curia` |
| [`org.atrium.diagram/recipe.toml`](org.atrium.diagram/recipe.toml) | `org.atrium.diagram` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-diagram`, `officina-convert` | `atrium-diagram` + `officina-convert` |
| [`org.atrium.folium.sanitizer/recipe.toml`](org.atrium.folium.sanitizer/recipe.toml) | `org.atrium.folium.sanitizer` | `rust@1.100.0` | `atrium-pdf` | `atrium-pdf` (version `1`) |
| [`org.atrium.forum-bar/recipe.toml`](org.atrium.forum-bar/recipe.toml) | `org.atrium.forum-bar` | `rust@1.100.0` | `forum-bar` | `forum-bar` |
| [`org.atrium.forum-dock/recipe.toml`](org.atrium.forum-dock/recipe.toml) | `org.atrium.forum-dock` | `rust@1.100.0` | `forum-dock` | `forum-dock` |
| [`org.atrium.forum-overview/recipe.toml`](org.atrium.forum-overview/recipe.toml) | `org.atrium.forum-overview` | `rust@1.100.0` | `forum-overview` | `forum-overview` |
| [`org.atrium.forum-shelf/recipe.toml`](org.atrium.forum-shelf/recipe.toml) | `org.atrium.forum-shelf` | `rust@1.100.0` | `forum-shelf` | `forum-shelf` |
| [`org.atrium.forum-wm/recipe.toml`](org.atrium.forum-wm/recipe.toml) | `org.atrium.forum-wm` | `rust@1.100.0` | `forum-wm` | `forum-wm` |
| [`org.atrium.mail/recipe.toml`](org.atrium.mail/recipe.toml) | `org.atrium.mail` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-mail`, `mail-parse-jail`, `mail-sync-worker`, `mail-office-copy` | `mail/atrium-mail` + `mail/mail-{parse,sync,office-copy}` |
| [`org.atrium.player/recipe.toml`](org.atrium.player/recipe.toml) | `org.atrium.player` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-player`, `atrium-player-decode` | `atrium-player` (`-p atrium-player` + `-p atrium-player-decode`) |
| [`org.atrium.prelum-status/recipe.toml`](org.atrium.prelum-status/recipe.toml) | `org.atrium.prelum-status` | `rust@1.100.0` | `prelum-status` | `prelum-status` |
| [`org.atrium.scrinium/recipe.toml`](org.atrium.scrinium/recipe.toml) | `org.atrium.scrinium` | `rust@1.100.0`, `c-dev@2026.11` | `scrinium` | `scrinium` |
| [`org.atrium.sheets/recipe.toml`](org.atrium.sheets/recipe.toml) | `org.atrium.sheets` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-sheets`, `officina-convert` | `atrium-sheets` + `officina-convert` |
| [`org.atrium.slides/recipe.toml`](org.atrium.slides/recipe.toml) | `org.atrium.slides` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-slides`, `officina-convert` | `atrium-slides` + `officina-convert` |
| [`org.atrium.terminal/recipe.toml`](org.atrium.terminal/recipe.toml) | `org.atrium.terminal` | `rust@1.100.0` | `atrium-term-socket` | `atrium-term-socket` |
| [`org.atrium.vestibulum/recipe.toml`](org.atrium.vestibulum/recipe.toml) | `org.atrium.vestibulum` | `rust@1.100.0` | `vestibulum` | `vestibulum` |
| [`org.atrium.workspaces/recipe.toml`](org.atrium.workspaces/recipe.toml) | `org.atrium.workspaces` | `rust@1.100.0` | `atrium-workspaces` | `atrium-workspaces` |
| [`org.atrium.write/recipe.toml`](org.atrium.write/recipe.toml) | `org.atrium.write` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-write`, `officina-convert` | `atrium-write` + `officina-convert` |
| [`org.atrium.archive/recipe.toml`](org.atrium.archive/recipe.toml) | `org.atrium.archive` | `rust@1.100.0` | `atrium-archive` | `atrium-archive` |
| [`org.atrium.calc/recipe.toml`](org.atrium.calc/recipe.toml) | `org.atrium.calc` | `rust@1.100.0` | `atrium-calc`, `calc` | `atrium-calc` |
| [`org.atrium.clock/recipe.toml`](org.atrium.clock/recipe.toml) | `org.atrium.clock` | `rust@1.100.0`, `c-dev@2026.11` | `atrium-clock`, `clock` | `atrium-clock` |
| [`org.atrium.contacts/recipe.toml`](org.atrium.contacts/recipe.toml) | `org.atrium.contacts` | `rust@1.100.0` | `atrium-contacts`, `contacts-ui`, `contacts` | `atrium-contacts` |
| [`org.atrium.edit/recipe.toml`](org.atrium.edit/recipe.toml) | `org.atrium.edit` | `rust@1.100.0` | `atrium-edit` | `atrium-edit` |
| [`org.atrium.image/recipe.toml`](org.atrium.image/recipe.toml) | `org.atrium.image` | `rust@1.100.0` | `atrium-image` | `atrium-image` |
| [`org.atrium.monitor/recipe.toml`](org.atrium.monitor/recipe.toml) | `org.atrium.monitor` | `rust@1.100.0` | `atrium-monitor` | `atrium-monitor` |
| [`org.atrium.notes/recipe.toml`](org.atrium.notes/recipe.toml) | `org.atrium.notes` | `rust@1.100.0` | `atrium-notes`, `notes` | `atrium-notes` |
| [`org.atrium.passwords/recipe.toml`](org.atrium.passwords/recipe.toml) | `org.atrium.passwords` | `rust@1.100.0` | `arca-passwords` | `arca/arca-passwords` |
| [`org.atrium.screenshot/recipe.toml`](org.atrium.screenshot/recipe.toml) | `org.atrium.screenshot` | `rust@1.100.0` | `atrium-screenshot` | `atrium-screenshot` |

### First-party system daemons, libraries, & base tools (`kind = "system"`, 65 recipes)

| Recipe | Package ID | License | Binaries / Libraries | Source subdir (`-p <pkg>`) |
|---|---|---|---|---|
| [`org.atrium.system.aqueduct-gpu-host/recipe.toml`](org.atrium.system.aqueduct-gpu-host/recipe.toml) | `org.atrium.system.aqueduct-gpu-host` | `MIT OR Apache-2.0` | `aqueduct-gpu-host`, `aqueduct-shader-tool` | `aqueduct-gpu-host` |
| [`org.atrium.system.arca-courier/recipe.toml`](org.atrium.system.arca-courier/recipe.toml) | `org.atrium.system.arca-courier` | `MIT OR Apache-2.0` | `arca-courier`, `arca-courierd` | `arca/arca-courier` (+ `arca/arca-courierd`) |
| [`org.atrium.system.arca-ssh-agent/recipe.toml`](org.atrium.system.arca-ssh-agent/recipe.toml) | `org.atrium.system.arca-ssh-agent` | `MIT OR Apache-2.0` | `atrium-ssh-agent`, `arca-ssh`, `git-credential-arca` | `arca/arca-ssh-agent` |
| [`org.atrium.system.arca-ui/recipe.toml`](org.atrium.system.arca-ui/recipe.toml) | `org.atrium.system.arca-ui` | `MIT OR Apache-2.0` | `arca-ui` | `arca/arca-ui` |
| [`org.atrium.system.arcad/recipe.toml`](org.atrium.system.arcad/recipe.toml) | `org.atrium.system.arcad` | `MIT OR Apache-2.0` | `arcad`, `arca-probe` | `arca/arcad` |
| [`org.atrium.system.atrium-fde/recipe.toml`](org.atrium.system.atrium-fde/recipe.toml) | `org.atrium.system.atrium-fde` | `MIT OR Apache-2.0` | `atrium-fde` | `atrium-fde` |
| [`org.atrium.system.atrium-gpu-probe/recipe.toml`](org.atrium.system.atrium-gpu-probe/recipe.toml) | `org.atrium.system.atrium-gpu-probe` | `BSD-2-Clause` | `atrium-gpu-probe` | `atrium-gpu-amd/probe` |
| [`org.atrium.system.atrium-net/recipe.toml`](org.atrium.system.atrium-net/recipe.toml) | `org.atrium.system.atrium-net` | `BSD-2-Clause` | `atrium-net`, `atrium-netctl`, `atrium-lease`, `atrium-probe`, `atrium-netconf`, `atrium-mdns` | `atrium-net` (`-p atrium-net`, 4 workspace members) |
| [`org.atrium.system.atrium-splash/recipe.toml`](org.atrium.system.atrium-splash/recipe.toml) | `org.atrium.system.atrium-splash` | `BSD-2-Clause` | `atrium-splash` | `atrium-splash` |
| [`org.atrium.system.atrium-tpm/recipe.toml`](org.atrium.system.atrium-tpm/recipe.toml) | `org.atrium.system.atrium-tpm` | `MIT OR Apache-2.0` | `atrium-tpm` | `arca/atrium-tpm` |
| [`org.atrium.system.atrium-vk-icd/recipe.toml`](org.atrium.system.atrium-vk-icd/recipe.toml) | `org.atrium.system.atrium-vk-icd` | `MIT OR Apache-2.0` | `lib/libatrium_vk_icd.so` | `atrium-vk-icd` (lib) |
| [`org.atrium.system.atrium-volumes/recipe.toml`](org.atrium.system.atrium-volumes/recipe.toml) | `org.atrium.system.atrium-volumes` | `MIT OR Apache-2.0` | `atrium-volumes`, `atrium-volumes-cli` | `portcullis` (`-p atrium-volumes`) |
| [`org.atrium.system.aura/recipe.toml`](org.atrium.system.aura/recipe.toml) | `org.atrium.system.aura` | `BSD-2-Clause` | `aura-keys`, `aura-mlme`, `aura-ctl`, `aura-air`, `atrium-aura-eap` | `aura` (`-p aura-keys`, 5 workspace members) |
| [`org.atrium.system.capsa/recipe.toml`](org.atrium.system.capsa/recipe.toml) | `org.atrium.system.capsa` | `MIT OR Apache-2.0` | `atrium-capsa-fuse`, `atrium-capsa-local`, `atrium-share-sftp`, `atrium-share-smb`, `atrium-share-webdav` | `capsa` (`-p capsa-fuse`, 2 workspace members) |
| [`org.atrium.system.carillon-guest/recipe.toml`](org.atrium.system.carillon-guest/recipe.toml) | `org.atrium.system.carillon-guest` | `MIT OR Apache-2.0` | `carillon-guest` | `carillon-guest` |
| [`org.atrium.system.choragus/recipe.toml`](org.atrium.system.choragus/recipe.toml) | `org.atrium.system.choragus` | `MIT OR Apache-2.0` | `choragusd` | `choragus` |
| [`org.atrium.system.conditor/recipe.toml`](org.atrium.system.conditor/recipe.toml) | `org.atrium.system.conditor` | `MIT OR Apache-2.0` | `conditord`, `atrium-install`, `atrium-install-tui` | `conditor` (`-p conditord`, 3 workspace members) |
| [`org.atrium.system.crypta/recipe.toml`](org.atrium.system.crypta/recipe.toml) | `org.atrium.system.crypta` | `MIT OR Apache-2.0` | `atrium-cryptad`, `atrium-crypta-wg`, `atrium-crypta-ac`, `atrium-crypta-ctl`, `atrium-vpnctl` | `crypta` (`-p cryptad`, 3 workspace members) |
| [`org.atrium.system.dispensator/recipe.toml`](org.atrium.system.dispensator/recipe.toml) | `org.atrium.system.dispensator` | `MIT OR Apache-2.0` | `atrium-dispensatord` | `dispensator` |
| [`org.atrium.system.fabrica/recipe.toml`](org.atrium.system.fabrica/recipe.toml) | `org.atrium.system.fabrica` | `MIT OR Apache-2.0` | `fabrica` | `portcullis` (`-p fabrica`) |
| [`org.atrium.system.fastid/recipe.toml`](org.atrium.system.fastid/recipe.toml) | `org.atrium.system.fastid` | `MIT OR Apache-2.0` | `fastid` | `atrium-calendar` |
| [`org.atrium.system.fenestra/recipe.toml`](org.atrium.system.fenestra/recipe.toml) | `org.atrium.system.fenestra` | `MIT OR Apache-2.0` | `fenestra-session`, `fenestrad`, `fenestra-shell`, `fenestra-view` | `fenestra-session` (+ `fenestrad`, `fenestra-view`) |
| [`org.atrium.system.forum-ctl/recipe.toml`](org.atrium.system.forum-ctl/recipe.toml) | `org.atrium.system.forum-ctl` | `MIT OR Apache-2.0` | `forum-ctl` | `forum-ctl` |
| [`org.atrium.system.frescod/recipe.toml`](org.atrium.system.frescod/recipe.toml) | `org.atrium.system.frescod` | `MIT OR Apache-2.0` | `frescod`, `fresco-renderer` | `frescod` |
| [`org.atrium.system.hospes/recipe.toml`](org.atrium.system.hospes/recipe.toml) | `org.atrium.system.hospes` | `MIT OR Apache-2.0` | `hospes-codec`, `hospes-cdm`, `sigillum-p11` | `hospes` (`no_std_static`, `-p hospes-codec`, 3 workspace members) |
| [`org.atrium.system.hospes-tools/recipe.toml`](org.atrium.system.hospes-tools/recipe.toml) | `org.atrium.system.hospes-tools` | `MIT OR Apache-2.0` | `hospes-install` | `hospes` (`-p hospes-install`) |
| [`org.atrium.system.image-decode/recipe.toml`](org.atrium.system.image-decode/recipe.toml) | `org.atrium.system.image-decode` | `MIT OR Apache-2.0` | `atrium-image-decode` | `atrium-image-decode` |
| [`org.atrium.system.album/recipe.toml`](org.atrium.system.album/recipe.toml) | `org.atrium.system.album` | `MIT OR Apache-2.0` | `albumd` | `album` |
| [`org.atrium.system.archive-decode/recipe.toml`](org.atrium.system.archive-decode/recipe.toml) | `org.atrium.system.archive-decode` | `MIT OR Apache-2.0` | `atrium-archive-decode` | `atrium-archive-decode` |
| [`org.atrium.system.contacts-decode/recipe.toml`](org.atrium.system.contacts-decode/recipe.toml) | `org.atrium.system.contacts-decode` | `MIT OR Apache-2.0` | `atrium-contacts-decode` | `atrium-contacts-decode` |
| [`org.atrium.system.horreum/recipe.toml`](org.atrium.system.horreum/recipe.toml) | `org.atrium.system.horreum` | `MIT OR Apache-2.0` | `horreumd`, `backup` | `horreum` |
| [`org.atrium.system.jaild/recipe.toml`](org.atrium.system.jaild/recipe.toml) | `org.atrium.system.jaild` | `MIT OR Apache-2.0` | `atrium-jaild` | `portcullis` (`-p jaild`) |
| [`org.atrium.system.klp/recipe.toml`](org.atrium.system.klp/recipe.toml) | `org.atrium.system.klp` | `MIT OR BSD-2-Clause` | `klpctl` | `atrium-klp` |
| [`org.atrium.system.libatrium/recipe.toml`](org.atrium.system.libatrium/recipe.toml) | `org.atrium.system.libatrium` | `MIT OR Apache-2.0` | `lib/libatrium.so`, `lib/libatrium.a` | `libatrium` (lib, `soname = "libatrium.so.0"`) |
| [`org.atrium.system.limen/recipe.toml`](org.atrium.system.limen/recipe.toml) | `org.atrium.system.limen` | `MIT OR Apache-2.0` | `limend` | `limen` |
| [`org.atrium.system.liveupd/recipe.toml`](org.atrium.system.liveupd/recipe.toml) | `org.atrium.system.liveupd` | `MIT OR BSD-2-Clause` | `atrium-liveupd` | `atrium-liveupd` |
| [`org.atrium.system.lyra/recipe.toml`](org.atrium.system.lyra/recipe.toml) | `org.atrium.system.lyra` | `MIT OR Apache-2.0` | `lyrad`, `lyra-effect`, `lyra-play` | `lyra` |
| [`org.atrium.system.memory/recipe.toml`](org.atrium.system.memory/recipe.toml) | `org.atrium.system.memory` | `MIT OR Apache-2.0` | `memoryd`, `memfed`, `memprobe` | `memoryd` (+ `memfed`, `memprobe`) |
| [`org.atrium.system.moderamen/recipe.toml`](org.atrium.system.moderamen/recipe.toml) | `org.atrium.system.moderamen` | `MIT OR Apache-2.0` | `moderamend` | `moderamen` |
| [`org.atrium.system.monstrator/recipe.toml`](org.atrium.system.monstrator/recipe.toml) | `org.atrium.system.monstrator` | `MIT OR Apache-2.0` | `monstratord` | `monstrator` |
| [`org.atrium.system.navigator-ui/recipe.toml`](org.atrium.system.navigator-ui/recipe.toml) | `org.atrium.system.navigator-ui` | `MIT OR Apache-2.0` | `navigator-ui` | `navigator-ui` |
| [`org.atrium.system.navigator-workers/recipe.toml`](org.atrium.system.navigator-workers/recipe.toml) | `org.atrium.system.navigator-workers` | `MIT OR Apache-2.0` | `navigator-page`, `nuntiusd`, `nuntius-egress`, `navigator-fetchd`, `navigator-normalize`, `prerender`, `nsg-render`, `navigator-settings` | `navigator-page` (+ 5 `navigator-*` worker crates) |
| [`org.atrium.system.navigatord/recipe.toml`](org.atrium.system.navigatord/recipe.toml) | `org.atrium.system.navigatord` | `MIT OR Apache-2.0` | `navigatord` | `navigatord` |
| [`org.atrium.system.oobe/recipe.toml`](org.atrium.system.oobe/recipe.toml) | `org.atrium.system.oobe` | `MIT OR Apache-2.0` | `atrium-oobe` | `atrium-oobe` |
| [`org.atrium.system.opifex/recipe.toml`](org.atrium.system.opifex/recipe.toml) | `org.atrium.system.opifex` | `MIT OR Apache-2.0` | `opifex`, `opifexd`, `opifex-check`, `opifex-fetch` | `portcullis` (`-p opifex`) |
| [`org.atrium.system.opifex-sheetd/recipe.toml`](org.atrium.system.opifex-sheetd/recipe.toml) | `org.atrium.system.opifex-sheetd` | `MIT OR Apache-2.0` | `opifex-sheetd` | `opifex-sheet` |
| [`org.atrium.system.ostiarius/recipe.toml`](org.atrium.system.ostiarius/recipe.toml) | `org.atrium.system.ostiarius` | `MIT OR Apache-2.0` | `ostiarius` | `portcullis` (`-p ostiarius`) |
| [`org.atrium.system.paint/recipe.toml`](org.atrium.system.paint/recipe.toml) | `org.atrium.system.paint` | `MIT OR Apache-2.0` | `atrium-paint` | `atrium-paint` |
| [`org.atrium.system.peregrinus/recipe.toml`](org.atrium.system.peregrinus/recipe.toml) | `org.atrium.system.peregrinus` | `MIT` | `launch`, `vaahana-worker`, `peregrinus-pack`, `peregrinus-wrap`, `peregrinus-wrap-inspect` | `peregrinus/peregrinus-launch` (+ `peregrinus-pack`, `peregrinus-wrap`) |
| [`org.atrium.system.portcullis-cli/recipe.toml`](org.atrium.system.portcullis-cli/recipe.toml) | `org.atrium.system.portcullis-cli` | `MIT OR Apache-2.0` | `portcullis` | `portcullis` (`-p portcullis-cli`) |
| [`org.atrium.system.portcullisd/recipe.toml`](org.atrium.system.portcullisd/recipe.toml) | `org.atrium.system.portcullisd` | `MIT OR Apache-2.0` | `portcullisd`, `atrium-portcullisd-daemon`, `atrium-portcullisd-bootstrap`, `atrium-portcullisd-jclient`, `atrium-portcullisd-aq` | `portcullis` (`-p portcullisd`) |
| [`org.atrium.system.praeco/recipe.toml`](org.atrium.system.praeco/recipe.toml) | `org.atrium.system.praeco` | `MIT OR Apache-2.0` | `praecod` | `praeco` |
| [`org.atrium.system.prelum/recipe.toml`](org.atrium.system.prelum/recipe.toml) | `org.atrium.system.prelum` | `MIT OR Apache-2.0` | `atrium-prelumd`, `prelumctl`, `atrium-prelum-render`, `atrium-prelum-ipp`, `atrium-prelum-browse` | `prelum` (`-p prelumd`, 4 workspace members) |
| [`org.atrium.system.prelum-sheet/recipe.toml`](org.atrium.system.prelum-sheet/recipe.toml) | `org.atrium.system.prelum-sheet` | `MIT OR Apache-2.0` | `atrium-prelum-sheet` | `prelum-sheet` |
| [`org.atrium.system.sdk-tools/recipe.toml`](org.atrium.system.sdk-tools/recipe.toml) | `org.atrium.system.sdk-tools` | `MIT OR Apache-2.0` | `cargo-atrium`, `atrium-schema` | `sdk` (`-p cargo-atrium`, 2 workspace members) |
| [`org.atrium.system.share-sheet/recipe.toml`](org.atrium.system.share-sheet/recipe.toml) | `org.atrium.system.share-sheet` | `MIT OR Apache-2.0` | `share-sheet` | `share-sheet` |
| [`org.atrium.system.sigillum/recipe.toml`](org.atrium.system.sigillum/recipe.toml) | `org.atrium.system.sigillum` | `BSD-2-Clause` | `sigillumd`, `sigillum-fido` | `sigillum` (`-p sigillumd`, 2 workspace members) |
| [`org.atrium.system.socket-apps/recipe.toml`](org.atrium.system.socket-apps/recipe.toml) | `org.atrium.system.socket-apps` | `MIT OR Apache-2.0` | `atrium-clock-socket`, `atrium-edit-socket`, `atrium-find-socket` | `atrium-clock-socket` (+ `atrium-edit-socket`, `atrium-find-socket`) |
| [`org.atrium.system.stoa/recipe.toml`](org.atrium.system.stoa/recipe.toml) | `org.atrium.system.stoa` | `MIT OR Apache-2.0` | `stoad`, `stoactl`, `stoa-shell` | `stoa` (`-p stoa`) |
| [`org.atrium.system.tabellarius-relay/recipe.toml`](org.atrium.system.tabellarius-relay/recipe.toml) | `org.atrium.system.tabellarius-relay` | `MIT OR Apache-2.0` | `tabellarius-relay` | `tabellarius-relay` |
| [`org.atrium.system.tabula/recipe.toml`](org.atrium.system.tabula/recipe.toml) | `org.atrium.system.tabula` | `MIT OR Apache-2.0` | `tabulad` | `tabula` |
| [`org.atrium.system.tactus/recipe.toml`](org.atrium.system.tactus/recipe.toml) | `org.atrium.system.tactus` | `MIT OR Apache-2.0` | `tactusd`, `tactus-console` | `tactus` |
| [`org.atrium.system.tessera-tools/recipe.toml`](org.atrium.system.tessera-tools/recipe.toml) | `org.atrium.system.tessera-tools` | `BSD-2-Clause` | `mkfs-tessera`, `tessera-fsck`, `tessera-stat`, `tessera-repack`, `tessera-reindex` | `atrium-tessera/rs` (`-p tessera-tools`) |
| [`org.atrium.system.vinculum/recipe.toml`](org.atrium.system.vinculum/recipe.toml) | `org.atrium.system.vinculum` | `BSD-2-Clause` | `vinculumd`, `vinculum-hci`, `vinculum-ctl` | `vinculum` (`-p vinculumd`, 3 workspace members) |
| [`org.atrium.system.vinculum-audio/recipe.toml`](org.atrium.system.vinculum-audio/recipe.toml) | `org.atrium.system.vinculum-audio` | `BSD-2-Clause` | `vinculum-audio` | `vinculum-atrium-audio` |

### Runnable reference examples (`recipes/examples/`, 2 recipes)

| Recipe | Package ID | Backend | Toolchain layers | Notes |
|---|---|---|---|---|
| [`examples/hello-cmake/recipe.toml`](examples/hello-cmake/recipe.toml) | `org.example.hello-cmake` | `cmake` | `c-dev@2026.11` | Self-contained C/CMake reference with `[build.configure]`, private `[output].libs = ["libhellohelper.so"]`, `atrium.toml` overlay, and runnable `src/` fixture. |
| [`examples/hello-meson/recipe.toml`](examples/hello-meson/recipe.toml) | `org.example.hello-meson` | `meson` | `c-dev@2026.11` | Self-contained C/Meson reference with `[build.configure]`, private `[output].libs = ["libhellomeson.so"]` (`$ORIGIN/../lib`), `atrium.toml` overlay, and runnable `src/` fixture. |

### Deferred & known upstream / external-dependency notes

- **`atrium-spv-compile` (deferred):** unconditionally depends on `atrium-spv-backend-bespoke`, which currently references an out-of-repo sibling path dependency (`../../pptk/crates/pptk-codegen-arm64`). Deferred so `recipes/sets/all.toml` stays 100% hermetic on a single `atrium-os/atrium` checkout; add once `pptk-codegen-arm64` lives in-tree or in a pinned registry/vendor archive.
- **`hospes/sigillum-p11-usb` (omitted from `hospes-tools`):** Linux-guest-only `usbfs` test harness (`libc::Ioctl` / `/dev/bus/usb`), not a FreeBSD shipping binary (`org.atrium.system.hospes-tools` builds `hospes-install`).
- **`navigator-render/nsg-raster` (omitted from `navigator-workers`):** optional review-only binary (`required-features = ["raster"]`, explicitly excluded from the jailed worker build).
- **4 recipes currently failing FreeBSD `x86_64-unknown-freebsd` cross-compilation due to upstream/external-dep issues** (77/81 first-party recipes pass end-to-end):
  - `org.atrium.system.carillon-guest`: `carillon-guest/src/main.rs:146,216,298` missing `samples` field in `ImageCreatePayload`.
  - `org.atrium.system.prelum`: `prelum/prelumd/src/jail.rs:176,192` missing `readbps`/`readiops`/`writebps`/`writeiops` fields in `RctlLimits`.
  - `org.atrium.player`: `atrium-player/decode/build.rs:8` requires external `libdav1d` via `pkg-config` (not in base FreeBSD sysroot).
  - `org.atrium.system.peregrinus`: `peregrinus/peregrinus-launch/build.rs:33` requires prebuilt `libperegrinus.so` (`PEREGRINUS_LIB_DIR`).

## Host CI / pipeline validator

Run the full recipe catalog, set validator, and release-pipeline gate on any
host with Cargo, CMake, Meson, Ninja, OpenSSL, curl, and Python 3.12+:

```sh
sh scripts/fabrica-recipes-check.sh
```

`scripts/fabrica-recipes-check.sh` validates every `recipes/**/recipe.toml`
(`fabrica check --enforce-license`, `fabrica jail-plan`), verifies all 81
first-party recipes against their checked-in primary and `extra_crates`
`Cargo.lock` SHA-256 digests, `Cargo.toml` package/bins/lib/crate-type/license,
and (for `app`) `atrium.toml` (`id`, `version`, `[app].entry` + `[[workers]].entry`),
confirms `fabrica provenance` succeeds for `app` and fails closed for `system`,
validates all 11 `recipes/sets/*.toml` via `fabrica check-set --enforce-license`
(including set partition and `bootstrap-atrium.sh` parity), runs live
two-directory `fabrica repro-check` + `fabrica build` execution checks on
`hello-cmake` and `hello-meson`, and exercises the end-to-end two-build
`fabrica` -> `opifex sign --expect` -> `opifex archive` ->
`portcullis/opifex/catalog-repo/publish.sh` pipeline over ephemeral HTTPS.

## Commands

Run `fabrica` directly if installed on `$PATH`, or invoke it from this checkout
with `cargo run --manifest-path portcullis/Cargo.toml -p fabrica -- <subcommand>`.

### 1. Validate a recipe or recipe set (including permissive SPDX policy)

```sh
fabrica check recipes/org.atrium.write/recipe.toml --enforce-license
fabrica check recipes/org.atrium.system.libatrium/recipe.toml --enforce-license
fabrica check recipes/org.atrium.system.hospes/recipe.toml --enforce-license
fabrica check-set recipes/sets/bootstrap-userspace.toml --enforce-license
fabrica check-set recipes/sets/all.toml --enforce-license
```

### 2. Vendor dependencies and cross-build a recipe set (`fabrica vendor` + `fabrica build-set`)

`fabrica vendor` is the explicit Phase 1 prep helper (separate from offline
`fabrica build` / `fabrica build-set`). It collects every primary and
`[[build.extra_crates]]` `Cargo.toml` manifest from a recipe or set, runs
`cargo vendor --locked --sync ...`, and verifies every third-party lockfile
crate exists in the output directory:

```sh
fabrica vendor recipes/sets/all.toml \
  --source-checkout . \
  --out /tmp/atrium-vendor

fabrica build-set recipes/sets/bootstrap-userspace.toml \
  --source-checkout . \
  --vendor-dir /tmp/atrium-vendor \
  --sysroot ~/atrium-vm-amd64/sysroot \
  --target x86_64-unknown-freebsd \
  --tessera-core-lib /tmp/fabrica-core-amd64 \
  --cargo-target-cache "$HOME/.cache/fabrica-cargo-cache" \
  --out /tmp/fabrica-out \
  --stage-bin-dir /tmp/fabrica-bins \
  --stage-lib-dir /tmp/fabrica-libs \
  --enforce-license

# Host-native SDK & packaging tools:
fabrica build-set recipes/sets/runtime-host-tools.toml \
  --source-checkout . \
  --vendor-dir /tmp/atrium-vendor \
  --target host \
  --out /tmp/fabrica-host-out \
  --stage-bin-dir /tmp/fabrica-host-bins \
  --enforce-license
```

Use `--only id1,id2` to cross-build a deterministic subset of a set.
`scripts/lib/fabrica-build.sh` wraps `fabrica vendor` + `fabrica build-set
--enforce-license` for all Atrium production build, deploy, and staging scripts
(honoring `FABRICA_VENDOR_DIR` for fully offline pre-vendored builds).

### 3. Inspect the FreeBSD `jaild` build-jail plan

Validates every token (refusing injection characters rather than escaping) and
renders the air-gapped `jail.conf` (`vnet = new`, `devfs_ruleset = 22`,
`sysfil_class = "develop"`), `nullfs` mount table, and `rctl` rules:

```sh
fabrica jail-plan recipes/org.atrium.workspaces/recipe.toml
fabrica jail-plan recipes/org.atrium.system.jaild/recipe.toml
fabrica jail-plan recipes/examples/hello-cmake/recipe.toml
```

### 4. Build an unsigned package tree (`fabrica build`)

Build the self-contained C/CMake or C/Meson reference examples locally (`HostIsolated`):

```sh
fabrica build recipes/examples/hello-cmake/recipe.toml \
  --source-dir recipes/examples/hello-cmake/src \
  --manifest-dir recipes/examples/hello-cmake \
  --out /tmp/hello-cmake-bundle \
  --enforce-license

fabrica build recipes/examples/hello-meson/recipe.toml \
  --source-dir recipes/examples/hello-meson/src \
  --manifest-dir recipes/examples/hello-meson \
  --out /tmp/hello-meson-bundle \
  --enforce-license
```

Build a single first-party recipe directly from a local monorepo checkout
(`--source-checkout` stages a clean copy skipping `.git`, `target`, `scratch`,
`.cargo`, and `freebsd-src`; `--source-checkout` and host cross-build flags are
strictly refused under `--jail` and `rebuild-release`):

```sh
fabrica build recipes/org.atrium.system.klp/recipe.toml \
  --source-checkout . \
  --vendor-dir /tmp/atrium-vendor \
  --sysroot ~/atrium-vm-amd64/sysroot \
  --target x86_64-unknown-freebsd \
  --out /tmp/klp-pkg \
  --enforce-license
```

On an Atrium FreeBSD host with `atrium-jaild` running and signed toolchain
layers installed under `/var/lib/atrium/layers/`, pass `--source-dir` /
`--source-archive` / `--fetch-cmd` with `--jail` (and optional
`--jaild-socket /var/run/atrium/jaild.sock`) to run Phase 2 inside an
air-gapped `_fabrica` build jail (`vnet = new`, `rctl`, `devfs_ruleset = 22`).

`fabrica build` never holds or touches signing keys; `kind = "app"` packs
unsigned via `opifex::app::pack_with_components` (`atrium.toml`), while
`kind = "system"` emits deterministic `components.index`, `content.index`, and
`system.toml` (`schema = "atrium-system-pkg/1"`). Both print a 4-field
`<id> <version> sha256:<content> sha256:<manifest>` line.

### 5. Verify two-directory bit-for-bit reproducibility (`fabrica repro-check`)

Builds the recipe twice in independent temporary directories of distinct path
lengths and asserts byte-identical `content.index` and manifest (`atrium.toml`
or `system.toml`) SHA-256 digests:

```sh
fabrica repro-check recipes/examples/hello-cmake/recipe.toml \
  --source-dir recipes/examples/hello-cmake/src \
  --manifest-dir recipes/examples/hello-cmake \
  --enforce-license

fabrica repro-check recipes/examples/hello-meson/recipe.toml \
  --source-dir recipes/examples/hello-meson/src \
  --manifest-dir recipes/examples/hello-meson \
  --enforce-license
```

### 6. Emit canonical catalog provenance (`fabrica provenance`)

Produces the canonical `opifex_catalog::SourceProvenance` TOML (`<= 8 KiB`,
requiring `https://` URLs and a 40-char lowercase hex `commit`, `kind = "app"`
only) consumed by `opifex catalog add --source` and
`portcullis/opifex/catalog-repo/publish.sh`:

```sh
fabrica provenance recipes/org.atrium.workspaces/recipe.toml \
  --enforce-license \
  --out /tmp/org.atrium.workspaces.source.toml
```

### 7. Offline sign and publish to an Opifex catalog (`opifex catalog add --source`)

After two independent builds agree on the 4-field `opifex sign --list` tuple
(see [`docs/spec/fabrica.md`](../docs/spec/fabrica.md) §4.4.1 and
[`portcullis/opifex/catalog-repo/README.md`](../portcullis/opifex/catalog-repo/README.md)):

```sh
# Offline signing host (hardware token): refuses to sign unless every hash matches list.txt
opifex sign /tmp/atrium-workspaces-bundle \
  --key /path/to/platform.key \
  --expect /tmp/second-build.list

# Archive the signed bundle into a .insula package
opifex archive /tmp/atrium-workspaces-bundle \
  /tmp/atrium-workspaces-0.1.0-aarch64.insula

# Append the signed release + verified SourceProvenance to the catalog log
opifex catalog add /path/to/catalog/site /tmp/atrium-workspaces-bundle \
  --arch aarch64 \
  --archive /tmp/atrium-workspaces-0.1.0-aarch64.insula \
  --url https://github.com/atrium-os/catalog-blobs/releases/download/v0.1.0/atrium-workspaces-0.1.0-aarch64.insula \
  --source /tmp/org.atrium.workspaces.source.toml
```

## Recipe checklist (v1 schema)

Before adding or updating any recipe under `recipes/`:

1. `id` is a valid reverse-DNS identifier (never `dev.*`). For `kind = "app"`,
   `id` and `version` match `[app]` in `[build].manifest` and `all_bins()`
   matches `[app].entry` + `[[workers]].entry` + optional
   `[roles.app-settings].entry`. For `kind = "system"`, `[build].manifest` is
   omitted and `version`, `package`, and `bins` match `Cargo.toml`.
2. `[source]` uses plain `https://` URLs (never credentials, never `file://`),
   pins a 40-char lowercase hex `commit` (or 64-char `archive_sha256`), and
   pins the exact 64-char `lock_sha256` of `Cargo.lock` / `CMakeLists.txt` /
   `meson.build` (plus every `[[build.extra_crates]].lock_sha256`).
3. `[package].license` satisfies Atrium's permissive allowlist
   (`--enforce-license`, [`docs/LICENSING-POLICY.md`](../LICENSING-POLICY.md)).
4. `[output].libs` lists only private shared libraries (never base system
   libraries such as `libc.so*`, `libm.so*`, `libthr.so*`, or `ld-elf*`).
5. Every checked-in `recipe.toml` and `recipes/sets/*.toml` passes:
   - `fabrica check <recipe.toml> --enforce-license`
   - `fabrica check-set <set.toml> --enforce-license`
   - `fabrica jail-plan <recipe.toml>`
   - `fabrica provenance <recipe.toml> --enforce-license` (for `app` recipes; fails closed on `system`)
   - `sh scripts/fabrica-recipes-check.sh` (full catalog + sets + live repro/build + `publish.sh` pipeline gate)
