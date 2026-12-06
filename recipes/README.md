# Fabrica Starter Recipes (`recipes/`)

Declarative, zero-shell-hook build recipes for **Fabrica** (`portcullis/fabrica`;
design specification in [`docs/spec/fabrica.md`](../docs/spec/fabrica.md)).

Fabrica recipes never contain Makefiles, `sh -c` hooks, or user-supplied
`RUSTFLAGS`. Every recipe pins its source revision, lockfile/build-definition
SHA-256 (`Cargo.lock`, `CMakeLists.txt`, or `meson.build`), signed toolchain
layers, bounded resource limits, and permissive SPDX license expression
([`docs/LICENSING-POLICY.md`](../docs/LICENSING-POLICY.md)).

## Layout and repository boundary

| Path | Ownership & purpose |
|---|---|
| `recipes/org.atrium.<name>/` | **First-party Atrium recipes** (`org.atrium.*` apps and session components). These stay in `atrium-os/atrium` alongside `portcullis/fabrica`. |
| `recipes/examples/<name>/` | **Reference templates** demonstrating v1 schema features (C/CMake and C/Meson `[build.configure]`, private `[output].libs`, out-of-tree `atrium.toml` manifest overlay). |
| `atrium-os/fabrica-recipes` *(future)* | **Community third-party recipes** will split into a dedicated repository once the v1 `recipe.toml` schema freezes and third-party submissions begin, while `portcullis/fabrica` and `recipes/org.atrium.*` remain here. |

## Catalog (14 recipes: 12 first-party + 2 runnable examples)

| Recipe | Package ID | Kind | Backend | Toolchain layers | Notes |
|---|---|---|---|---|---|
| [`org.atrium.curia/recipe.toml`](org.atrium.curia/recipe.toml) | `org.atrium.curia` | `app` | `cargo` | `rust@1.100.0`, `c-dev@2026.11` | Curia Settings app (`curia/`, pinned `Cargo.lock` SHA-256 and `curia/atrium.toml`). |
| [`org.atrium.folium.sanitizer/recipe.toml`](org.atrium.folium.sanitizer/recipe.toml) | `org.atrium.folium.sanitizer` | `app` | `cargo` | `rust@1.100.0` | Folium PDF sanitizer role (`atrium-pdf/`, version `1`, `bin/atrium-pdf`). |
| [`org.atrium.forum-bar/recipe.toml`](org.atrium.forum-bar/recipe.toml) | `org.atrium.forum-bar` | `app` | `cargo` | `rust@1.100.0` | Forum top status bar (`forum-bar/`). |
| [`org.atrium.forum-dock/recipe.toml`](org.atrium.forum-dock/recipe.toml) | `org.atrium.forum-dock` | `app` | `cargo` | `rust@1.100.0` | Forum dock launcher (`forum-dock/`). |
| [`org.atrium.forum-overview/recipe.toml`](org.atrium.forum-overview/recipe.toml) | `org.atrium.forum-overview` | `app` | `cargo` | `rust@1.100.0` | Forum window overview switcher (`forum-overview/`). |
| [`org.atrium.forum-shelf/recipe.toml`](org.atrium.forum-shelf/recipe.toml) | `org.atrium.forum-shelf` | `app` | `cargo` | `rust@1.100.0` | Forum notification toast shelf (`forum-shelf/`). |
| [`org.atrium.forum-wm/recipe.toml`](org.atrium.forum-wm/recipe.toml) | `org.atrium.forum-wm` | `app` | `cargo` | `rust@1.100.0` | Forum session window manager (`forum-wm/`). |
| [`org.atrium.player/recipe.toml`](org.atrium.player/recipe.toml) | `org.atrium.player` | `app` | `cargo` | `rust@1.100.0`, `c-dev@2026.11` | Atrium Player (`atrium-player/`, supervisor `bin/atrium-player` + Capsicum worker `bin/atrium-player-decode`). |
| [`org.atrium.prelum-status/recipe.toml`](org.atrium.prelum-status/recipe.toml) | `org.atrium.prelum-status` | `app` | `cargo` | `rust@1.100.0` | Atrium Printing status component (`prelum-status/`). |
| [`org.atrium.scrinium/recipe.toml`](org.atrium.scrinium/recipe.toml) | `org.atrium.scrinium` | `app` | `cargo` | `rust@1.100.0`, `c-dev@2026.11` | Scrinium file manager (`scrinium/`). |
| [`org.atrium.vestibulum/recipe.toml`](org.atrium.vestibulum/recipe.toml) | `org.atrium.vestibulum` | `app` | `cargo` | `rust@1.100.0` | Vestibulum login screen (`vestibulum/`). |
| [`org.atrium.workspaces/recipe.toml`](org.atrium.workspaces/recipe.toml) | `org.atrium.workspaces` | `app` | `cargo` | `rust@1.100.0` | Atrium Workspaces app (`atrium-workspaces/`). |
| [`examples/hello-cmake/recipe.toml`](examples/hello-cmake/recipe.toml) | `org.example.hello-cmake` | `app` | `cmake` | `c-dev@2026.11` | Self-contained C/CMake reference with `[build.configure]`, private `[output].libs = ["libhellohelper.so"]`, `atrium.toml` overlay, and runnable `src/` fixture. |
| [`examples/hello-meson/recipe.toml`](examples/hello-meson/recipe.toml) | `org.example.hello-meson` | `app` | `meson` | `c-dev@2026.11` | Self-contained C/Meson reference with `[build.configure]`, private `[output].libs = ["libhellomeson.so"]` (`$ORIGIN/../lib`), `atrium.toml` overlay, and runnable `src/` fixture. |

