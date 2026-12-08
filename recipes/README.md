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
| `recipes/org.atrium.<name>/` | **First-party Atrium desktop app recipes** (`kind = "app"`, 20 recipes). Each builds an unsigned `.insula` app bundle (`atrium.toml` + `content.index` + `components.index`) including any jailed companion worker binaries via `[[build.extra_crates]]`. |
| `recipes/org.atrium.system.<name>/` | **First-party Atrium system daemon & base tool recipes** (`kind = "system"`, 35 recipes). Each builds an unsigned `atrium-system-pkg/1` tree (`system.toml` + `content.index` + `components.index` + `bin/*`) for bootstrap userspace and jailed OS services. |
| `recipes/sets/*.toml` | **Declarative recipe sets** (4 sets) consumed by `fabrica check-set`, `fabrica vendor`, `fabrica build-set`, and `scripts/bootstrap-atrium.sh`. |
| `recipes/examples/<name>/` | **Reference templates** (2 runnable fixtures) demonstrating C/CMake and C/Meson `[build.configure]`, private `[output].libs`, and out-of-tree `atrium.toml` overlays. |
| `atrium-os/fabrica-recipes` *(future)* | **Community third-party recipes** will split into a dedicated repository once the v1 `recipe.toml` schema freezes and third-party submissions begin, while `portcullis/fabrica`, `recipes/org.atrium.*`, and `recipes/sets/` remain here. |

## Declarative recipe sets (`recipes/sets/`)

| Set manifest | Recipes | Scope & purpose |
|---|---:|---|
| [`sets/bootstrap-userspace.toml`](sets/bootstrap-userspace.toml) | 13 | Exact parity with `scripts/bootstrap-atrium.sh` `ph_userspace()` (25 unique binaries, 0 filename collisions): `portcullisd` (+ helpers), `portcullis-cli`, `opifex` (+ `opifexd`, `opifex-check`, `opifex-fetch`), `fabrica`, `jaild`, `atrium-volumes`, `frescod`, `forum-wm`, `forum-bar`, `forum-dock`, `tessera-tools`, `liveupd`, `klp`. |
| [`sets/system-services.toml`](sets/system-services.toml) | 35 | All first-party `kind = "system"` daemons, brokers, jailed workers, and base tools (75 unique binaries, 0 filename collisions). |
| [`sets/desktop-apps.toml`](sets/desktop-apps.toml) | 20 | All first-party `kind = "app"` desktop applications, Officina suite apps (with `officina-convert`), Mail (with 3 jailed workers), Artifex IDE, Calendar, Terminal, and Forum shell components. |
| [`sets/all.toml`](sets/all.toml) | 55 | Complete first-party Atrium catalog (`system-services.toml` ∪ `desktop-apps.toml`). |

## Catalog (57 recipes: 20 `app` + 35 `system` + 2 runnable examples)

### First-party desktop apps (`kind = "app"`, 20 recipes)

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

### First-party system daemons & base tools (`kind = "system"`, 35 recipes)

| Recipe | Package ID | License | Binaries | Source subdir (`-p <pkg>`) |
|---|---|---|---|---|
| [`org.atrium.system.arcad/recipe.toml`](org.atrium.system.arcad/recipe.toml) | `org.atrium.system.arcad` | `MIT OR Apache-2.0` | `arcad` | `arca/arcad` |
| [`org.atrium.system.atrium-net/recipe.toml`](org.atrium.system.atrium-net/recipe.toml) | `org.atrium.system.atrium-net` | `BSD-2-Clause` | `atrium-net`, `atrium-netctl`, `atrium-lease`, `atrium-probe`, `atrium-netconf`, `atrium-mdns` | `atrium-net` (4 workspace members) |
| [`org.atrium.system.atrium-volumes/recipe.toml`](org.atrium.system.atrium-volumes/recipe.toml) | `org.atrium.system.atrium-volumes` | `MIT OR Apache-2.0` | `atrium-volumes`, `atrium-volumes-cli` | `portcullis` (`-p atrium-volumes`) |
| [`org.atrium.system.aura/recipe.toml`](org.atrium.system.aura/recipe.toml) | `org.atrium.system.aura` | `BSD-2-Clause` | `aura-keys`, `aura-mlme`, `aura-ctl`, `aura-air`, `atrium-aura-eap` | `aura` (5 workspace members) |
| [`org.atrium.system.capsa/recipe.toml`](org.atrium.system.capsa/recipe.toml) | `org.atrium.system.capsa` | `MIT OR Apache-2.0` | `atrium-capsa-fuse`, `atrium-capsa-local`, `atrium-share-sftp`, `atrium-share-smb`, `atrium-share-webdav` | `capsa` (`capsa-fuse`, `capsa-share`) |
| [`org.atrium.system.choragus/recipe.toml`](org.atrium.system.choragus/recipe.toml) | `org.atrium.system.choragus` | `MIT OR Apache-2.0` | `choragusd` | `choragus` |
| [`org.atrium.system.conditor/recipe.toml`](org.atrium.system.conditor/recipe.toml) | `org.atrium.system.conditor` | `MIT OR Apache-2.0` | `conditord`, `atrium-install`, `atrium-install-tui` | `conditor` (3 workspace members) |
| [`org.atrium.system.crypta/recipe.toml`](org.atrium.system.crypta/recipe.toml) | `org.atrium.system.crypta` | `MIT OR Apache-2.0` | `atrium-cryptad`, `atrium-crypta-wg`, `atrium-crypta-ac`, `atrium-crypta-ctl`, `atrium-vpnctl` | `crypta` (3 workspace members) |
| [`org.atrium.system.dispensator/recipe.toml`](org.atrium.system.dispensator/recipe.toml) | `org.atrium.system.dispensator` | `MIT OR Apache-2.0` | `atrium-dispensatord` | `dispensator` |
| [`org.atrium.system.fabrica/recipe.toml`](org.atrium.system.fabrica/recipe.toml) | `org.atrium.system.fabrica` | `MIT OR Apache-2.0` | `fabrica` | `portcullis` (`-p fabrica`) |
| [`org.atrium.system.fastid/recipe.toml`](org.atrium.system.fastid/recipe.toml) | `org.atrium.system.fastid` | `MIT OR Apache-2.0` | `fastid` | `atrium-calendar` |
| [`org.atrium.system.fenestra/recipe.toml`](org.atrium.system.fenestra/recipe.toml) | `org.atrium.system.fenestra` | `MIT OR Apache-2.0` | `fenestra-session` | `fenestra-session` |
| [`org.atrium.system.frescod/recipe.toml`](org.atrium.system.frescod/recipe.toml) | `org.atrium.system.frescod` | `MIT OR Apache-2.0` | `frescod` | `frescod` |
| [`org.atrium.system.image-decode/recipe.toml`](org.atrium.system.image-decode/recipe.toml) | `org.atrium.system.image-decode` | `MIT OR Apache-2.0` | `atrium-image-decode` | `atrium-image-decode` |
| [`org.atrium.system.jaild/recipe.toml`](org.atrium.system.jaild/recipe.toml) | `org.atrium.system.jaild` | `MIT OR Apache-2.0` | `atrium-jaild` | `portcullis` (`-p jaild`) |
| [`org.atrium.system.klp/recipe.toml`](org.atrium.system.klp/recipe.toml) | `org.atrium.system.klp` | `MIT OR BSD-2-Clause` | `klpctl` | `atrium-klp` |
| [`org.atrium.system.limen/recipe.toml`](org.atrium.system.limen/recipe.toml) | `org.atrium.system.limen` | `MIT OR Apache-2.0` | `limend` | `limen` |
| [`org.atrium.system.liveupd/recipe.toml`](org.atrium.system.liveupd/recipe.toml) | `org.atrium.system.liveupd` | `MIT OR BSD-2-Clause` | `atrium-liveupd` | `atrium-liveupd` |
| [`org.atrium.system.moderamen/recipe.toml`](org.atrium.system.moderamen/recipe.toml) | `org.atrium.system.moderamen` | `MIT OR Apache-2.0` | `moderamend` | `moderamen` |
| [`org.atrium.system.monstrator/recipe.toml`](org.atrium.system.monstrator/recipe.toml) | `org.atrium.system.monstrator` | `MIT OR Apache-2.0` | `monstratord` | `monstrator` |
| [`org.atrium.system.navigator-ui/recipe.toml`](org.atrium.system.navigator-ui/recipe.toml) | `org.atrium.system.navigator-ui` | `MIT OR Apache-2.0` | `navigator-ui` | `navigator-ui` |
| [`org.atrium.system.navigatord/recipe.toml`](org.atrium.system.navigatord/recipe.toml) | `org.atrium.system.navigatord` | `MIT OR Apache-2.0` | `navigatord` | `navigatord` |
| [`org.atrium.system.oobe/recipe.toml`](org.atrium.system.oobe/recipe.toml) | `org.atrium.system.oobe` | `MIT OR Apache-2.0` | `atrium-oobe` | `atrium-oobe` |
| [`org.atrium.system.opifex/recipe.toml`](org.atrium.system.opifex/recipe.toml) | `org.atrium.system.opifex` | `MIT OR Apache-2.0` | `opifex`, `opifexd`, `opifex-check`, `opifex-fetch` | `portcullis` (`-p opifex`) |
| [`org.atrium.system.opifex-sheetd/recipe.toml`](org.atrium.system.opifex-sheetd/recipe.toml) | `org.atrium.system.opifex-sheetd` | `MIT OR Apache-2.0` | `opifex-sheetd` | `opifex-sheet` |
| [`org.atrium.system.ostiarius/recipe.toml`](org.atrium.system.ostiarius/recipe.toml) | `org.atrium.system.ostiarius` | `MIT OR Apache-2.0` | `ostiarius` | `portcullis` (`-p ostiarius`) |
| [`org.atrium.system.portcullis-cli/recipe.toml`](org.atrium.system.portcullis-cli/recipe.toml) | `org.atrium.system.portcullis-cli` | `MIT OR Apache-2.0` | `portcullis` | `portcullis` (`-p portcullis-cli`) |
| [`org.atrium.system.portcullisd/recipe.toml`](org.atrium.system.portcullisd/recipe.toml) | `org.atrium.system.portcullisd` | `MIT OR Apache-2.0` | `portcullisd`, `atrium-portcullisd-daemon`, `atrium-portcullisd-bootstrap`, `atrium-portcullisd-jclient`, `atrium-portcullisd-aq` | `portcullis` (`-p portcullisd`) |
| [`org.atrium.system.praeco/recipe.toml`](org.atrium.system.praeco/recipe.toml) | `org.atrium.system.praeco` | `MIT OR Apache-2.0` | `praecod` | `praeco` |
| [`org.atrium.system.prelum/recipe.toml`](org.atrium.system.prelum/recipe.toml) | `org.atrium.system.prelum` | `MIT OR Apache-2.0` | `atrium-prelumd`, `prelumctl`, `atrium-prelum-render`, `atrium-prelum-ipp`, `atrium-prelum-browse` | `prelum` (4 workspace members) |
| [`org.atrium.system.sigillum/recipe.toml`](org.atrium.system.sigillum/recipe.toml) | `org.atrium.system.sigillum` | `BSD-2-Clause` | `sigillumd`, `sigillum-fido` | `sigillum` (`sigillumd`, `sigillum-fido`) |
| [`org.atrium.system.stoa/recipe.toml`](org.atrium.system.stoa/recipe.toml) | `org.atrium.system.stoa` | `MIT OR Apache-2.0` | `stoad`, `stoactl`, `stoa-shell` | `stoa` (`-p stoa`) |
| [`org.atrium.system.tabula/recipe.toml`](org.atrium.system.tabula/recipe.toml) | `org.atrium.system.tabula` | `MIT OR Apache-2.0` | `tabulad` | `tabula` |
| [`org.atrium.system.tessera-tools/recipe.toml`](org.atrium.system.tessera-tools/recipe.toml) | `org.atrium.system.tessera-tools` | `BSD-2-Clause` | `mkfs-tessera`, `tessera-fsck`, `tessera-stat`, `tessera-repack`, `tessera-reindex` | `atrium-tessera/rs` (`-p tessera-tools`) |
| [`org.atrium.system.vinculum/recipe.toml`](org.atrium.system.vinculum/recipe.toml) | `org.atrium.system.vinculum` | `BSD-2-Clause` | `vinculumd`, `vinculum-hci`, `vinculum-ctl` | `vinculum` (3 workspace members) |