## Host CI / pipeline validator

Run the full recipe catalog and release-pipeline gate on any host with Cargo,
CMake, Meson, Ninja, OpenSSL, curl, and Python 3.12+:

```sh
sh scripts/fabrica-recipes-check.sh
```

`scripts/fabrica-recipes-check.sh` validates every `recipes/**/recipe.toml`
(`fabrica check --enforce-license`, `fabrica jail-plan`), verifies all 12
first-party recipes against their checked-in `<subdir>/Cargo.lock` SHA-256 and
`<subdir>/atrium.toml` (`id`, `version`, `[app].entry` + `[[workers]].entry`)
plus `fabrica provenance`, runs live two-directory `fabrica repro-check` +
`fabrica build` execution checks on both `hello-cmake` and `hello-meson`, and
exercises the end-to-end two-build `fabrica` -> `opifex sign --expect` ->
`opifex archive` -> `portcullis/opifex/catalog-repo/publish.sh` (`check` +
tamper/missing-source negative controls + `publish` + catalog verification)
pipeline against an ephemeral local HTTPS server.

## Commands

Run `fabrica` directly if installed on `$PATH`, or invoke it from this checkout
with `cargo run --manifest-path portcullis/Cargo.toml -p fabrica -- <subcommand>`.

### 1. Validate a recipe (including permissive SPDX policy)

```sh
fabrica check recipes/org.atrium.workspaces/recipe.toml --enforce-license
fabrica check recipes/org.atrium.player/recipe.toml --enforce-license
fabrica check recipes/examples/hello-cmake/recipe.toml --enforce-license
fabrica check recipes/examples/hello-meson/recipe.toml --enforce-license
```

### 2. Inspect the FreeBSD `jaild` build-jail plan

Validates every token (refusing injection characters rather than escaping) and
renders the air-gapped `jail.conf` (`vnet = new`, `devfs_ruleset = 22`,
`sysfil_class = "develop"`), `nullfs` mount table, and `rctl` rules:

```sh
fabrica jail-plan recipes/org.atrium.workspaces/recipe.toml
fabrica jail-plan recipes/examples/hello-cmake/recipe.toml
fabrica jail-plan recipes/examples/hello-meson/recipe.toml
```

### 3. Build an unsigned `.insula` bundle tree (`fabrica build`)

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

Build a first-party Cargo recipe with a clean source export (remember: Phase 1
refuses any upstream `.cargo/` directory to prevent `.cargo/config.toml`
injection, so exclude this repo's developer `.cargo/` directory when staging
local checkouts) and a verified vendor archive:

```sh
fabrica build recipes/org.atrium.workspaces/recipe.toml \
  --source-dir /path/to/clean-atrium-src \
  --vendor-archive /path/to/atrium-workspaces-vendor.tar.gz \
  --out /tmp/atrium-workspaces-bundle \
  --enforce-license
```

On an Atrium FreeBSD host with `atrium-jaild` running and signed toolchain
layers installed under `/var/lib/atrium/layers/`, add `--jail` (and optional
`--jaild-socket /var/run/atrium/jaild.sock`) to run Phase 2 inside an air-gapped
`_fabrica` build jail (`vnet = new`, `rctl`, `devfs_ruleset = 22`).

`fabrica build` never holds or touches signing keys; it packs unsigned via
`opifex::app::pack_with_components` and prints the 4-field `opifex sign --list`
tuple (`<id> <version> sha256:<content> sha256:<manifest>`).

### 4. Verify two-directory bit-for-bit reproducibility (`fabrica repro-check`)

Builds the recipe twice in independent temporary directories of distinct path
lengths and asserts byte-identical `content.index` and `atrium.toml` SHA-256
digests:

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

### 5. Emit canonical catalog provenance (`fabrica provenance`)

Produces the canonical `opifex_catalog::SourceProvenance` TOML (`<= 8 KiB`,
requiring `https://` URLs and a 40-char lowercase hex `commit`) consumed by
`opifex catalog add --source` and `portcullis/opifex/catalog-repo/publish.sh`:

```sh
fabrica provenance recipes/org.atrium.workspaces/recipe.toml \
  --enforce-license \
  --out /tmp/org.atrium.workspaces.source.toml
```

### 6. Offline sign and publish to an Opifex catalog (`opifex catalog add --source`)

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

1. `id` is a valid reverse-DNS identifier (never `dev.*`) matching `[app].id` in
   `[build].manifest`; `version` matches `[app].version`.
2. `[source]` uses plain `https://` URLs (never credentials, never `file://`),
   pins a 40-char lowercase hex `commit` (or 64-char `archive_sha256`), and pins
   the exact 64-char `lock_sha256` of `Cargo.lock` / `CMakeLists.txt` /
   `meson.build`.
3. `[package].license` satisfies Atrium's permissive allowlist
   (`--enforce-license`, [`docs/LICENSING-POLICY.md`](../docs/LICENSING-POLICY.md)).
4. `[output].libs` lists only private shared libraries (never base system
   libraries such as `libc.so*`, `libm.so*`, `libthr.so*`, or `ld-elf*`).
5. Every checked-in `recipe.toml` passes:
   - `fabrica check <recipe.toml> --enforce-license`
   - `fabrica jail-plan <recipe.toml>`
   - `fabrica provenance <recipe.toml> --enforce-license` (for git-pinned catalog recipes)
   - `sh scripts/fabrica-recipes-check.sh` (full catalog + live repro/build + `publish.sh` pipeline gate)