### Runnable reference examples (`recipes/examples/`, 2 recipes)

| Recipe | Package ID | Backend | Toolchain layers | Notes |
|---|---|---|---|---|
| [`examples/hello-cmake/recipe.toml`](examples/hello-cmake/recipe.toml) | `org.example.hello-cmake` | `cmake` | `c-dev@2026.11` | Self-contained C/CMake reference with `[build.configure]`, private `[output].libs = ["libhellohelper.so"]`, `atrium.toml` overlay, and runnable `src/` fixture. |
| [`examples/hello-meson/recipe.toml`](examples/hello-meson/recipe.toml) | `org.example.hello-meson` | `meson` | `c-dev@2026.11` | Self-contained C/Meson reference with `[build.configure]`, private `[output].libs = ["libhellomeson.so"]` (`$ORIGIN/../lib`), `atrium.toml` overlay, and runnable `src/` fixture. |

## Host CI / pipeline validator

Run the full recipe catalog, set validator, and release-pipeline gate on any
host with Cargo, CMake, Meson, Ninja, OpenSSL, curl, and Python 3.12+:

```sh
sh scripts/fabrica-recipes-check.sh
```

`scripts/fabrica-recipes-check.sh` validates every `recipes/**/recipe.toml`
(`fabrica check --enforce-license`, `fabrica jail-plan`), verifies all 55
first-party recipes against their checked-in primary and `extra_crates`
`Cargo.lock` SHA-256 digests, `Cargo.toml` package/bins/license, and (for
`app`) `atrium.toml` (`id`, `version`, `[app].entry` + `[[workers]].entry`),
confirms `fabrica provenance` succeeds for `app` and fails closed for `system`,
validates all 4 `recipes/sets/*.toml` via `fabrica check-set --enforce-license`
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
fabrica check recipes/org.atrium.system.portcullisd/recipe.toml --enforce-license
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
fabrica vendor recipes/sets/bootstrap-userspace.toml \
  --source-checkout . \
  --out /tmp/atrium-vendor

fabrica build-set recipes/sets/bootstrap-userspace.toml \
  --source-checkout . \
  --vendor-dir /tmp/atrium-vendor \
  --sysroot ~/atrium-vm-amd64/sysroot \
  --target x86_64-unknown-freebsd \
  --tessera-core-lib ./atrium-tessera/core \
  --cargo-target-cache "$HOME/.cache/fabrica-cargo-cache" \
  --out /tmp/fabrica-out \
  --stage-bin-dir /tmp/fabrica-bins \
  --enforce-license
```

Use `--only id1,id2` to cross-build a deterministic subset of a set.
`scripts/bootstrap-atrium.sh` drives `ph_userspace()` directly through
`recipes/sets/bootstrap-userspace.toml` (honoring `FABRICA_VENDOR_DIR` for
fully offline pre-vendored builds).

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
