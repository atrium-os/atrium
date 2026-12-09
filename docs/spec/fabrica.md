# Fabrica: reproducible source builds and bundle recipes

> *Fabrica* (Latin): a Roman workshop or manufactory. *"Fabrica builds the bundle; Opifex
> verifies and installs it."*

**Status:** M1 + M2 + M3 + Fleet (`kind = "system"`, multi-crate `[[build.extra_crates]]`,
`fabrica check-set` / `vendor` / `build-set`, and `scripts/bootstrap-atrium.sh` cutover)
built & verified (§8), including live signed `rust@1.100.1` toolchain-layer Cargo
jailed-rebuild gate (`scripts/vm-fabrica-rust-check.sh` 26/26), interactive `opifex-sheetd`
-> `opifexd` (`Request::RebuildSourceApproved`) -> `opifex-fetch` -> `fabrica
rebuild-release --jail` -> `atrium-jaild serve` E2E gate (`scripts/vm-fabrica-sheet-check.sh`
28/28 against real headless `frescod`), live non-dry-run FreeBSD `jaild` M2 gate
(`scripts/vm-fabrica-m2-check.sh` 36/36), full **57-recipe** `recipes/` catalog (20 `app` +
35 `system` + 2 runnable C/CMake/Meson examples) + **4 declarative `recipes/sets/*.toml`** +
host CI gate (`scripts/fabrica-recipes-check.sh` 307/307), live real-Atrium `fabrica
build-set --enforce-license` cross-build proof (**13 real Atrium recipes / 23 stripped
FreeBSD `x86_64-unknown-freebsd` PIE ELFs**, including `portcullisd`, `opifex`, self-built
`fabrica`, `atrium-jaild`, `atrium-volumes`, `atrium-liveupd`, `klpctl`, multi-crate
`conditor`, `forum-wm`, `forum-bar`, `forum-dock`, and `atrium-term-socket`), and Hostkey
Atrium `16.0-CURRENT` `jail-sysfil` (`develop = 2`) verification (149/149 across `recipes`,
`m2`, and `sheet`). Running `vm-fabrica-rust-check.sh` and real-`frescod`
`vm-fabrica-sheet-check.sh` under Atrium `16.0-CURRENT` `jail-sysfil` (and `aarch64`), plus
splitting community third-party recipes into `atrium-os/fabrica-recipes`, remain.
**Scope:** Atrium's unified Rust source-build and catalog-rebuild orchestrator
(`portcullis/fabrica`, CLI binary `fabrica`), the signed `Release.source` provenance schema
(`opifex_catalog::source::SourceProvenance`), the declarative `recipe.toml` format, the
four-phase air-gapped build security model, offline signing and `opifex source <id>` identity
verification, phased milestones, and threat model.

Related: [opifex.md](opifex.md) (§4.2 content index, §6 catalog, §8.3 toolchain layers,
§10.4 offline signing, §10.5 rebuild from source, §11.1 component inventory),
[dev-tools.md](dev-tools.md) (workspaces, toolchains, `develop` syscall class),
[portcullis.md](portcullis.md) (manifests, `vnet = new` network isolation),
[atrium-bundle-format.md](atrium-bundle-format.md) (`.insula` bundles),
[nuntius.md](nuntius.md) (sandboxed fetcher),
[jail-sysfil.md](jail-sysfil.md) (`develop` syscall class),
[jaild-policy.md](jaild-policy.md) (`jaild` allowlist & `rctl`),
[arca.md](arca.md) (app identity, secret isolation),
[sigillum.md](sigillum.md) (WebAuthn private RPs),
[homes.md](homes.md) (`dev.` publisher & local dev bundles),
[LICENSING-POLICY.md](../LICENSING-POLICY.md),
[LANGUAGE-POLICY.md](../LANGUAGE-POLICY.md),
[NAMING.md](../NAMING.md).

---

## 1. Short answer and positioning

- **One unified Rust orchestrator (`fabrica`, crate `portcullis/fabrica`), no daemon.**
  Fabrica is invoked directly by CI, developers, or `opifex source <id>`. It supports two
  modes over the same air-gapped, reproducible pipeline:
  1. **Catalog rebuild mode (`opifex source <id>`, [opifex.md](opifex.md) §10.5):**
     rebuilds any published catalog release from its signed `Release.source` provenance
     (`opifex_catalog::source::SourceProvenance`). If the locally built bundle matches the
     published release bit-for-bit on **both** `content.index` and `atrium.toml` SHA-256,
     the published signature and publisher identity are preserved; any difference strictly
     downgrades the output to a local `dev.` bundle signed only by the machine's dev key.
  2. **Ports / recipe mode (`fabrica build` / `fabrica repro-check`):** builds upstream
     software from a declarative `recipe.toml`, optional hash-pinned `[[patch]]` files, and
     an `atrium.toml` manifest overlay. Supports Rust/Cargo in M1–M2 and C/C++ CMake/Meson
     in M3.
- **Always outputs a standard unsigned `.insula` bundle.** Fabrica never mutates host
  `/usr/local`, never installs into global system prefixes, and never holds or touches
  release, platform, publisher, or dev signing keys during compilation. Packing runs
  `opifex::app::pack(..., None)` (unsigned); signing is always a separate offline or
  local-dev step.
- **Preserves Opifex's binary-first catalog model.** Ordinary package installation remains
  binary-only ([opifex.md](opifex.md) decision 7): users never run compilers implicitly
  during `opifex get` or background updates. Source builds are explicit (`opifex source` or
  `fabrica build`), and Atrium's own CI produces published catalog binaries through the
  exact same Fabrica pipeline so anyone can independently verify published releases
  ([opifex.md](opifex.md) decision 16).
- **Base system stays out of scope.** The FreeBSD kernel, base world, and base daemons
  remain on FreeBSD's `tools/build/make.py` ([opifex.md](opifex.md) decision 12).
- **Repository boundary.** The `fabrica` engine (`portcullis/fabrica`) and first-party
  `org.atrium.*` recipes stay in `atrium-os/atrium`. Community third-party recipes may split
  into a dedicated repository (e.g. `atrium-os/fabrica-recipes`) once the v1 `recipe.toml`
  schema freezes in M3.

```text
Phase 1: Fetch & Verify          Phase 2: Hermetic Build         Phase 3: Hostile-Output Audit     Phase 4: Offline Sign / Rebuild Gate
(networked via Nuntius /         (air-gapped: empty vnet=new     (host auditor, O_NOFOLLOW,        (zero build code executed;
 opifex-fetch; ZERO code exec)    or HostIsolated env_clear())    bounded reads, NO keys)           requires BOTH content & manifest)
┌───────────────────────────┐    ┌──────────────────────────┐    ┌────────────────────────────┐    ┌──────────────────────────────────┐
│ • git commit / tarball    │    │ • RO /build/src          │    │ • Reject symlinks, setuid, │    │ CI / Publisher (opifex.md §10.4) │
│   SHA-256 verified before │───▶│ • RO /build/vendor       │───▶│   hardlinks, devs, bombs   │───▶│   2-build `opifex sign --expect` │
│   any extraction          │    │ • RO /atrium/toolchains  │    │ • SPDX permissive audit    │    │   on offline hardware token      │
│ • Cargo.lock SHA-256      │    │ • RW /build/work (capped)│    │ • portcullis_toml::validate│    ├──────────────────────────────────┤
│ • [[patch]] SHA-256       │    │ • --offline --locked     │    │ • opifex::app::pack(None)  │    │ On-device `opifex source <id>`   │
│ • Generate offline        │    │ • SOURCE_DATE_EPOCH,     │    │ • Emit 4-field `opifex     │    │   Both hashes match -> keep pub  │
│   .cargo/config.toml      │    │   --remap-path-prefix    │    │   sign --list` tuple       │    │   Any diff -> `dev.` + file diff │
└───────────────────────────┘    └──────────────────────────┘    └────────────────────────────┘    └──────────────────────────────────┘
```

---

## 2. Catalog source provenance (`opifex_catalog::source::SourceProvenance`)

Catalog entries attach reproducible build provenance directly to `opifex_catalog::Release`
so every syncing machine verifies it as part of the append-only Merkle log
([opifex.md](opifex.md) §6).

### 2.1 Attachment on `Release` and compatibility policy

```rust
// portcullis/opifex-catalog/src/lib.rs
pub struct Release {
    // ... existing fields (id, version, arch, kind, signer, manifest, sig,
    //     archive_sha256, archive_size, urls, publisher, cas_*) ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<source::SourceProvenance>,
}
```

- **Backward compatibility:** `source` is optional (`None`) on `Release` so existing log
  entries and third-party catalogs continue to parse and sync without change. When a release
  omits `source`, the Opifex install sheet displays `"source not published"` and `opifex
  source <id>` refuses with a clear diagnostic.
- **Atrium catalog policy:** required for all Atrium-published (`org.atrium.*`) catalog
  entries once enabled in the publishing pipeline ([opifex.md](opifex.md) decision 16).
- **Strict deserialization:** `SourceProvenance` carries `#[serde(deny_unknown_fields)]`.
  Unknown keys in `[release.source]` fail closed.

### 2.2 Exact schema and validation invariants

Every field of `opifex_catalog::source::SourceProvenance` is validated by
`SourceProvenance::validate(&self) -> Result<(), String>`:

| Field | Rust type | Presence / Default | Invariants (fail-closed) |
|---|---|---|---|
| `url` | `String` | Required | Plain `https://` git repository or pinned source-tarball URL; `<= 512` bytes (`MAX_URL_LEN`); ASCII graphic characters only (`0x21..=0x7e`, no whitespace or control characters); valid non-empty host (and optional non-zero port); no `@` (no userinfo/credentials in authority); no `\` or `#` fragment; no empty `//` segments; no `.` or `..` path segments (raw or percent-encoded); no malformed percent-encoding or percent-encoded control chars/slashes. |
| `commit` | `String` | Required | Exact 40 lowercase hexadecimal characters (`[0-9a-f]{40}`). |
| `archive_sha256` | `String` | Optional (`""` omitted) | Exact 64 lowercase hexadecimal characters (`[0-9a-f]{64}`). When non-empty, pins the source tarball served at `url` so Phase 1 (`fabrica rebuild-release`) fetches and verifies the source archive through jailed `opifex-fetch` / Nuntius without requiring host `git`; omitted from `canonical_toml()` when empty so existing provenance digests remain byte-identical. |
| `lock_sha256` | `String` | Required | Exact 64 lowercase hexadecimal characters (`[0-9a-f]{64}`): SHA-256 of `Cargo.lock` (or the backend's lockfile) at `commit`. |
| `toolchains` | `Vec<String>` | Required | `1..=8` entries (`MAX_TOOLCHAINS`), no duplicate references and no duplicate layer `<name>` (each layer mounts uniquely at `/atrium/toolchains/<name>`). Each entry is `<name>@<version>`, `<= 128` bytes total (`MAX_TOOLCHAIN_LEN`), matching `portcullis_toml::layer::parse_ref` (`name`: 1..=32 lowercase ASCII letters, digits, dashes starting with `[a-z]`; `version`: 1..=32 ASCII alphanumerics, `.`, `-`, `+` starting with `[A-Za-z0-9]`). |
| `build_kind` | `String` | Optional, default `"cargo"` | Allowlisted `"cargo"` \| `"cmake"` \| `"meson"`. |
| `subdir` | `String` | Optional (`""` omitted) | Safe relative path within the repository; `<= 256` bytes (`MAX_SUBDIR_LEN`); safe ASCII relative path characters only (`[A-Za-z0-9/._+-@]`); no leading `/`, trailing `/`, or leading `-`; no `\`; no `..` or `.` path components; no empty segments (`//`); no NUL or control characters (`< 0x20` or `0x7f`). |
| `vendor_url` | `String` | Optional (`""` omitted) | Plain `https://` URL obeying the exact same URL rules as `url` (`<= 512` bytes, ASCII graphic only, valid host, no `@`, no `\`/`#`, no `.`/`..`). **Must be paired with `vendor_sha256`**: both set or both empty. |
| `vendor_sha256` | `String` | Optional (`""` omitted) | Exact 64 lowercase hexadecimal characters (`[0-9a-f]{64}`). **Must be paired with `vendor_url`**: both set or both empty. |
| `source_date_epoch` | `u64` | Optional (`0` omitted) | Commit timestamp in Unix seconds, exported as `SOURCE_DATE_EPOCH`; bounded to `<= 4_102_444_800` (`MAX_SOURCE_DATE_EPOCH`, 2100-01-01T00:00:00Z). |

### 2.3 Canonical form, digest, and enforcement points

- `SourceProvenance::parse(text: &str) -> Result<Self, String>` bounds standalone TOML to
  8 KiB (`MAX_PROVENANCE_TOML_BYTES`), parses with `deny_unknown_fields`, and calls
  `validate()`.
- `SourceProvenance::validate(&self) -> Result<(), String>` checks every invariant above.
- `SourceProvenance::canonical_toml(&self) -> Result<String, String>` validates first and
  serializes deterministically.
- `SourceProvenance::digest_hex(&self) -> Result<String, String>` returns the 64-char
  lowercase SHA-256 hex digest of `canonical_toml()`.
- **Fail-closed catalog enforcement:** `release.source` is validated whenever a `Release`
  is parsed or checked — in `Entry::parse`, `check_release`, `Log::append` / `Log::replay`,
  and `Client::update` / client verification. A malformed `source` table in any catalog
  entry is rejected both at publish time and at client sync time; no partial or unvalidated
  provenance can enter a local catalog database.
- **No unpinned ambient dependencies:** Atrium apps do not dynamically link one another (they
  talk to system services over Aqueduct/Castellum), so there is no inter-package build graph
  to resolve. Any crate or vendored input missing at rebuild time is reported by name rather
  than silently substituted with a newer version.

### 2.4 Example `[release.source]` TOML

```toml
[release.source]
url = "https://github.com/atrium-os/atrium.git"
commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"
lock_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
toolchains = ["rust@1.91.0", "c-dev@2026.11"]
build_kind = "cargo"
subdir = "apps/atrium-edit"
vendor_url = "https://github.com/atrium-os/catalog-blobs/releases/download/v0.4.0/atrium-edit-vendor.tar.gz"
vendor_sha256 = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
source_date_epoch = 1796572800
```

---

## 3. Declarative recipe schema (`recipe.toml`)

Recipes describe how Fabrica builds an application, runtime, font, driver, or toolchain
layer into an `.insula` bundle. Unlike traditional BSD ports trees, Fabrica recipes contain
**no Makefiles, no `sh -c` snippets, no `pre_build`/`post_build` shell hooks, and no
user-supplied `RUSTFLAGS`**.

### 3.1 Parse and bounding rules

- Loaded strictly with `opifex::content::read_regular_nofollow` capped at **256 KiB**
  (`opifex::content::MAX_MANIFEST`). Symlinks, FIFOs, devices, and oversized files are
  refused before parsing.
- Every struct in the recipe schema carries `#[serde(deny_unknown_fields)]`.
- Every identifier, path, binary name, feature token, target triple, and limit is validated
  against a strict ASCII allowlist before any filesystem operation or subprocess invocation.
  Flag-like tokens starting with `-` are refused everywhere a positional or value argument
  is expected (preventing `--` option injection into `cargo`, `git`, `patch`, or `strip`).

### 3.2 Sections and fields

#### `[package]` (required)

| Field | Type | Validation rules |
|---|---|---|
| `id` | `String` | Validated reverse-DNS package id (e.g. `org.atrium.edit`, `org.atrium.system.jaild`, `com.example.tool`). Refuses `dev.` ids in release recipes (`portcullis_trust::is_dev`), refuses `/`, leading `.`, whitespace, quotes, semicolons, and control chars. Must match `[app].id` in `[build].manifest` for `kind = "app"`. |
| `kind` | `String` | Allowlisted `"app"` \| `"runtime"` \| `"font"` \| `"driver"` \| `"layer"` \| `"system"`. `"system"` packages first-party system daemons and base tools into `system.toml` (`atrium-system-pkg/1`) + `content.index` + `components.index` + `bin/*` (never `atrium.toml`; `to_source_provenance()` fails closed for `"system"`). |
| `version` | `String` | Non-empty ASCII graphic string (semver, no whitespace/control chars). Must match `[app].version` in `[build].manifest` (or `Cargo.toml` for `"system"`). |
| `license` | `String` | Non-empty SPDX license expression. Validated against Atrium's permissive allowlist (§4.3) when `--enforce-license` is set. |

#### `[source]` (required)

| Field | Type | Validation rules |
|---|---|---|
| `url` | `String` | Plain `https://` URL obeying the same URL rules as `SourceProvenance.url` (`<= 512` bytes, ASCII graphic, non-empty host, no `@`, no `..`). A `file://` URL is accepted **only** when an explicit offline/test flag is enabled — never by default and never in published catalog provenance. |
| `commit` | `String` (optional) | Exact 40 lowercase hex chars. Either `commit` or `archive_sha256` (or both) MUST be present. |
| `archive_sha256` | `String` (optional) | Exact 64 lowercase hex chars pinning a source tarball before extraction. |
| `lock_sha256` | `String` | Required exact 64 lowercase hex chars pinning `Cargo.lock` (or backend lockfile). |
| `subdir` | `String` (optional) | Safe relative path (`<= 256` bytes, no leading `/`, no `\`, no `.`/`..`, no `//`, no control chars). |
| `vendor_url` | `String` (optional) | Plain `https://` URL (or `file://` only in explicit offline/test mode). Paired with `vendor_sha256`. |
| `vendor_sha256` | `String` (optional) | Exact 64 lowercase hex chars. Paired with `vendor_url` (both set or both empty). |
| `source_date_epoch` | `u64` (optional) | Unix timestamp exported as `SOURCE_DATE_EPOCH` (`<= 4_102_444_800`; defaults to `1_700_000_000` when omitted in local recipes; pinned to commit timestamp for reproducible releases). |

#### `[[patch]]` (optional array, `0..=32` entries)

| Field | Type | Validation rules |
|---|---|---|
| `path` | `String` | Safe relative path within the recipe directory (no leading `/`, no `..`, no symlinks). |
| `sha256` | `String` | Exact 64 lowercase hex chars; verified on regular-file bytes (`O_NOFOLLOW`) before patching. |

#### `[toolchain]` (required)

| Field | Type | Validation rules |
|---|---|---|
| `layers` | `Vec<String>` | `1..=8` unique `<name>@<version>` layer references matching `portcullis_toml::layer::parse_ref` (`<= 128` bytes each). |
| `arch` | `String` | Allowlisted `"aarch64"` \| `"amd64"`. |

#### `[build]` (required)

| Field | Type | Validation rules |
|---|---|---|
| `kind` | `String` | Typed backend: `"cargo"` \| `"cmake"` \| `"meson"` (all three implemented). |
| `manifest` | `String` (default `""`) | Safe relative path to the bundle's `atrium.toml` manifest overlay (required non-empty for `"app"` / non-`"system"`; **must** be omitted or empty when `[package].kind = "system"` so desktop manifests cannot masquerade as system builds). |
| `package` | `String` (optional) | Cargo-only (`1..=64` ASCII `[A-Za-z0-9_-]`, cannot start with `-`). Selects an explicit workspace member via `cargo build -p <pkg>`. |
| `bins` | `Vec<String>` | `1..=16` unique validated binary names (ASCII alphanumerics, `-`, `_`; cannot start with `-`), or required empty `[]` when `lib = true`. |
| `lib` | `bool` | Default `false`. Cargo + `kind = "system"` only (mutually exclusive with `no_std_static` and non-empty `bins`). Requires `output.libs` or `output.static_libs` non-empty, builds Cargo `--lib` targets (`cdylib`/`staticlib`), omits `Scrt1.o` and `--dynamic-linker` on cross-builds, and stages declared `output.libs` / `output.static_libs`. |
| `soname` | `String` (optional) | Allowed only when `lib = true`. Must pass the private shared-library name validator (forbids base system libs including `libsys` and `libcompiler_rt`). Emits `-C link-arg=-soname=<soname>` (cross `rust-lld`) or `-Wl,-soname=<soname>` (native ELF) and is verified against `DT_SONAME` in Phase 3 ELF64 audit. |
| `no_std_static` | `bool` | Default `false`. Cargo + `kind = "system"` only (mutually exclusive with `lib`). Builds `#![no_std]` static non-PIE Hospes ELFs without requiring a FreeBSD sysroot using fixed audited static `RUSTFLAGS`, `-Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem --config profile.release.panic="abort"`, and strict Phase 3 static ELF audit (`>= 1` `PT_LOAD`, `0` `DT_NEEDED`, no `PT_INTERP`, no `DT_RUNPATH`/`DT_SONAME`, NX `PT_GNU_STACK`). Supports `extra_crates`. |
| `features` | `Vec<String>` | `0..=64` validated feature tokens (cannot start with `-`, no whitespace/control chars). Default `[]`. |
| `no_default_features` | `bool` | Default `false`. Passes `--no-default-features` to Cargo when `true`. |
| `profile` | `String` | Default `"release"`. Safe allowlisted profile token (cannot start with `-`). |
| `target` | `String` (optional) | Validated Rust target triple (e.g. `aarch64-unknown-freebsd`, `x86_64-unknown-freebsd`; ASCII alphanumerics, `-`, `_`; cannot start with `-`). |
| `configure` | `BTreeMap<String, String>` | Default `{}`. `0..=64` (`MAX_CONFIGURE_OPTS`) typed project configure options for `"cmake"` and `"meson"` (rejected on `"cargo"`). Keys: `1..=128` safe ASCII bytes starting with `[A-Za-z_]` (no `-` prefix, whitespace, `:`, `.`, or shell metachars). Values: `1..=256` safe ASCII token bytes (no `-` prefix, `..`, whitespace, or shell metachars). Fail-closed case-insensitive blocklists reject all `CMAKE_*`, `FETCHCONTENT_*`, `CPACK_*`, `CTEST_*`, `CPM_*`, `VCPKG_*`, `CONAN_*`, `*COMPILER*`, and `*_TOOLCHAIN*` for CMake, and `native_file*`, `cross_file*`, `wrap_mode`/`wrap_*`, `force_fallback_for`, `layout`, install-path/buildtype/compiler/linker/sanitizer overrides (`*_args`, `*_link_args`, `b_*`, `cmake_*`, `pkg_config*`) for Meson. |
| `extra_crates` | `Vec<ExtraCrateBuild>` | Cargo-only, `0..=8` (`MAX_EXTRA_CRATES`) companion crate entries (`subdir`, 64-hex `lock_sha256` matching `<subdir>/Cargo.lock`, optional `package`, `1..=16` `bins`, optional `features` / `no_default_features`). Enforces consistent `lock_sha256` on shared workspace subdirs, globally unique binary names (`<= 32` total across `all_bins()`), full Phase 1 lockfile verification, Phase 2 execution in both `HostIsolated` and `FreeBsdJailRunner`, and Phase 3 SPDX + `components.index` coverage across primary and every extra crate. |

#### `[output]` (optional, `#[serde(default)]`)

Controls how build artifacts and static files are staged into the unsigned bundle tree.
Compiled binaries in `[build].bins` are placed at the executable paths declared by
`[build].manifest` (`Manifest::entry()` — `[app].entry` optionally overridden by
`[bundle].entry` — and any `[[workers]].entry`).

| Field | Type | Default / Validation rules |
|---|---|---|
| `strip` | `bool` | Default `true`. Deterministically strips debug symbols from staged ELF binaries (and uses `--strip-unneeded` for C `.so` libs; never strips `.a` static archives). |
| `assets` | `Vec<{ src, dst }>` | Default `[]`, `0..=64` entries. Copies static regular files from verified source (`src`) into bundle staging (`dst`). Both `src` and `dst` must be safe relative paths (`O_NOFOLLOW`, no `..`, no symlinks). `dst` forbids reserved top-level bundle files (`atrium.toml`, `atrium.toml.sig`, `content.index`, `components.index`, and `opifexd`'s revision marker) and forbids colliding with staged binaries or duplicate destinations. |
| `libs` | `Vec<String>` | Default `[]`, `0..=32` (`MAX_LIBS`) unique private shared library filenames (`1..=128` ASCII bytes starting with `[A-Za-z]`, ending with `.so` or `.so.<ver>`, no `/`, `\`, or `..`). Audited via `O_NOFOLLOW`, hardened ELF64 LE parser (`>= 1` non-overlapping `PT_LOAD`, `ET_DYN`, target arch, optional `DT_SONAME`, `!PT_INTERP`, NX `PT_GNU_STACK`, `DT_STRSZ`-bounded dynamic strings, refusal of duplicate `PT_DYNAMIC`/`DT_STRTAB`/`DT_STRSZ`/`DT_SONAME`/`DT_RUNPATH`/`PT_GNU_STACK`, refusal of `DT_RPATH`/`DT_AUXILIARY`/`DT_FILTER`/`DT_AUDIT`/`DT_DEPAUDIT`/`SHN_XINDEX`, allowlisted `DT_NEEDED`), non-setuid, `nlink == 1`, rejecting undeclared `.so` files and base system libraries (`libc.so*`, `libm.so*`, `libthr.so*`, `libsys.so*`, `libcompiler_rt*`, `ld-elf*`), and staged under `lib/<name>` (`0o644`). |
| `static_libs` | `Vec<String>` | Default `[]`, `0..=8` entries, `kind = "system"` only (and requires `build.lib = true` for Cargo recipes). Each entry matches `lib[A-Za-z0-9._-]+\.a` (`<= 64` bytes, no `/`, `..`, or leading `-`; forbids base-system archives `libc.a`, `libm.a`, `libthr.a`, `libgcc*.a`, `libcompiler_rt.a`, `libsys.a`, etc.; no collision with `libs` or `assets`). Verified via full bounded POSIX/GNU/BSD `ar` parser to exact EOF (`>= 1` object member, 60-byte headers, 2-byte alignment, ELF64 LE `ET_REL` + `expected_arch` check on object members), staged at `lib/<name>` (`0o644`, never stripped), and recorded in `content.index`, `components.index`, and `system.toml`. |

#### `[limits]` (optional, `#[serde(default)]`)

Bounded resource ceilings for Phase 2 and Phase 3. Recipes may only choose values within
hard platform maxima; values outside the permitted range fail validation.

| Field | Type | Default | Allowed range | Purpose |
|---|---|---|---|---|
| `timeout_secs` | `u64` | `1800` | `1..=7200` | Overall jail wall-clock deadline enforced by the host supervisor watchdog, plus per-process `rctl wallclock:sigkill=<timeout_secs>/process` hang cap. |
| `max_output_bytes` | `u64` | `536870912` (512 MiB) | `1..=2147483648` (2 GiB) | Total staged bundle byte ceiling in Phase 3 audit. |
| `max_ram_mb` | `u64` | `4096` | `64..=65536` | Per-jail RAM cap (`rctl memoryuse:sigkill`). |
| `max_procs` | `u32` | `256` | `1..=4096` | Per-jail process/thread cap (`rctl maxproc:deny`). |
| `pcpu` | `u32` | `400` | `1..=1600` | Per-jail CPU percentage cap (`rctl pcpu:deny`; 100 = 1 core). |
| `work_disk_mb` | `u64` | `4096` | `64..=65536` | Backing dataset/volume quota cap for writable `/build/work` (necessary because FreeBSD `rctl memoryuse` does not count `tmpfs` pages and `nullfs` has no mount-level size option; see `portcullis/jaild/src/validator.rs`). |

### 3.3 Example `recipe.toml`

```toml
[package]
id = "org.atrium.edit"
kind = "app"
version = "0.4.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://github.com/atrium-os/atrium.git"
commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"
lock_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
subdir = "apps/atrium-edit"
vendor_url = "https://github.com/atrium-os/catalog-blobs/releases/download/v0.4.0/atrium-edit-vendor.tar.gz"
vendor_sha256 = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
source_date_epoch = 1796572800

[[patch]]
path = "patches/0001-reproducible-path.patch"
sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[toolchain]
layers = ["rust@1.91.0", "c-dev@2026.11"]
arch = "aarch64"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["atrium-edit"]
features = ["fresco"]
no_default_features = false
profile = "release"
target = "aarch64-unknown-freebsd"

[output]
strip = true
assets = [
  { src = "LICENSE-MIT", dst = "share/licenses/LICENSE-MIT" },
]

[limits]
timeout_secs = 1800
max_output_bytes = 268435456
max_ram_mb = 4096
max_procs = 256
pcpu = 400
work_disk_mb = 4096
```

### 3.4 Deriving `SourceProvenance` from a recipe

When CI or `opifex catalog add` publishes a package built from a `recipe.toml`, it populates
`Release.source` directly from `[source]`, `[toolchain].layers`, and `[build].kind` (requiring
`https://` URLs and an exact 40-char `commit` — `file://` URLs are never accepted into
`SourceProvenance`). Any recipe using local `[[patch]]` files either commits the recipe
repository revision as the provenance source or carries the patched tree at a pinned commit
so `opifex source <id>` reproduces the exact published hashes without out-of-band state.

---

## 4. Strict 4-phase air-gapped security model

Build systems execute arbitrary untrusted code (`build.rs`, Rust proc-macros, `CMakeLists.txt`,
`meson.build`, configure scripts). Fabrica assumes every upstream source tree, archive,
lockfile, build script, and build output is actively hostile and isolates each trust boundary
into a separate phase.

### 4.1 Phase 1: Fetch & Verify (networked, zero code execution)

Phase 1 is the **only** phase permitted to touch the network. It executes zero compiler or
upstream code.

- **Network transport:** on Atrium devices, all HTTPS fetches run through jailed
  [Nuntius](nuntius.md) / `opifex-fetch` (`net-fetch`, address-pinned, no LAN, no Arca
  credentials). URLs with embedded credentials (`@`), non-`https://` schemes, or control
  characters are refused before any socket opens.
- **Git hardening (when fetching by commit):** invocations pass explicit `Command::arg`
  parameters with `--` argument terminators, `core.hooksPath=/dev/null`,
  `core.fsmonitor=false`, `core.symlinks=false`, and `protocol.file.allow=never` (outside
  explicit offline test mode) so fetching a repository can never trigger hooks or local-file
  submodule reads.
- **Hash-before-unpack:** every downloaded tarball (source `archive_sha256` and vendor
  `vendor_sha256`) is streamed and verified against its exact SHA-256 **before** any tar or
  gzip decoder reads a single header.
- **Hostile archive defenses:** safe extraction refuses:
  - absolute paths (`/etc/passwd`), Windows separators (`\`), and `..` traversal (zip-slip);
  - symlinks escaping the extraction root (and rejects symlinks in untrusted vendor/source
    archives where regular files are expected);
  - hard links (`Link` tar entries);
  - setuid, setgid, and sticky mode bits (`mode & 0o7000 != 0`);
  - device nodes, FIFOs, and Unix domain sockets;
  - entry-count bombs and decompressed byte-count bombs (enforced cumulatively while
    streaming, before buffering).
- **Pre-build lockfile & patch checks:**
  - `Cargo.lock` (or backend lockfile) is read with `opifex::content::read_regular_nofollow`
    and must match `lock_sha256` **before** Phase 2 starts. Any mismatch aborts immediately.
  - Every `[[patch]]` file is read with `read_regular_nofollow`, verified against its pinned
    `sha256`, and inspected to reject path traversal (`../`, leading `/`) or symlink targets
    before being applied to a staged copy of the source tree.
- **Offline Cargo configuration:** Fabrica writes a deterministic `.cargo/config.toml` that
  replaces `crates-io` strictly with the verified read-only `vendor/` directory so `cargo`
  cannot open a network socket even on host builds without a FreeBSD `vnet`.

### 4.2 Phase 2: Hermetic Build (air-gapped, disposable jail)

Phase 2 compiles the verified inputs in an isolated environment with **zero network**,
**zero secrets**, and **deterministic build parameters**. Fabrica defines a `SandboxBackend`
trait with two concrete implementations:

#### 4.2.1 On-device FreeBSD jail (`FreeBsdJailPlan`, M2)

On Atrium, `jaild` is the sole caller of `jail_set(2)` (`AGENTS.md`). Fabrica never calls
`jail_set(2)` directly; it constructs a validated `FreeBsdJailPlan` whose parameters and
mounts are submitted through `jaild` under a dedicated build-jail profile in
`etc/jaild.policy.toml`:

- **Network isolation (`network = "none"`):**
  - `vnet = new;` with **zero** network interfaces moved into the jail and **no** `ip4` or
    `ip6` parameters. As established in `portcullis/portcullis-jail/src/capabilities.rs`,
    FreeBSD's kernel refuses `ip4`/`ip6` settings on a `vnet` jail, while `ip4=disable`
    without `vnet=new` leaks host interface names and MAC addresses. An empty `vnet = new`
    gives complete network isolation with zero routes and zero host NIC visibility.
- **Jail parameters (all rendered strictly from validated tokens — never escaped):**
  - `vnet = new;`
  - `allow.raw_sockets = false;`
  - `persist = false;`
  - `enforce_statfs = 2;`
  - `children.max = 0;`
  - `mount.devfs = true;`
  - `devfs_ruleset = 22;` (minimal safe devfs ruleset: `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/fd`)
  - `exec.clean = true;`
  - `exec.system_jail_user = true;`
  - `exec.jail_user = "_fabrica";` (unprivileged build UID; privilege drop verified before exec)
- **Syscall class:** `sysfil_class = "develop"` ([jail-sysfil.md](jail-sysfil.md)), resolved
  and applied by `jaild` policy (not a raw `jail.conf` key). Permits compiler/linker
  `fork`/`execve`/`wait4` trees while blocking unauthorized host and kernel administration
  syscalls.
- **Mounts (strict read-only inputs, single bounded writable scratch):**
  - `/build/src` — `nullfs` mounted `ro,nosuid,noexec` (verified source tree)
  - `/build/vendor` — `nullfs` mounted `ro,nosuid,noexec` (verified vendor tree, when present)
  - `/atrium/toolchains/<name>` — `nullfs` mounted `ro,nosuid` (signed platform toolchain
    layers from `/var/lib/atrium/layers/<name>@<version>`)
  - `/build/work` — `nullfs` mounted `rw,nosuid`, backed by a per-build dataset/volume (or
    size-bounded backing filesystem) whose storage quota is capped to `[limits].work_disk_mb`
    (holding `target/` and `out/`). FreeBSD `nullfs` itself has no mount-level `-o size`
    option, and `/build/work` is not an unbounded `tmpfs` because FreeBSD `rctl memoryuse`
    does not account for `tmpfs` pages.
- **Zero host secrets or services:** no `/atrium/sockets/arca`, no `SSH_AUTH_SOCK`, no
  platform/publisher/dev signing keys, no `/usr/home`, no `/var/db`, no `/etc/atrium`
  private state, no Fresco or Castellum sockets.
- **Resource controls (`rctl`, `kern.racct.enable=1`):**
  - `jail:<name>:memoryuse:sigkill=<max_ram_mb>M`
  - `jail:<name>:maxproc:deny=<max_procs>`
  - `jail:<name>:pcpu:deny=<pcpu>`
  - `jail:<name>:wallclock:sigkill=<timeout_secs>/process` (per-process hang cap; omitting
    `/process` would default to `/jail`, which sums elapsed wallclock across all concurrent
    processes and would kill parallel Cargo builds prematurely; the overall jail wall-clock
    deadline is enforced by the host supervisor watchdog)
- **Token validation rule (`AGENTS.md`):** the `FreeBsdJailPlan` renderer refuses any jail
  name, path, user, or layer token containing whitespace, `;`, `"`, `'`, `\`, `\n`, `\r`,
  NUL, `..`, or non-ASCII-graphic characters. It refuses rather than escaping.
- **Lifecycle:** the jail and its `/build/work` directory are destroyed unconditionally on
  success, failure, or timeout (unless `--keep-work` was explicitly passed for local
  debugging after extracting artifacts).

#### 4.2.2 Host / CI isolated builder (`HostIsolated`, M1)

For Linux, macOS, and FreeBSD host/CI cross-builds (where `jaild` is absent or running on a
developer workstation):

- Creates a fresh isolated workspace with fixed internal layout (`src/`, `vendor/`,
  `cargo_home/`, `target/`, `out/`).
- Invokes `cargo` directly via `std::process::Command::arg` (never `sh -c`) with
  `env_clear()`, setting **only** the allowlisted reproducible environment variables below.
- Strictly scrubs every ambient host variable — including `RUSTC_WRAPPER`,
  `CARGO_BUILD_RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, `LD_PRELOAD`, `LD_AUDIT`,
  `DYLD_INSERT_LIBRARIES`, `DYLD_LIBRARY_PATH`, `SSH_AUTH_SOCK`, `HTTP_PROXY`, `HTTPS_PROXY`,
  `ALL_PROXY`, `AWS_*`, `GITHUB_TOKEN`, and `ARCA_*`.
- Enforces `[limits].timeout_secs` with a supervisor watchdog that kills the build process
  group on expiry.

#### 4.2.3 Reproducible build contract (both backends)

To guarantee bit-for-bit identical binaries across hosts, directory names, path lengths, and
timestamps:

| Parameter | Value / Invariant |
|---|---|
| Canonical paths | Fixed `/build/src`, `/build/vendor`, `/build/work` inside jails; remapped equivalently in `HostIsolated`. |
| Cargo flags | `--offline --locked --profile <profile>` plus explicit `--bin <name>` and `--features` / `--no-default-features` from `[build]`. |
| `RUSTFLAGS` | Constructed exclusively by Fabrica (never from recipe or ambient env): `--remap-path-prefix=<src>=/src --remap-path-prefix=<vendor>=/vendor --remap-path-prefix=<cargo_home>=/cargo -C debuginfo=0 -C codegen-units=1` (plus `-C strip=symbols` when `[output].strip = true`). |
| `SOURCE_DATE_EPOCH` | Set to `[source].source_date_epoch` (or commit timestamp). |
| `CARGO_INCREMENTAL` | `0` (disables non-deterministic incremental compilation caches). |
| `CARGO_NET_OFFLINE` | `true` |
| `TZ` | `UTC` |
| `LC_ALL` | `C` |
| Binary stripping | When `[output].strip = true`, ELF outputs are stripped deterministically (`-C strip=symbols` and/or `llvm-strip --strip-all` / `strip` with zeroed timestamps) before packing. |
| File modes | Normalized in bundle staging (`0755` for declared executables, `0644` for regular data files, `0755` for directories); `content.index` omits mtimes and owners ([opifex.md](opifex.md) §4.2). |

### 4.3 Phase 3: Hostile-Output Audit & Pack (no keys)

After Phase 2 exits, Fabrica treats every file under `/build/work/out` as **untrusted
attacker-controlled output** (a compromised `build.rs` or proc-macro could plant symlinks,
setuid binaries, hard links, or oversized files).

1. **Filesystem & staging audit (`O_NOFOLLOW`):**
   - Copies only the explicitly declared `[build].bins` (mapped to `Manifest::entry()` —
     `[app].entry`, optionally overridden by `[bundle].entry` — and any `[[workers]].entry`
     in `atrium.toml`), `[build].manifest`, and declared `[output].assets`
     into a fresh bundle staging directory using `O_NOFOLLOW` and `symlink_metadata`.
   - Walks the entire staged bundle tree verifying:
     - zero symlinks escaping the bundle (and zero symlinks for executables, manifests, or
       assets);
     - zero hard links (`nlink > 1`);
     - zero setuid, setgid, or sticky bits (`mode & 0o7000 != 0`);
     - zero character/block devices, FIFOs, or sockets;
     - valid UTF-8 printable paths without `..`, control characters, or reserved `opifexd`
       markers;
     - cumulative file bytes `<= [limits].max_output_bytes`.
2. **Permissive license audit ([LICENSING-POLICY.md](../LICENSING-POLICY.md)):**
   - Parses `Cargo.lock` and the vendored crate `Cargo.toml` manifests (bounded reads via
     `read_regular_nofollow`) plus `[package].license`.
   - Evaluates SPDX expressions with exact boolean precedence matching
     `scripts/licence-audit.py`:
     - `A OR B` (and legacy `A/B`) passes if **at least one** branch passes;
     - `A AND B` passes **only if both** branches pass (so `MIT AND GPL-3.0` is **rejected**,
       whereas `MIT OR GPL-3.0` passes via its `MIT` alternative);
     - parenthesized expressions `(A OR B) AND C` are parsed recursively;
     - `A WITH Exception` is matched as an exact unit against allowlisted exception pairs.
   - **Permissive allowlist:** `MIT`, `MIT-0`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`,
     `BSD-2-Clause`, `BSD-3-Clause`, `0BSD`, `ISC`, `Zlib`, `CC0-1.0`, `Unlicense`, `BSL-1.0`,
     `Unicode-3.0`, `Unicode-DFS-2016` (plus documented permissive allowances in
     `scripts/licence-audit.py`: `bzip2-1.0.6`, `IJG`).
   - **Fail-closed:** any `GPL-*`, `LGPL-*`, `AGPL-*`, `SSPL-*`, `BUSL-*`, `CDDL-*`, `EPL-*`,
     unapproved case-by-case license (`MPL-2.0`), malformed SPDX expression, or missing
     `license` field fails the build when `--enforce-license` is enabled (mandatory for
     Atrium-published builds).
3. **Manifest validation & unsigned pack:**
   - Parses and validates the staged `atrium.toml` with `portcullis_toml::Manifest::from_str`
     and `portcullis_toml::validate`.
   - Refuses `dev.` ids in release builds (`portcullis_trust::is_dev`).
   - Invokes `opifex::app::pack(&bundle_dir, None)` — writes sorted deterministic
     `content.index`, updates `[bundle] content = "sha256:<digest>"`, removes any stray
     `atrium.toml.sig`, and **never** signs during build.
   - Reads the packed bundle with `opifex::sign::read(&bundle_dir)` and emits the canonical
     4-field `opifex sign --list` line:
     ```text
     <id> <version> sha256:<content_index_sha256> sha256:<atrium_toml_sha256>
     ```

### 4.4 Phase 4: Offline Signing and Identity-Safe Rebuild Install

Phase 4 has two distinct consumers of the exact same 4-field `(id, version, content,
manifest)` output:

#### 4.4.1 CI / Publisher offline signing ([opifex.md](opifex.md) §10.4)

1. Builder A runs `fabrica build` (or CI build 1) and emits `opifex sign --list` lines.
2. Independent Builder B (a second runner, different host path, or `fabrica repro-check`)
   rebuilds from the exact same pinned inputs and emits `list.txt`.
3. Only the small `atrium.toml` (+ optional `content.index`) files and `list.txt` travel to
   the offline signing host holding the platform hardware token (`portcullis-token`).
4. `opifex sign <dir>... --key platform.token --expect list.txt` verifies that **every**
   package matches on all four fields (`id`, `version`, `content`, `manifest`). If a single
   hash differs, **zero** manifests are signed.
5. The resulting `atrium.toml.sig` files return to the publisher to archive and submit to
   the catalog.

#### 4.4.2 On-device catalog rebuild (`opifex source <id>`, [opifex.md](opifex.md) §10.5)

When a user runs `opifex source <id>` (or clicks *Rebuild from source* on the Opifex install
sheet), Fabrica runs Phases 1–3 from the catalog release's verified `Release.source` and
evaluates the unsigned output against the published release's signed `atrium.toml` and
`content.index`:

| Condition | Verdict | Action & Identity Guarantee |
|---|---|---|
| `rebuilt.content == published.content` **AND** `rebuilt.manifest == published.manifest` | `RebuildVerdict::VerifiedMatch` | Attaches the published `atrium.toml.sig` to the locally built tree and installs via `opifexd` under the published `id` and publisher identity. The app retains its Arca secrets, Sigillum private RPs, and catalog updates, and the user has cryptographically proved the published binary came from the audited source. |
| `rebuilt.content != published.content` **OR** `rebuilt.manifest != published.manifest` (or the user modified source) | `RebuildVerdict::Diverged { content_differs, manifest_differs, file_diffs }` | **Strict identity downgrade.** Refuses to attach the published `atrium.toml.sig` and refuses to install under `org.atrium.*` or the publisher's namespace. Parses both `content.index` files to print an exact file-level diff (`added`, `removed`, `changed` paths, plus manifest diff notice). `prepare_dev_bundle` rewrites `[app].id` to a validated `dev.local.<id>` (stripping any `.sig`, re-validating with `portcullis_toml::validate`, and refreshing `content.index` and `[bundle] content` unsigned, since `opifex::app::pack` refuses `dev.` ids) so it may be installed **only** as a local dev bundle signed by the machine's dev key ([homes.md](homes.md)). It receives an amber dev frame, no restricted grants, and no access to the publisher's Arca items or Sigillum identity. |

Checking **both** `content` and `manifest` SHA-256 is mandatory: checking `content.index`
alone would allow a manifest-grafting discrepancy (identical binaries paired with different
capabilities, worker entries, or metadata) to inherit a publisher signature.

---

## 5. CLI surface

### 5.1 `fabrica` CLI (`portcullis/fabrica`)

| Command | Purpose |
|---|---|
| `fabrica check <recipe.toml> [--enforce-license] [--allow-file-url]` | Parse and strictly validate `recipe.toml`, bounds, paths, `[build].package`, `[[build.extra_crates]]`, `[build].configure` blocklists, `[output].libs`, SPDX syntax (and permissive allowlist with `--enforce-license`), and manifest reference (omitted for `"system"`, required otherwise) without running a build. |
| `fabrica check-set <set.toml> [--enforce-license] [--allow-file-url]` | Validate a declarative `RecipeSet` (`recipes/sets/*.toml`: `#[serde(deny_unknown_fields)]`, `<= 256 KiB`, `1..=128` unique safe relative recipe paths), validate every referenced `recipe.toml`, and refuse duplicate `[package].id` entries across the set. |
| `fabrica vendor <recipe.toml \| set.toml> --source-checkout <repo> --out <vendor-dir> [--archive <out.tar.gz>] [--allow-file-url]` | Explicit Phase 1 prep helper (separate from offline `build` / `build-set`): collects every Cargo `Cargo.toml` manifest (primary + `extra_crates`) from a single recipe or set, runs `cargo vendor --locked --sync ...` via `Command::arg`, verifies every third-party lockfile crate exists in `<vendor-dir>`, and optionally writes a deterministic `.tar.gz` via `O_EXCL \| O_NOFOLLOW` printing its SHA-256. |
| `fabrica build <recipe.toml> [--source-dir <dir> \| --source-archive <tar> \| --source-checkout <repo>] [--vendor-dir <dir> \| --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--manifest-dir <dir>] [--patch-dir <dir>] --out <dir> [--sysroot <dir>] [--target <triple \| host>] [--build-std] [--tessera-core-lib <dir>] [--cargo-target-cache <dir>] [--enforce-license] [--allow-file-url] [--keep-work] [--jail] [--jaild-socket <path>]` | Execute Phases 1–3 on verified local, clean monorepo checkout (`--source-checkout`, `HostIsolated`-only), or Phase 1 fetched (`--fetch-cmd`/`--fetch-dir`, hardened `git` + `opifex-fetch` streaming SHA-256) inputs under `HostIsolated` or `--jail` (`FreeBsdJailRunner` over `--jaild-socket`, default `/var/run/atrium/jaild.sock`), writing an unsigned `atrium.toml` (`app`) or `system.toml` (`system`) tree with deterministic `components.index` and `content.index` into `--out` and printing the 4-field `<id> <version> sha256:<content> sha256:<manifest>` line. `--source-checkout`, `--target host`, and host cross-build options are strictly refused under `--jail`. |
| `fabrica build-set <set.toml> --source-checkout <repo> [--vendor-dir <dir> \| --vendor-archive <tar>] --out <dir> [--stage-bin-dir <dir>] [--stage-lib-dir <dir>] [--sysroot <dir>] [--target <triple \| host>] [--build-std] [--tessera-core-lib <dir>] [--cargo-target-cache <dir>] [--only <id1,id2>] [--enforce-license] [--allow-file-url]` | Stage the clean monorepo checkout (skipping `.git`, `target`, `scratch`, `.cargo`, `freebsd-src`, and VM/archive files) and vendor tree ONCE, share a single `build_std_vendor` + `cargo_home` when `--cargo-target-cache` is set so `RUSTFLAGS` stays byte-identical across recipes, build every selected recipe offline (`--offline --locked`) into `<out>/<pkg-id>/`, optionally stage verified binaries into `<stage-bin-dir>/` (failing closed on collisions except identical `extra_crates` companions with verified byte-identical SHA-256) and declared libraries into `<stage-lib-dir>/` (`O_EXCL \| O_NOFOLLOW`, `0o644`), and write `<out>/build-manifest.list`. |
| `fabrica repro-check <recipe.toml> [--source-dir <dir> \| --source-archive <tar> \| --source-checkout <repo>] [--vendor-dir <dir> \| --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--manifest-dir <dir>] [--patch-dir <dir>] [--sysroot <dir>] [--target <triple \| host>] [--build-std] [--tessera-core-lib <dir>] [--enforce-license] [--allow-file-url]` | Run two independent builds in two differently named temporary directories (distinct path lengths) for Cargo, CMake, or Meson recipes and assert byte-identical `content` and `manifest` SHA-256 digests (strictly refuses `--cargo-target-cache`). Exits non-zero with file-level diffs on any divergence. |
| `fabrica provenance <recipe.toml> [--out <file>] [--enforce-license]` | Derive and emit canonical `opifex_catalog::SourceProvenance` TOML from a recipe (requiring a pinned `commit` and `https://` URLs; fails closed for `kind = "system"`; writes via `O_EXCL \| O_NOFOLLOW` when `--out` is set, otherwise stdout). Output feeds `opifex catalog add --source`. |
| `fabrica rebuild-release <release.toml> [--source-dir <dir>] [--vendor-dir <dir> \| --vendor-archive <tar>] [--fetch-cmd <bin>] [--fetch-dir <dir>] [--expected-index <file>] --out <dir> [--dev-tag <tag>] [--enforce-license] [--keep-work] [--jail] [--jaild-socket <path>]` | Read a serialized `opifex_catalog::Release` TOML (`O_NOFOLLOW <= 512 KiB`), synthesize the recipe strictly from the signed `Release` + `SourceProvenance` (staging `release.manifest` privately so source-tree `atrium.toml` is never trusted), fetch inputs via `--fetch-cmd`/`--fetch-dir` when `--source-dir` is omitted (or combine `--source-dir` with `--fetch-cmd`/`--fetch-dir` for vendor fetch), run Phases 1–3 (`HostIsolated` or `--jail`; strictly refuses `--source-checkout` and host cross-build options), and apply Phase 4: on `VerifiedMatch` copy hash-verified files into empty `--out` and attach verified `release.sig` (`O_EXCL \| O_NOFOLLOW`); on `Diverged` downgrade into unsigned `dev.<tag>.<id>` (default `--dev-tag local`) with file diffs. |
| `fabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>] [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>] [--user <name>] [--allow-file-url]` | Validate and render the FreeBSD `FreeBsdJailPlan` (`jail.conf` parameters, `nullfs` mounts, `rctl` rules, and `jaild` `sysfil_class = "develop"` metadata) without calling `jail_set(2)`. |

### 5.2 Opifex integration (`portcullis/opifex` & `opifex-sheet`)

`opifex` does not depend on `fabrica` in Cargo (preserving the DAG
`opifex-catalog <- opifex <- fabrica` so `opifexd` stays lean and free of build code).

| Command / Surface | Purpose |
|---|---|
| `opifex catalog add <cat> <pkg-dir> --arch <a> --archive <file> --url <https://...> [--source <provenance.toml>]` | Append a signed release to `<cat>`. When `--source` is supplied (at most once), reads it via `read_regular_nofollow` (`<= 8 KiB`), validates via `SourceProvenance::parse`, and records `Release.source` via `release_entry_with_source` (preserving `release_entry` when omitted). |
| `opifex source <id> (--source-dir <dir> \| --fetch-cmd <bin> \| --fetch-dir <dir>) --out <dir> [--state <dir>] [--arch <a>] [--version <ver>] [--vendor-dir <dir> \| --vendor-archive <tar>] [--dev-tag <tag>] [--enforce-license] [--keep-work] [--jail [--jaild-socket <path>]] [--fabrica <path>] [--install [--root <dir>] [--sysroot <dir>] [--dev-key <pem>]]` | Look up `<id>` in the local synced catalog (`<state>/catalog.toml` or `<state>/catalog/catalog.toml`; `--state` defaults to `OPIFEX_STATE` or `/var/db/atrium/opifex`; `--arch` defaults to host arch). Refuses symlinked/oversized (`> 32 MiB`) `catalog.toml`, yanked/revoked releases, `dev.` ids, releases lacking `source` (`"source not published"`), missing source input, `--vendor-dir` + `--vendor-archive`, and `--jaild-socket` without `--jail`. Validates `--fabrica`, `--fetch-cmd`, `--fetch-dir`, `--jaild-socket` (`<= 104` bytes, real Unix socket), `--root`, `--sysroot`, and `--dev-key` (`mode & 0o027 == 0`) strictly without `$PATH` lookup (rejecting symlinks, world-writable/setuid binaries, sticky immediate parents, and non-root/group-writable ancestors when `euid == 0`). Serializes `Release` (`<= 512 KiB`) into a `/dev/urandom`-named `0700` temp dir (`0600` `O_EXCL \| O_NOFOLLOW`, RAII-cleaned) and delegates via `Command::arg` to `fabrica rebuild-release`. With `--install`: inspects `--out/atrium.toml` (`read_regular_nofollow`) and optional `.sig`; `VerifiedMatch` installs through publisher-verified staging (`catalog_key: Some`, `allow_unsigned: false`, `require_content: true`) preserving publisher identity; `Diverged` (`dev.<tag>.<id>`) refuses any pre-existing `.sig`, never installs under publisher identity, leaves the unsigned `dev.` bundle in `--out` unless `--dev-key` is supplied, and with `--dev-key` blocks reuse of any catalog/root/platform/publisher key and restricted/system capabilities before dev-signing and committing solely under `<root>/apps/dev.<tag>.<id>`. |
| `opifex describe <id>` / `opifex-sheet` | `opifex::proto::Described.source_summary` is populated by `opifexd`'s `Daemon::describe` from validated `Release.source` (`"Source: <host>/<path>@<short-12> (<build_kind>)"`, bounded `<= 96` printable ASCII bytes) or `None`. Both `opifex describe` and `opifex-sheet` sanitize on read (stripping ANSI CSI/OSC, control, and non-ASCII/bidi chars) and render the quiet provenance line (`Tone::Quiet` / `text_secondary`) or `"Source: not published"` when absent. When `adding.is_none() && !app.local && !runtime_only() && app.kind == "app" && sanitized source_summary.is_some()`, `opifex-sheet` renders the 3-row layout (`ROWS_WITH_REBUILD`: `[Install, RebuildFromSource, NotNow]`; exact 2-row `[Install, NotNow]` preserved otherwise, including for `kind = "font"`): strictly `<= 1` `accent_fill` CTA (`Install` only), secondary `Rebuild from source` row with `phosphor::HAMMER`, default focus on `NotNow`, requiring a counted Fresco `PROMPT` press token (`Do::Spend { token }`) over the full 3-row `window_guard` and respecting multi-page runtime consent. `opifex-sheetd` forwards `Outcome::RebuildFromSource` to `opifexd` as `Request::RebuildSourceApproved` (never executing `fabrica` in `_opifexsheet`), fails closed on catalog/local sheets, and layers read timeouts strictly (`opifex-sheet::INSTALL_TIMEOUT = 2000 s` > `Describe 10 s + SHEET_FOR 110 s + opifex-sheetd REBUILD_OP_TIMEOUT 1860 s = 1980 s` > `opifexd` default `1800 s`) so `opifexd` timeout diagnostics propagate cleanly. |
| `opifexd` `Request::RebuildSourceApproved { id, manifest_sha256, for_uid }` | Wire op `"rebuild_source_approved"` (1800 s client timeout in `proto::ask`). Accepted strictly from `uid == 0` or `Some(uid) == self.sheet_uid`. Production `opifexd` parses `SourceRebuildConfig` fail-closed at startup from `OPIFEX_FABRICA` (explicit absolute `fabrica` path), `OPIFEX_FABRICA_JAILD_SOCKET` (explicit absolute `<= 104`-byte printable-ASCII socket path), `OPIFEX_FABRICA_FETCH_CMD` (explicit absolute `opifex-fetch` path), `OPIFEX_FABRICA_FETCH_DIR` (explicit absolute offline mirror dir), and `OPIFEX_FABRICA_TIMEOUT` (`1..=7200` s, default `1800` s), while hard-pinning `use_jail: None` (always inheriting `Daemon::sandbox = true`), `enforce_license: true`, and `source_dir = vendor_dir = vendor_archive = None` (disallowing local source/vendor overrides or unjailed/unlicensed builds). Runs in three lock-safe phases so concurrent read-only `opifexd` queries never stall during long builds: (1) under `self.lock`, runs `preflight_source_rebuild` (validating non-`dev.` app id, 64-lowercase-hex `manifest_sha256` bound to `shared_runtime::app_approval(&r.manifest, &plan, old.as_ref())`, non-revoked `"app"` release with validated `r.source`, `same_publisher`, and catalog manifest + signature) and serializes `release.toml` (`<= 512 KiB`); (2) unlocked, validates `fabrica` and `opifex-fetch` without `$PATH` lookup (rejecting symlinks, non-regular/non-exec, world-writable, setuid/setgid, sticky immediate parents, and non-root/group-writable binaries or ancestors when `euid == 0`; defaulting `opifex-fetch` to `/usr/local/bin/opifex-fetch`), verifies private `0700` `state/rebuild/` (`ensure_private_rebuild_base`), writes `release.toml` via `0600 O_EXCL \| O_NOFOLLOW` in a `/dev/urandom`-named `0700` dir + fresh `0700` `out/` with RAII cleanup, and spawns `fabrica rebuild-release` via `Command::arg` + `env_clear()` + `setpgid(0, 0)` with non-blocking `poll(2)` bounded 64 KiB stdout/stderr drain and hard timeout (`1s..=7200s`, default `1800s`, killing `-pgid` and dropping pipes so detached grandchildren cannot stall exit); (3) re-acquires `self.lock`, re-runs `preflight_source_rebuild` against the initial release (failing closed on concurrent catalog change), and commits through shared `commit_verified_catalog_app` ONLY on exact `VerifiedMatch` (matching `[app].id`, exact manifest bytes, valid catalog-key signature, and `content.index` matching `[bundle].content`), refusing `Diverged` (`dev.*`) or tampered outputs without touching installed apps. |

### 5.3 Declarative `RecipeSet` manifests (`recipes/sets/*.toml`)

A `RecipeSet` (`portcullis/fabrica/src/fleet.rs`) groups validated first-party recipes for
batch checking, vendoring, and fleet builds (`#[serde(deny_unknown_fields)]`, `<= 256 KiB`,
`1..=128` safe relative paths, unique `[package].id` across the set):

```toml
[set]
name = "bootstrap-userspace"
description = "Atrium bootstrap userspace set matching scripts/bootstrap-atrium.sh ph_userspace()"
recipes = [
  "recipes/org.atrium.system.portcullisd/recipe.toml",
  # ...
]
```

First-party sets checked into `recipes/sets/` (11 sets):
- `recipes/sets/bootstrap-userspace.toml` (13 recipes, 26 unique binaries, 0 filename collisions)
- `recipes/sets/live-installer.toml` (9 recipes, 18 unique binaries covering all 13 live-installer binaries)
- `recipes/sets/portcullis-stack.toml` (7 recipes, 15 unique binaries matching `scripts/deploy-portcullis.sh`)
- `recipes/sets/runtime-clients.toml` (6 recipes, 14 unique binaries matching `scripts/opifex-runtime-clients.sh`)
- `recipes/sets/runtime-host-tools.toml` (2 recipes, 6 unique binaries built natively via `--target host`)
- `recipes/sets/prelum-r7.toml` (11 recipes, 28 unique binaries with deduped `officina-convert`)
- `recipes/sets/c-sdk.toml` (1 recipe: `libatrium.so` with `SONAME=libatrium.so.0` + `libatrium.a`)
- `recipes/sets/hospes.toml` (2 recipes, 4 binaries: 3 static `#![no_std]` Hospes hosts + `hospes-install`)
- `recipes/sets/system-services.toml` (61 `kind = "system"` recipes, 129 unique binaries, 2 `.so`, 1 `.a`, 0 collisions)
- `recipes/sets/desktop-apps.toml` (20 `kind = "app"` recipes, 26 unique binaries)
- `recipes/sets/all.toml` (81 first-party `org.atrium.*` recipes = `system-services.toml` ∪ `desktop-apps.toml`, 155 unique binaries, 2 `.so`, 1 `.a`)

### 5.4 Host cross-builds, `kind = "system"` packaging, and production build-script cutover

- **`kind = "system"` packaging (`atrium-system-pkg/1`):** System daemons, C-ABI libraries
  (`lib = true`), static `#![no_std]` Hospes hosts (`no_std_static = true`), and base tools
  run under `audit_and_pack_system_in_tree_with_options` using the exact same hostile-output
  (`O_NOFOLLOW`, zero symlinks/hardlinks/setuid/devices/FIFOs, `max_output_bytes`), hardened
  pure-Rust ELF64 LE auditing (`>= 1` non-overlapping `PT_LOAD`, `DT_STRSZ`-bounded dynamic
  string lookup, refusal of duplicate `PT_DYNAMIC`/`PT_GNU_STACK`/`DT_STRTAB`/`DT_STRSZ`/`DT_SONAME`/`DT_RUNPATH`
  and `DT_RPATH`/`DT_AUXILIARY`/`DT_FILTER`/`DT_AUDIT`/`DT_DEPAUDIT`/`SHN_XINDEX`; `ET_DYN` PIE
  for standard binaries; `ET_DYN` + `DT_SONAME` + `!PT_INTERP` + allowlisted `DT_NEEDED` for
  `.so` libs; static `0` `DT_NEEDED` + NX `PT_GNU_STACK` for `no_std_static`; full bounded
  POSIX/GNU/BSD `ar` parser to exact EOF + `ET_REL` target-arch verification for
  `output.static_libs`, rejecting base-system static archives), and multi-crate SPDX permissive
  checks as desktop apps, refuse any stray `atrium.toml`/`.sig` or undeclared regular files,
  and commit deterministic `bin/*`, `lib/*`, `components.index`, `content.index`, and
  `system.toml` (`schema = "atrium-system-pkg/1"`, `[system]` `id`, `version`, `arch`,
  `content`, `bins`, optional `libs`/`static_libs`) via the `O_DIRECTORY | O_NOFOLLOW`-pinned
  TOCTOU-rechecked rollback-protected `commit_staged_bundle`.
- **Host cross-build options (`HostCrossConfig`, strictly `HostIsolated`-only):**
  `--sysroot <dir>` (validated real directory with `lib/`, `usr/lib/`, and FreeBSD CRT
  objects `Scrt1.o`, `crti.o`, `crtbeginS.o`, `crtendS.o`, `crtn.o`; omitted for `no_std_static`
  Hospes builds which require no FreeBSD sysroot), allowlisted `--target`
  (`x86_64-unknown-freebsd` \| `aarch64-unknown-freebsd` \| `host`), `--build-std`
  (auto-enabled for Tier 3 `aarch64-unknown-freebsd`, `no_std_static = true`, or when prebuilt
  `rust-std` is absent while `rust-src` is present, merging `rust-src`'s std vendor crates
  privately **after** verifying every recipe lockfile crate already lives in `staged.vendor_dir`),
  automatic clean cross C/C++ env (`CC_`, `CXX_`, `AR_`, `CFLAGS_`, `CXXFLAGS_` with `-g0` and
  `-ffile-prefix-map`/`-fdebug-prefix-map`/`-fmacro-prefix-map`, `ZERO_AR_DATE=1`) for crates
  with C build scripts (`ring`, `zstd-sys`, `cc`), `--tessera-core-lib <dir>` (strictly passes
  `TESSERA_CORE_LIB` only after validating `libtessera_core.a`), and `--cargo-target-cache <dir>`
  (developer/bootstrap cache reuse; strictly refused under `--jail`, `repro-check`, and
  `rebuild-release`). `--target host` (strictly refused under `--jail`, `rebuild-release`,
  `--sysroot`, `--build-std`, and `no_std_static`) builds host-native tools offline under
  `--locked --enforce-license`.
- **Production build-script cutover (`scripts/lib/fabrica-build.sh`):** All production Atrium
  userspace build, deploy, and staging scripts (`bootstrap-atrium.sh`, `build-live-installer.sh`,
  `deploy-portcullis.sh`, `tessera-tools-cross.sh`, `opifex-runtime-clients.sh`,
  `prelum-r7-build.sh`, `install-c-sdk.sh`, `hospes-build.sh` using `sysroot="none"` for
  sysroot-less `#![no_std]` FreeBSD targets, `opifex-cjk-fonts.sh`) drive builds through
  `fabrica vendor` + `fabrica build-set --enforce-license` against the 11 declarative sets
  under `recipes/sets/`.

---

## 6. Phased milestones and verification gates

### M1 — Provenance schema & reproducible host/CI Cargo builder

- **Scope:**
  - `opifex_catalog::source::SourceProvenance` + optional `Release.source` in
    `portcullis/opifex-catalog`, enforced fail-closed in `Entry::parse`, `check_release`,
    `Log::append`, and client sync, preserving 100% backward compatibility for existing
    `source: None` entries.
  - `portcullis/fabrica` crate (`recipe.rs`, `fetch.rs`, `build.rs`, `audit.rs`,
    `rebuild.rs`, `main.rs`) implementing `recipe.toml` parsing/validation, Phase 1 verified
    staging & offline `.cargo/config.toml` generation, Phase 2 `HostIsolated` Cargo builder
    and `FreeBsdJailPlan` generator, Phase 3 hostile-output & SPDX license auditor +
    unsigned `opifex pack`, and Phase 4 `RebuildVerdict` (`VerifiedMatch` / `Diverged` +
    `prepare_dev_bundle`).
- **Verification gates (host `cargo test` + `licence-audit.py`):**
  1. `cargo test -p opifex-catalog`: valid `SourceProvenance` Merkle log round-trip, backward
     compat without `source`, and negative tests for `http://`/`file://`, credentialed URLs,
     uppercase/short hashes, empty/`>8`/duplicate toolchains, `..`/absolute `subdir`,
     unpaired `vendor_url`/`vendor_sha256`, unknown `build_kind`, unknown TOML fields.
  2. `cargo test -p fabrica`:
     - end-to-end two-directory reproducibility test on a real Rust fixture crate proving
       identical `content` AND `manifest` SHA-256 accepted by `opifex::sign::sign(..., Some(&expected))`;
     - `Cargo.lock` tamper refused **before** `cargo` executes;
     - hostile `build.rs` probing ambient secret env vars (`ARCA_TOKEN`, `AWS_SECRET_ACCESS_KEY`,
       `SSH_AUTH_SOCK`, `RUSTC_WRAPPER`) observes them absent;
     - transitive `GPL-3.0` and compound `MIT AND GPL-3.0` crates fail license audit closed,
       while `MIT OR GPL-3.0` passes;
     - planted symlink / setuid file in build output fails Phase 3 audit closed;
     - 1-byte source edit returns `Diverged` with exact file path diff and rewrites id to
       `dev.local.<id>` with `.sig` stripped;
     - `FreeBsdJailPlan` refuses injection characters (`;`, `"`, `\n`, `..`) and emits
       `vnet = new` with no `ip4`/`ip6`.
  3. `python3 scripts/licence-audit.py portcullis/fabrica` passes with zero failures.

### M2 — On-device FreeBSD jailed rebuild (`opifex source <id>`)

- **Scope:**
  - Add a generic build-jail profile to `etc/jaild.policy.toml` (`vnet = new`,
    `syscalls = "develop"`, `devfs_ruleset = 22`, `_fabrica` UID range, `rctl` limits,
    `ro_subtrees` for verified source/vendor/toolchain layers, bounded `/build/work`). No
    per-app code in `portcullisd`.
  - Wire Phase 1 network fetches (`git` / vendor tarballs) through jailed `opifex-fetch` /
    Nuntius (`net-fetch` scoped to `Release.source.url` and `vendor_url` hosts).
  - Implement `opifex source <id>` and the `opifex-sheet` *Rebuild from source* action
    bridging `Release.source` -> `fabrica` -> `VerifiedMatch` / `Diverged` install.
  - Enable required `Release.source` and two-build `--expect` reproducibility checks in the
    Atrium catalog CI pipeline (`portcullis/opifex/catalog-repo/`).
- **Verification gate (FreeBSD VM `scripts/vm-fabrica-m2-check.sh` — passed 36/36 on live FreeBSD 15.2-STABLE `amd64`, §8.1):**
  - Rebuild a signed Atrium app inside a real, non-dry-run `atrium-jaild serve` build
    jail on FreeBSD:
    - `VerifiedMatch` installs with the published signature and preserves publisher identity;
    - hostile probes inside the live jail verify `uid/euid/gid/egid = 65058` (`_fabrica`),
      `EROFS` + `EACCES` (`noexec`) on `/build/src`, `ENOENT` on host secret/device paths,
      empty `vnet = new` (zero non-loopback NICs, `ENETUNREACH` on TCP/UDP, `EPERM` on raw
      ICMP), and live `rctl` bounds killing an OOM probe (`SIGKILL`, status 137 via
      `pdwait(2)`) plus wall-clock `Reap(Kill)`;
    - a modified source rebuild triggers `Diverged`, refuses publisher install, and
      installs only as `dev.local.<id>` signed by the dev key;
    - zero lingering build jails, mounts, `rctl` rules, or `/var/db/atrium/fabrica` dirs
      remain after completion.

### M3 — C/C++ backends (CMake / Meson) and community recipe repository

- **Scope:**
  - Implement `"cmake"` and `"meson"` in `[build].kind` using the signed `c-dev` toolchain
    layer (`cmake`, `meson`, `ninja`, `clang`/`lld`, `pkgconf`).
  - Add strictly typed allowlisted configure options (`BTreeMap<String, String>` with safe
    token validation — still no shell strings or arbitrary compiler flags).
  - Enforce C/C++ reproducibility flags inside Fabrica: `-ffile-prefix-map=<src>=/src`,
    `-fdebug-prefix-map=<src>=/src`, `-fmacro-prefix-map=<src>=/src`, deterministic archive
    (`ar -D`) and linker (`-Wl,--build-id=none` or deterministic hash) settings, and
    `SOURCE_DATE_EPOCH`.
  - Audit private shared libraries shipped under bundle `lib/` or `usr/lib/` (base system
    libraries continue to come from the host base per [opifex.md](opifex.md) §7.5).
  - Emit `components.index` ([opifex.md](opifex.md) §11.1, §14.12) from verified lockfiles
    and recipe inputs for both Rust and C/C++ builds.
  - Seed the first-party starter catalog under `recipes/` (`recipes/README.md`,
    `recipes/org.atrium.*`, `recipes/examples/hello-cmake/`), freeze the v1 `recipe.toml`
    schema, and split third-party community recipes into `atrium-os/fabrica-recipes` once
    third-party submissions begin (keeping `portcullis/fabrica` and first-party
    `recipes/org.atrium.*` in `atrium-os/atrium`).
- **Verification gate:** two-directory `fabrica repro-check` passes for both CMake
  (including `recipes/examples/hello-cmake/recipe.toml`) and Meson fixtures, producing
  byte-identical `content` and `manifest` hashes; every checked-in recipe passes
  `fabrica check --enforce-license` and `fabrica jail-plan`.

---

## 7. Threat model

Fabrica assumes that upstream repositories, source/vendor tarballs, lockfiles, `build.rs` /
proc-macros, build servers, and third-party catalog entries may all be malicious.

| # | Threat / Attack Vector | Trust Boundary | Mitigation in Fabrica |
|---|---|---|---|
| 1 | **Zip-slip, symlink/hardlink escape, or decompression bomb** in upstream source or vendor tarball | Phase 1 (Fetch & Verify) | SHA-256 verified **before** extraction; safe extractor rejects leading `/`, `\`, `..`, escaping symlinks, hard links, setuid/setgid/sticky, devices/FIFOs, and enforces cumulative file-count and decompressed-byte caps. |
| 2 | **Git hook / submodule RCE** during source checkout | Phase 1 (Fetch & Verify) | `git` runs with `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.symlinks=false`, `protocol.file.allow=never` (network mode), `--` terminators, and zero execution of upstream code. |
| 3 | **Tampered `Cargo.lock` or crates.io yank / crate substitution** | Phase 1 -> Phase 2 | `Cargo.lock` SHA-256 checked via `read_regular_nofollow` **before** launching `cargo`; pinned `vendor_url` + `vendor_sha256` tarball replaces `crates-io` via generated `.cargo/config.toml`; Cargo runs `--offline --locked`. |
| 4 | **Hostile `build.rs` / proc-macro exfiltrating data or fetching payloads** | Phase 2 (Hermetic Build) | On FreeBSD: empty `vnet = new` with zero interfaces and no `ip4`/`ip6` (`allow.raw_sockets = false`). Everywhere: `CARGO_NET_OFFLINE=true` and vendored `.cargo/config.toml`. |
| 5 | **Hostile `build.rs` / proc-macro stealing secrets or hijacking rustc** | Phase 2 (Hermetic Build) | Disposable jail mounts zero Arca sockets, zero `SSH_AUTH_SOCK`, zero signing keys, zero `/usr/home`. `HostIsolated` uses `env_clear()` with an explicit allowlist, scrubbing `RUSTC_WRAPPER`, `CARGO_BUILD_RUSTC_WRAPPER`, `LD_PRELOAD`, `DYLD_*`, `ARCA_*`, `AWS_*`, and proxy vars. |
| 6 | **Build DoS: fork bomb, RAM/tmpfs OOM, disk exhaustion, infinite hang** | Phase 2 (Hermetic Build) | FreeBSD `rctl` rules (`memoryuse:sigkill`, `maxproc:deny`, `pcpu:deny`, per-process `wallclock:sigkill=<timeout_secs>/process`), backing dataset/volume quota capped at `work_disk_mb` for `/build/work` (avoiding `tmpfs` bypassing `memoryuse` since `nullfs` has no mount-level size option), and host supervisor watchdog enforcing the overall jail `timeout_secs` (`<= 7200`). |
| 7 | **Hostile build output planting setuid binaries, escaping symlinks, hard links, or bombs** | Phase 3 (Hostile-Output Audit) | Stage copier uses `O_NOFOLLOW` and `symlink_metadata`, copies only declared bins/manifest/assets, rejects escaping symlinks, hard links, `0o7000` bits, devices/FIFOs, reserved markers, and enforces `max_output_bytes`. |
| 8 | **Compromised build server or Trojaned published binary** | Phase 4 (Offline Sign & `opifex source`) | Two independent builds must agree on both `content` and `manifest` via `opifex sign --expect` before offline hardware-token signing; any user can independently verify published binaries via `opifex source <id>`. |
| 9 | **Manifest-grafting attack** (matching binary `content.index` paired with altered capabilities in `atrium.toml`) | Phase 4 (Rebuild Gate & Offline Sign) | Both `opifex sign --expect` and `RebuildVerdict::VerifiedMatch` require exact SHA-256 equality on **both** `content.index` AND `atrium.toml`; a manifest-only diff triggers `Diverged`. |
| 10 | **Identity spoofing on diverged or modified rebuild** | Phase 4 (Rebuild Gate) | Any hash mismatch strips `atrium.toml.sig`, forbids `org.atrium.*` or publisher namespaces, rewrites `[app].id` to `dev.local.<id>`, and re-packs unsigned for local dev key only (never inheriting Arca secrets or Sigillum private RPs). |
| 11 | **License laundering** (transitive GPL/AGPL/SSPL/CDDL crate or compound `MIT AND GPL-3.0`) | Phase 3 (License Audit) | Full SPDX boolean parser (`AND` requires both sides allowed; `OR` requires at least one side allowed) checks `[package].license` and every crate in `Cargo.lock`/vendor; fails closed on copyleft, unapproved, malformed, or missing licenses under `--enforce-license`. |
| 12 | **CLI flag, TOML, or `jail.conf` / `rctl` injection** | Recipe / Provenance / Jail Plan | `#[serde(deny_unknown_fields)]`, bounded reads (`<= 256 KiB`), zero `sh -c`, `Command::arg` with `--` separators, tokens starting with `-` refused, and token-validated jail/rctl rendering that refuses forbidden characters rather than escaping. |
| 13 | **Signing key exposure on build machine** | Phase 2 -> Phase 4 | Build phases never possess any signing key (`opifex::app::pack(..., None)`). Platform keys remain offline on PKCS#11 hardware tokens (`portcullis-token`), seeing only manifests and `--expect` hashes. |
| 14 | **Poisoned `Release.source` in a catalog log** (SSRF, credentialed URL, `http://`, path traversal, unpaired vendor) | Catalog Publish & Client Sync | `SourceProvenance::validate` runs fail-closed in `Entry::parse`, `check_release`, `Log::append`, and client sync, rejecting invalid URLs, credentials, non-hex digests, invalid layer refs, `..` subdirs, and unpaired `vendor_url`/`vendor_sha256`. |

---

## 8. As-built status (2026-12-06)

### 8.1 Completed (M1 + M2 + M3)

- **M1 — Provenance schema & core orchestrator (`opifex-catalog`, `portcullis/fabrica/`):**
  - `opifex-catalog` (`src/source.rs`, `lib.rs`, `tests.rs`): `SourceProvenance`
    (`#[serde(deny_unknown_fields)]`, `parse <= 8 KiB`, `validate`, `canonical_toml`,
    `digest_hex`) and optional `Release.source` (backward-compatible `source: None`,
    `release_entry_with_source`, fail-closed validation in `Entry::parse`, `check_release`,
    `Log::append`, `Log::replay`, `Client::update`, `Client::local`).
  - `portcullis/fabrica` (`recipe.rs`, `fetch.rs`, `build.rs`, `audit.rs`, `rebuild.rs`,
    `main.rs`; zero new third-party dependencies — only in-tree `atrium-fdpass` and
    workspace-existing `serde_json`): strict `recipe.toml` validation, single-fd
    `open_nofollow` SHA-256-before-extract USTAR/PAX tar extractor (refusing symlinks, hard
    links, `0o7000`, devices/FIFOs, upstream `.cargo/`), `HostIsolated` Cargo builder with
    `env_clear()` + ancestor `.cargo/` checks + `process_group(0)` timeout, `FreeBsdJailPlan`
    renderer, hostile-output & SPDX license audit, and Phase 4 dual `content`+`manifest`
    `VerifiedMatch` vs `Diverged` `dev.<tag>.<id>` downgrade.
- **M2A — `jaild` build-jail policy & catalog CI provenance enforcement (`etc/jaild.policy.toml`,
  `portcullis/jaild-policy/`, `portcullis/jaild/`, `portcullis/opifex/catalog-repo/`):**
  - Reserved UID/GID **`65058`** (`_fabrica`) in `etc/jaild.policy.toml`
    (`[uid].allowed_system_uids`, `[gid].allowed_system_gids`) and added a generic
    `[build_jails]` stanza (`name_prefix = "system-fabrica-"`, `root_dir =
    "/var/db/atrium/fabrica"`, `uid = 65058`, `gid = 65058`, `devfs_ruleset = 22`,
    `syscall_profile = "develop"`, `ro_layer_root = "/var/lib/atrium/layers"`, minimal base
    RO paths, `exec_prefixes`, allowlisted reproducible build env keys, `max_memoryuse_mb =
    65536`, `max_pcpu = 1600`, `max_procs = 256`, `wallclock_secs = 1800`; kept
    `/var/db/atrium/fabrica` out of global `[mount_sources]`).
  - `jaild-policy` (`BuildJailPolicy`, `Policy::claims_build_jail`, `validate_policy`,
    `validate_request`, `BuildJailRctl::rctl_rules` emitting all 4 rules) and `jaild`
    (`validator.rs`, `server.rs`): fail-closed build-jail validation (zero per-app code in
    `portcullisd`), synchronous parent-side `nullfs` mounting before `pdfork` with rollback
    on error, forced `nosuid`, forced empty `vnet = new` + `allow.raw_sockets = 0` /
    `allow.mount = 0` / `enforce_statfs = 2`, duplicate build-jail name refusal, rejection of
    runtime `AttachMount`/`DetachMount`/`ExecInJail`/`SetRctl` on build jails, reverse-order
    unmount with `EBUSY` retry on `RemoveJail`, and startup orphan-mount crash reconciliation.
  - `portcullis/opifex/catalog-repo/publish.sh` & `README.md`: supports checked-in sibling
    `<req-base>.source.toml` and remote `source` + `source_sha256` (`curl --proto '=https'
    --proto-redir '=https' --max-filesize 8192` + SHA-256 verification) via `opifex catalog
    add --source`, default fail-closed `REQUIRE_SOURCE=1` (explicit `0|1` only), NUL-byte and
    dot-segment/host validation, and optional `EXPECT_LIST` 4-field `opifex sign --list`
    two-build agreement enforcement.
- **M2B — Phase 1 networked fetch & FreeBSD `jaild` execution runner (`portcullis/fabrica/`):**
  - `fetch.rs`: `fetch_git_commit` runs hardened `git` via `Command::arg` + `env_clear()` +
    timeout with fail-closed `protocol.allow=never` + `protocol.https.allow=always`
    (`protocol.file.allow=always` only under explicit local-test opt-in),
    `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `core.symlinks=false`,
    `submodule.recurse=false`, `http.followRedirects=initial`, `http.sslVerify=true`,
    `credential.helper=`, `transfer.fsckObjects=true`, `--template=`, separate `--git-dir`,
    exact 40-hex `HEAD^{commit}` check, strict `git ls-tree -r -z` (`100644`/`100755` only),
    and `copy_dir_nofollow`. `fetch_via_opifex_fetch` speaks `opifex::fetch::{Ask, Got}` over
    stdin/stdout (works with both jailed `opifex-fetch` and `opifex-fetch --dir <mirror>`),
    streams bounded downloads into `0600` `O_EXCL | O_NOFOLLOW` temp files with `poll(2)`
    deadlines, and verifies SHA-256 on the same fd before tar extraction.
  - `jail_runner.rs`: `FreeBsdJailRunner` implementing `SandboxBackend` over `jaild`'s
    length-prefixed JSON wire protocol (`MAX_FRAME_BYTES = 64 KiB`) + `atrium-fdpass`
    `SCM_RIGHTS` stdio pipes and required `procdesc_attached: true` (`pdwait(2)` bounded wait
    on FreeBSD), shared single `overall_deadline` across multi-step builds, RAII `JailGuard`
    always sending `RemoveJail` (skipping host `remove_dir_all` if `RemoveJail` fails so live
    mounts are never traversed) and honoring `--keep-work`, plus hardened
    `validate_exec_binary` / `validate_fetch_dir` / `validate_jaild_socket_path`.
  - Wired `--fetch-cmd`, `--fetch-dir`, `--keep-work`, `--jail`, and `--jaild-socket` on
    `fabrica build` / `repro-check` / `rebuild-release`.
- **M2C — `opifex source` M2 flags, `--install` handoff & interactive *Rebuild from source*
  (`portcullis/opifex/`, `opifex-sheet/`):**
  - `portcullis/opifex/src/main.rs`: extended `opifex source <id>` with optional
    `--source-dir` when `--fetch-cmd`/`--fetch-dir` is given, `--vendor-archive`,
    `--keep-work`, `--jail`, `--jaild-socket`, and `--install [--root <dir>] [--sysroot
    <dir>] [--dev-key <pem>]`. Enforces explicit-path-only binary/key/socket/root validation
    (refusing `$PATH`, symlinks, world-writable/setuid, sticky immediate parents, and non-root
    or non-sticky group-writable ancestors at every depth when `euid == 0`). On `--install`,
    `VerifiedMatch` verifies against the catalog's resolved signer key (`allow_unsigned:
    false`, `require_content: true`) preserving publisher identity; `Diverged` refuses any
    pre-existing `.sig`, never installs under publisher identity, leaves unsigned `dev.`
    bundles in `--out` without `--dev-key`, and with `--dev-key` blocks reuse of any key from
    pinned `root.toml` or `local.publishers`, blocks restricted/system capabilities, checks
    staged entry is a regular non-symlink file, and commits `dev.<tag>.<id>` cleanly before
    writing `--out/atrium.toml.sig` via `O_EXCL | O_NOFOLLOW`.
  - `portcullis/opifex/src/{proto.rs,daemon.rs}` & `opifex-sheet/src/{lib.rs,sheet.rs,view.rs,bin/opifex-sheetd.rs}`:
    added `Described.source_summary: Option<String>` populated by `Daemon::describe` via
    `format_source_provenance` (`<= 96` printable ASCII bytes) and re-sanitized on read
    (stripping ANSI CSI/OSC, control, and non-ASCII/bidi chars); wired interactive *Rebuild
    from source* via `Outcome::RebuildFromSource`, `Row::RebuildFromSource`,
    `ROWS_WITH_REBUILD` (`[Install, RebuildFromSource, NotNow]`, shown only on non-local,
    non-runtime-only `"app"` catalog installs with sanitized `source_summary`), row-count-aware
    `view::{size_for,rows_for,guard_for,hit_for}` (preserving the 2-row contract otherwise),
    secondary button styling with `phosphor::HAMMER` (keeping strictly `<= 1` `accent_fill`
    CTA on `Install`), default focus on `NotNow`, mandatory Fresco `PROMPT` press token
    (`Do::Spend { token }` over full 3-row `window_guard`), 2000 s `opifex-sheet::INSTALL_TIMEOUT`
    read timeout, and `opifex-sheetd` forwarding to `opifexd`'s
    `Request::RebuildSourceApproved { id, manifest_sha256, for_uid }`
    (`SourceRebuildConfig`, `Daemon::handle_with_rebuild` / `handle_with_backends` /
    `rebuild_source_approved`, shared `commit_verified_catalog_app`, strict `uid == 0 ||
    sheet_uid` gate, 3-phase lock-safe execution releasing `self.lock` across `fabrica` and
    re-verifying `preflight_source_rebuild` on commit, `app_approval` hash binding, private
    `0700` `state/rebuild` checks, hardened no-`$PATH` `fabrica`/`opifex-fetch` resolution
    with `0600 O_EXCL | O_NOFOLLOW` temp `release.toml` + RAII cleanup + `O_NONBLOCK`
    `poll(2)` 64 KiB bounded stdio drain + pgroup timeout, and `VerifiedMatch`-only commit
    refusing `Diverged` outputs). `portcullis/opifex/src/bin/opifexd.rs` wires
    `OPIFEX_FABRICA`, `OPIFEX_FABRICA_JAILD_SOCKET`, `OPIFEX_FABRICA_FETCH_CMD`,
    `OPIFEX_FABRICA_FETCH_DIR`, and `OPIFEX_FABRICA_TIMEOUT` (`1..=7200`, default `1800`)
    fail-closed while locking `use_jail: None` (`sandbox = true`), `enforce_license: true`,
    and `source_dir = vendor_dir = vendor_archive = None`; `opifex-sheetd` layers
    `REBUILD_OP_TIMEOUT = 1860 s` strictly between `opifexd` (`1800 s`) and
    `opifex-sheet::INSTALL_TIMEOUT` (`2000 s` > `10 s + 110 s + 1860 s`). Optional `archive_sha256` (64 lowercase hex when
    set, omitted from `canonical_toml()` when empty) on
    `opifex_catalog::source::SourceProvenance` and `Recipe::{to_source_provenance,from_release}`
    lets `opifexd` -> `fabrica rebuild-release` fetch verified source tarballs via jailed
    `opifex-fetch` / Nuntius without requiring host `git`. Zero changes to
    `opifex-sheet/Cargo.toml` or `opifex-sheet/Cargo.lock`.
- **M2D — Live non-dry-run FreeBSD `jaild` M2 verification gate (`scripts/vm-fabrica-m2-check.sh`):**
  - Passed **`fabrica-m2: 36 ok, 0 failed`** on live FreeBSD 15.2-STABLE (`amd64`, Vaahana)
    with zero modifications to `etc/jaild.policy.toml`, `etc/atrium.devfs.rules`, `jaild`,
    or `fabrica`:
    - *Cross-build & staging (2 checks):* host cross-built `atrium-jaild`, `fabrica`,
      `opifex`, and `opifex-fetch` (`x86_64-unknown-freebsd`), SHA-256-verified on guest
      local disk.
    - *Live `atrium-jaild serve` & signed `c-dev@1` layer (8 checks):* `kern.racct.enable=1`,
      `devfs_ruleset = 22` loaded from `etc/atrium.devfs.rules` & verified non-empty,
      `_fabrica` (`65058:65058`), ephemeral guest policy copy under `/var/tmp/...` (enabling
      `allow_rctl`/`allow_reap` without weakening `[sysfil_class_modes]` in the repo; stock
      FreeBSD 15.2-STABLE lacks `security.jail.param.sysfil.mode` so `jaild`'s
      `sysfil_on_this_kernel` degrades cleanly), live `atrium-jaild serve` (`dry_run=false`)
      on `0700`/`0600` root socket responding to `Ping` and denying `_fabrica` non-root
      connect, and signed `c-dev@1` layer invoking real `/usr/bin/cc` installed under
      `/var/lib/atrium/layers/c-dev@1`.
    - *Positive build & reproducibility (7 checks):* `fabrica build --jail` compiled a real
      stripped FreeBSD ELF64 x86-64 binary (`hello-from-fabrica-jail file=/src/main.c`,
      proving `-ffile-prefix-map`), bound `components.index` in `content.index`, reproduced
      byte-identical `content` + `manifest` SHA-256 across two distinct host source dirs
      (`opifex sign --expect` passed), and left `0:0:0:0` teardown state.
    - *End-to-end `opifex source --jail --install` (5 checks):* `VerifiedMatch` preserved
      publisher id and `atrium.toml.sig`, installed, and executed; modified source triggered
      `Diverged` (refusing publisher install with zero `.sig`); `--dev-key` downgraded and
      installed strictly as `dev.local.org.atrium.fabricam2` and executed.
    - *Positive-controlled live kernel isolation probes (8 checks):* verified host controls
      first, then inside live build jails proved `uid/euid/gid/egid = 65058` with zero extra
      groups, `devfs_ruleset = 22` hiding `/dev/{mem,kmem,bpf,pci}` (`ENOENT`) while
      `/dev/null` and `/dev/urandom` open, `/build/src` rejecting write/unlink with `EROFS`
      (30) and `O_CREAT` leaving host tree untouched, `execve` on `0755` file in `/build/src`
      returning `EACCES` (13, `noexec`), `/etc/atrium`, `/var/db/arca`, `/atrium/sockets`,
      `/usr/home`, `/root`, and `/etc/master.passwd` returning `ENOENT`, and empty
      `vnet = new` exposing 0 non-loopback NICs, `ENETUNREACH` (51) on TCP/UDP, and `EPERM`
      (1) on raw ICMP sockets.
    - *Live kernel `rctl` + `nullfs` mount flags + `Reap(Kill)` + zero-leak teardown (6
      checks):* live `rctl` table verified with all 4 rules (`memoryuse:sigkill=67108864`,
      `pcpu:deny=400`, `maxproc:deny=256`, `wallclock:sigkill=1800/process`), live `mount`
      table verified `nullfs, read-only, nosuid, noexec` on `/build/src` and `nullfs, nosuid`
      (rw) on `/build/work`, 160 MiB hostile build under `max_ram_mb = 64` killed by kernel
      `SIGKILL` (status `137` collected via `pdwait(2)`), 2 s wall-clock timeout triggering
      `jaild` `Reap(Kill)`, `0:0:0:0` final `jls -dN` / `mount` / `rctl` /
      `/var/db/atrium/fabrica` teardown, and clean Vaahana VM shutdown.
- **M2E — Live FreeBSD interactive sheet -> real headless `frescod` -> `opifexd` -> `fabrica --jail` -> `jaild` E2E gate
  (`scripts/vm-fabrica-sheet-check.sh`, `opifex-sheet/examples/fresco_sheet_harness.rs`):**
  - `frescod` cross-build for `x86_64-unknown-freebsd` unblocked (`0bc6b1a` for
    `atrium-gpu-app/src/session/graphics.rs` and `frescod/src/{main.rs,split.rs,drag.rs,socket_server.rs}`,
    plus `frescod/Cargo.lock` sync for `--locked` builds; `atrium-gpu-app` host tests: `9/9`
    default, `11/11` `--features graphics`; `licence-audit.py frescod atrium-gpu-app`: `206`
    crate versions, `0` failing, `0` not checked; `opifex-sheet/Cargo.toml` and
    `opifex-sheet/Cargo.lock` untouched).
  - Passed **`fabrica-sheet: 28 ok, 0 failed`** on live FreeBSD 15.2-STABLE (`amd64`, Vaahana,
    `USE_REAL_FRESCOD=1` default) driving **real headless `frescod`** (`FRESCOD_SPLIT=0`,
    `FRESCOD_RENDERER=compute`, `800x600`, `FRESCOD_INJECT_ACTIVATION=1`,
    `FRESCOD_TOKEN_LIFE_MS=15000`, staged IBM Plex Sans & Phosphor fonts), production
    `opifex-sheetd` (`_opifexsheet` `65042`), `opifexd` (root, wired with `OPIFEX_FABRICA_*`),
    `opifex-fetch --dir`, `fabrica rebuild-release --jail`, and live non-dry-run
    `atrium-jaild serve` (`_fabrica` `65058`, `devfs_ruleset = 22`, `rctl`, signed `c-dev@1`
    layer); `USE_REAL_FRESCOD=0` remains supported for the `fresco_sheet_harness` wire-protocol
    mode (also `28` checks), and VM ownership is hardened (`VM_ALREADY_UP=1` support plus
    refusal to take over/stop an existing Vaahana VM):
    - *Direct `opifexd` negative controls (3 checks):* unprivileged `alice` (`1011`) denied
      (`"install sheet"`), stale `manifest_sha256` denied (`"catalog changed"`), and
      `org.atrium.fabricanosrc` without provenance denied (`"source not published"`).
    - *Interactive 3-row `VerifiedMatch` (`org.atrium.fabricasheet`, `alice` `1011`, 7 checks):*
      3 rows logged (`install=44,193 rebuild=44,233 notnow=44,273`), pristine 3-row PNG
      rendered by real `frescod` and visually verified (`scratch/fabrica-sheet/sheet-3row.png`,
      valid `800x600` PNG differing from blank desktop: crisp Phosphor package `AppMark`,
      `"Source: mirror.example/fabricasheet-1.0.0.tar.gz@1111111111…"`, single `accent_fill`
      CTA on `Install` with download icon, secondary `Rebuild from source` button with Phosphor
      hammer icon, default focus ring on `Not now`, zero clipping/overlaps/tofu), zero
      font/frame errors, post-settle counted pointer click (`rebuild=44,233`) passed real
      `frescod` `PROMPT` guard -> `opifexd` logged `uid 65042: RebuildSourceApproved -> ok`
      after live `atrium-jaild` build (`rctl`, `ruleset 22`, `pdfork`, `RemoveJail`),
      `opifex-sheetd` replied `Installed`, installed
      `/var/lib/atrium/apps/org.atrium.fabricasheet/bin/fabricasheet` executed
      `fabricasheet-verified file=/src/main.c`, `installed.toml` recorded
      `installed_by = 1011`, and `atrium.toml.sig` matched publisher sig byte-for-byte.
    - *Interactive 3-row Trojaned `Diverged` + real `frescod` `STILL_NS` guard rejection
      (`org.atrium.fabricadiv`, `bob` `1012`, 5 checks):* published binary compiled from
      `"trojan-binary"` against honest pinned mirror tarball `"honest-source"`; 3 rows logged
      (`rebuild=44,233`); early `Up`+`Enter` press injected before `frescod`'s 500 ms `STILL_NS`
      guard stillness window settled was rejected by real `frescod` (`a press on Install not
      counted: Refused { reason: 7 }` `OBSCURED`, zero new `opifexd` calls, not installed);
      post-settle counted pointer press triggered live jailed rebuild -> `Diverged` -> `opifexd`
      logged `uid 65042: RebuildSourceApproved -> error: ... source rebuild diverged` and failed
      closed (`Failed: diverged`); neither `org.atrium.fabricadiv` nor
      `dev.local.org.atrium.fabricadiv` exists under `/var/lib/atrium/apps`.
    - *Interactive 2-row no-provenance sheet (`org.atrium.fabricanosrc`, `alice`, 2 checks):*
      strictly 2 rows logged (no `rebuild=`), visually verified
      `scratch/fabrica-sheet/sheet-2row.png` (`"Source: not published"`, `Install` + `Not now`
      with default focus ring, `"Rebuild from source"` absent), counted pointer click on
      `Not now` returned `Declined`, nothing installed.
    - *Zero-leak teardown (1 check + clean VM exit):* `0:0:0:0:0` (`0` `system-fabrica-*`
      jails, `0` `nullfs` mounts, `0` `rctl` rules, `0` `/var/db/atrium/fabrica/*` dirs, `0`
      `/var/db/atrium/opifex/rebuild/job-*` dirs) and clean Vaahana shutdown (`pgrep -a
      vaahana` empty).
- **M3 — Typed CMake & Meson backends, private `lib/`, `components.index`, and 14-recipe
  `recipes/` catalog (`portcullis/fabrica/`, `recipes/`, `scripts/fabrica-recipes-check.sh`):**
  - Implemented `"cmake"` (`-G Ninja`, `-DFETCHCONTENT_FULLY_DISCONNECTED=ON`,
    `-DFETCHCONTENT_UPDATES_DISCONNECTED=ON`, `-DCMAKE_SKIP_BUILD_RPATH=ON`, `$ORIGIN/../lib`
    for private libs, `cmake --install`) and `"meson"` (`--wrap-mode=nodownload`,
    `--buildtype=release`, `--prefix=/atrium`, `meson install --destdir`), both with
    `-ffile-prefix-map` / `-fdebug-prefix-map` / `-fmacro-prefix-map` (including Meson
    relative source remaps), `-O2 -g0`, `-Wl,--build-id=none`, `ZERO_AR_DATE=1`,
    `SOURCE_DATE_EPOCH`, `TZ=UTC`, `LC_ALL=C`, and deterministic stripping.
  - Added `[build].configure` with fail-closed compiler/hook/network blocklists,
    `[output].libs` private ELF audit (rejecting base system libs and undeclared `.so`),
    `verify_regular_file_under_root` walking every intermediate component from `work_root` to
    prevent Phase 2->3 intermediate-symlink host-file exfiltration, and deterministic
    `components.index` (`atrium-components-v1`) packed via `opifex::app::pack_with_components`
    and verified by `opifex::inventory::verified(...)` for Cargo, CMake, and Meson.
  - Expanded `recipes/` to **14 recipes** ready for v1 `recipe.toml` schema freeze
    (`recipes/README.md`): **12 first-party `org.atrium.*` Cargo recipes** (`curia`,
    `folium.sanitizer`, `forum-bar`, `forum-dock`, `forum-overview`, `forum-shelf`,
    `forum-wm`, `player`, `prelum-status`, `scrinium`, `vestibulum`, `workspaces` — each
    pinned to its checked-in `<subdir>/Cargo.lock` SHA-256 and `<subdir>/atrium.toml`) plus
    **2 self-contained runnable reference examples**: `recipes/examples/hello-cmake`
    (`libhellohelper.so`, `hello-cmake[atrium]:/src/main.c:42`) and
    `recipes/examples/hello-meson` (`libhellomeson.so`, `hello-meson[atrium]:/src/main.c:42`).
  - Host CI gate `scripts/fabrica-recipes-check.sh` passed **`fabrica-recipes: 85 ok, 0
    failed`**: validates all 14 recipes (`fabrica check --enforce-license`, `fabrica
    jail-plan` verifying `vnet = new` and `devfs_ruleset = 22`), verifies all 12 first-party
    recipes against `Cargo.lock` SHA-256 + `atrium.toml` + `Cargo.toml` license + `fabrica
    provenance`, runs live two-directory `repro-check` + `build` + execution on both
    `hello-cmake` and `hello-meson`, and exercises the full two-build `fabrica` -> `opifex
    sign --expect` -> `opifex archive` -> `publish.sh` pipeline over ephemeral HTTPS
    (including tampered `EXPECT_LIST` and missing `.source.toml` negative controls + catalog
    sync verification).
- **M2F — Live signed production `rust@1.100.1` toolchain-layer Cargo jailed-rebuild gate
  (`scripts/vm-fabrica-rust-check.sh`, `portcullis/fabrica/src/build.rs`):**
  - Passed **`fabrica-rust: 26 ok, 0 failed`** on live FreeBSD 15.2-STABLE (`amd64`,
    Vaahana, `MEM=2G SMP=2`) driving real official Rust `1.100.1` (`rustc 1.100.1
    (20ddd0171 2026-11-25)` + `cargo 1.100.1 (3acc79c0c 2026-11-05)`) packaged, signed with
    an ephemeral P-256 key via `opifex layer pack`, and installed via `opifex layer install`
    into `/var/lib/atrium/layers/rust@1.100.1`:
    - *Host layer assembly, SHA-256 pinning & staging (4 checks):* downloads/caches the 3
      pinned official FreeBSD `amd64` `1.100.1` `.tar.xz` dist tarballs (`cargo`, `rust-std`,
      `rustc`, verified against exact SHA-256 before extraction; supports `RUST_LAYER_TREE`
      override and `VM_ALREADY_UP=1`), assembles via `install.sh --prefix=/ --destdir=...`,
      strips docs/man/etc, verifies guest `df -m / /var/tmp >= 1600 MiB` (`1930 MiB` observed), and
      stages binaries + policy + layer tarball with SHA-256 verification (removing staging
      tarball and unpacked stage tree immediately after install).
    - *Guest kernel, `atrium-jaild serve` & native `rust@1.100.1` execution (7 checks):*
      `kern.racct.enable=1`, `devfs_ruleset = 22`, `_fabrica` (`65058:65058`), guest-local
      policy (`check-policy`), live `atrium-jaild serve` (`dry_run=false`) on `0700`/`0600`
      root socket, signed `rust@1.100.1` layer installed, and native `rustc`/`cargo --version`
      execution on FreeBSD.
    - *Real two-crate Cargo build, hostile `build.rs` isolation & reproducibility (7 checks):*
      Run 1 fetches BOTH `source.tar.gz` (`archive_sha256`) and vendored `hello-dep 0.1.0`
      `vendor.tar.gz` (`vendor_sha256`) through `opifex-fetch --dir` (zero host `git`) with
      poisoned host env (`ARCA_TOKEN`, `AWS_SECRET_ACCESS_KEY`, `SSH_AUTH_SOCK`,
      `RUSTC_WRAPPER=/usr/bin/false`, `RUSTC_WORKSPACE_WRAPPER=/usr/bin/false`); live kernel
      `mount` table confirms `/var/lib/atrium/layers/rust@1.100.1` (`nullfs, read-only,
      nosuid`), `/build/src` (`ro,nosuid,noexec`), `/build/vendor` (`ro,nosuid,noexec`), and
      `/build/work` (`rw,nosuid`); `build.rs` asserts inside the live jail that ambient
      secrets are absent, `RUSTC_WRAPPER`/`RUSTC_WORKSPACE_WRAPPER` are cleared,
      `TcpStream::connect("1.1.1.1:80")` fails with `NetworkUnreachable`/`ENETUNREACH` (51),
      and writing `/build/src/Cargo.toml` fails strictly with `EROFS` (30); built artifact is
      a real stripped FreeBSD ELF64 binary executing `fabricarust dep=hello-dep-ok
      dep_file=/vendor/hello-dep-0.1.0/src/lib.rs file=src/main.rs
      proof=env_clean:vnet_unreachable:src_ro` (positively proving
      `--remap-path-prefix=/build/vendor=/vendor`); `components.index` is bound in
      `content.index` and records both `cargo:hello-dep 0.1.0` and `cargo:fabricarust 1.0.0`;
      Run 2 from distinct host path `$B/deep/other-rust-src-b` + `--vendor-archive` reproduces
      byte-identical `content` + `manifest` SHA-256 (`opifex sign --expect` passes and writes
      `atrium.toml.sig`).
    - *SPDX `--enforce-license` negative control & `build.rs` zero-emission fix (1 check):*
      live gate uncovered that `build_in_workdir_inner` (`portcullis/fabrica/src/build.rs`)
      previously passed `bundle_out` directly to Phase 2 before Phase 3 SPDX/hostile-output
      audit ran, leaving partial unaudited files (`bin/` + `atrium.toml`) in `--out` on
      refusal. Fixed `build_in_workdir_inner` to enforce permissive SPDX checks before Phase 2
      starts, stage Phase 2/3 privately into `0700` `work_root/out_stage`, validate `built_bins`
      and both `atrium.toml` + `content.index` digests, re-verify `bundle_out` `(dev, ino)`
      and emptiness immediately before commit (closing TOCTOU symlink-swap and dirty-dir races),
      and commit verified files via `opifex::content::{place,write_top_verified}` with error
      rollback so any failure leaves `bundle_out` empty (with host tests
      `failed_license_or_phase3_audit_emits_zero_bundle_files`,
      `bundle_out_rejects_symlink_nonempty_toctou_swap_and_bad_built_bins`,
      `commit_staged_bundle_rolls_back_partial_writes_on_error`, and
      `commit_staged_bundle_refuses_toctou_swap_dirty_dir_and_bad_bins`). Re-run confirmed
      vendored `GPL-3.0-only` `hello-dep` fails closed with non-zero status and `0` files
      emitted into `--out`.
    - *End-to-end `opifex source --fetch-cmd --fetch-dir --jail --install` (5 checks):*
      signed catalog with Cargo `SourceProvenance` (`rust@1.100.1`, `archive_sha256`,
      `vendor_sha256`) achieves `VerifiedMatch` (preserving `org.atrium.fabricarust` +
      byte-identical `atrium.toml.sig`) and executes cleanly; modified source triggers
      `Diverged` (rewriting `dev.local.org.atrium.fabricarust`, writing zero `.sig`, refusing
      publisher install without `--dev-key`), and with `--dev-key` installs strictly as
      `dev.local.org.atrium.fabricarust` and executes cleanly.
    - *Live `jaild` log audit & zero-leak teardown (2 checks):* `jaild.log` confirms
      `dry_run=false`, `devfs ruleset 22`, `rctl`, and `RemoveJail dropped 12 runtime
      mount(s)`; final state is `0:0:0:0` (`0` jails, `0` mounts, `0` `rctl` rules, `0`
      `/var/db/atrium/fabrica/*` dirs) with `rust@1.100.1` removed and clean Vaahana shutdown.
- **Fleet — `kind = "system"`, multi-crate `[[build.extra_crates]]`, `fabrica check-set` / `vendor` / `build-set`, full 57-recipe catalog, and `bootstrap-atrium.sh` cutover (`portcullis/fabrica/`, `recipes/`, `scripts/bootstrap-atrium.sh`, `scripts/fabrica-recipes-check.sh`):**
  - *Core engine (`portcullis/fabrica/src/{recipe,fetch,build,audit,jail_runner,rebuild,fleet,main}.rs`, 0 new external crates):* added `[package].kind = "system"` (`system.toml` `atrium-system-pkg/1` with target-derived `arch` + `content.index` + `components.index`, rejecting undeclared regular files, stray `atrium.toml`/`.sig`, and `to_source_provenance()`), Cargo `[build].package`, `[[build.extra_crates]]` (max 8, `<= 32` globally unique bins, multi-crate Phase 1 lock verification, Phase 2 execution in both `HostIsolated` and `FreeBsdJailRunner`, multi-crate Phase 3 SPDX + `components.index`), `stage_workspace_checkout` (skipping `.git`, `target`, `scratch`, `.cargo`, `freebsd-src`, top-level bootstrap/generated dirs `.bootstrap-state`/`sysroot`/`sysroot-amd64`/`tarballs`/`external`/`dist`/`vm`, kmod/core build outputs, and VM/archive files), `HostCrossConfig` (`--sysroot`, allowlisted `--target`, auto `--build-std` with lockfile-verified private `rust-src` std-vendor merge, `--tessera-core-lib`, `0700` owner-verified non-world-writable `--cargo-target-cache`; strictly refused at both CLI and library level under `--jail` and `rebuild-release`, with `--cargo-target-cache` also refused under `repro-check`), cross-recipe `RUSTFLAGS` + shared pure-app `cargo_home` and lockfile-gated `build_std_vendor` cache reuse in `build-set`, and `RecipeSet` (`fabrica check-set`, `fabrica vendor` with `--`-terminated canonical paths and `fchmod` pure-Rust deterministic `.tar.gz`, `fabrica build-set` with `--stage-bin-dir` collision refusal, `--only`, and `build-manifest.list`).
  - *Full first-party catalog (`recipes/`, `recipes/sets/`):* expanded from 14 to **57 recipes** (**20 `kind = "app"`** desktop apps & shell components including multi-crate Officina apps `write`/`sheets`/`slides`/`diagram` + `officina-convert`, `calendar`, `mail` + 3 workers, `artifex`, `player` + `atrium-player-decode`, `terminal`; **35 `kind = "system"`** daemons & base tools covering 100% of `bootstrap-userspace` plus core jailed system services `opifex-sheetd`, `arcad`, `praeco`, `tabula`, `choragus`, `dispensator`, `sigillum`, `crypta`, `moderamen`, `conditor`, `stoa`, `limen`, `monstrator`, `prelum`, `navigatord`, `navigator-ui`, `atrium-net`, `capsa`, `aura`, `vinculum`, `image-decode`, `oobe`, `fenestra`, `fastid`; plus **2 runnable examples** `hello-cmake` & `hello-meson`) and **4 declarative recipe sets**: `recipes/sets/bootstrap-userspace.toml` (13 recipes / 25 unique bins), `system-services.toml` (35 recipes / 75 unique bins), `desktop-apps.toml` (20 recipes), and `all.toml` (55 first-party recipes). Added missing SPDX `license` metadata to 12 first-party `Cargo.toml` manifests (`portcullis/opifex`, `atrium-trace/rust`, `pergola-document`, and 9 `navigator-*` crates; 0 `Cargo.lock` drift) and minimally synced `forum-wm/Cargo.lock` (+8 lines: `atrium-listen`; `licence-audit.py forum-wm`: 97 crates, 0 failing) so **13/13** of `bootstrap-userspace.toml` vendor cleanly under `--locked` (`382` crates across `8` manifests).
  - *`scripts/bootstrap-atrium.sh` cutover & CI gate:* cut over `ph_userspace()` to run `rustup`, host `fabrica` build, `fabrica vendor` (or reuse `FABRICA_VENDOR_DIR`), and `fabrica build-set --sysroot --target --tessera-core-lib --cargo-target-cache --stage-bin-dir --enforce-license` from `$REPO` (honoring `$REPO/rust-toolchain.toml`), archive `build-manifest.list` in `$LOGS/userspace-build-manifest.list`, and verify all 25 binaries before `ph_stage()` stages them into `dist/` (`sh -n` clean). Expanded `scripts/fabrica-recipes-check.sh` to **307/307** checks covering all 57 recipes (primary + `extra_crates` `Cargo.lock` SHA-256, `Cargo.toml`/`atrium.toml` parity, `app` provenance + `system` fail-closed provenance refusal), all 4 `recipes/sets/*.toml` (`check-set`, partition, and `bootstrap-atrium.sh` parity), live CMake/Meson `repro-check`/`build`, and the HTTPS `publish.sh` pipeline.
  - *Live real-Atrium `fabrica build-set --enforce-license` cross-build proof (`x86_64-unknown-freebsd`, `~/atrium-vm-amd64/sysroot`, `--cargo-target-cache`):* across 4 clean runs (each verifying `libstd=1` / `libcore=1` cache reuse across recipes, deterministic `build-manifest.list`, `components.index`, `content.index`, and `system.toml`/`atrium.toml`), cross-built and `file`-verified **13 real Atrium recipes (9 `system` + 4 `app`, covering 11/13 of `bootstrap-userspace.toml` + multi-crate `extra_crates` `conditor` + `terminal`) -> 23 real stripped FreeBSD x86-64 PIE ELF executables**:
    - Run 1 (`bootstrap-userspace.toml`, 428 s, `libstd=1`): `portcullisd`, `atrium-portcullisd-daemon`, `atrium-portcullisd-bootstrap`, `atrium-portcullisd-jclient`, `atrium-portcullisd-aq`, `portcullis`.
    - Run 2 (`bootstrap-userspace.toml`, 458 s, `libstd=1`): `opifex`, `opifexd`, `opifex-check`, `opifex-fetch`, `fabrica` (self-cross-built), `atrium-jaild`, `atrium-volumes`, `atrium-volumes-cli`.
    - Run 3 (`bootstrap-userspace.toml`, 527 s, `libstd=1`): `atrium-liveupd`, `klpctl`, `forum-bar`, `forum-dock`.
    - Run 4 (multi-crate `extra_crates` + apps, 504 s, `libstd=1`): `conditord`, `atrium-install`, `atrium-install-tui` (`org.atrium.system.conditor`), `forum-wm` (`org.atrium.forum-wm`), `atrium-term-socket` (`org.atrium.terminal`).
- **Full-fleet expansion — C-ABI libraries (`lib`/`soname`/`static_libs`), static `#![no_std]` Hospes (`no_std_static`), `--target host`, `--stage-lib-dir`, 83-recipe catalog, 11 sets, production script cutover, and full 81-recipe FreeBSD cross-build verification (`portcullis/fabrica/`, `recipes/`, `atrium-tessera/rs/tessera-sys/build.rs`, `scripts/lib/fabrica-build.sh`, `scripts/fabrica-recipes-check.sh`):**
  - *Engine extensions & hardening (`portcullis/fabrica/src/{recipe,audit,build,fleet,main}.rs`, `tests/integration.rs`, 0 new external crates):* added `[build].lib` / `[build].soname` / `[output].static_libs` (pure library recipes with `bins = []`, `Scrt1.o` + `--dynamic-linker` omitted on cross-builds, `-soname`, base-system `.so`/`.a` blocklist incl. `libsys` and `libcompiler_rt`, hardened pure-Rust ELF64 LE auditor rejecting duplicate `PT_DYNAMIC`/`PT_GNU_STACK`/`DT_STRTAB`/`DT_STRSZ`/`DT_SONAME`/`DT_RUNPATH`, overlapping `PT_LOAD`, `DT_RPATH`/`DT_AUXILIARY`/`DT_FILTER`/`DT_AUDIT`/`DT_DEPAUDIT`/`SHN_XINDEX`, and bounding dynamic strings inside `DT_STRSZ`, plus full bounded POSIX/GNU/BSD `ar` parser to exact EOF verifying ELF64 LE `ET_REL` target arch), `[build].no_std_static = true` (sysroot-less fixed static non-PIE `RUSTFLAGS`, `-Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem --config profile.release.panic="abort"`, 0 `DT_NEEDED` + NX `PT_GNU_STACK` audit, multi-crate `extra_crates` support for `hospes`), library-level `kind = "system"` enforcement (`validate_system_only_build_fields`), `--stage-lib-dir` (`O_EXCL | O_NOFOLLOW`, `0o644`, SHA-256 verified) + open `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` FD pinning on `--stage-bin-dir`/`--stage-lib-dir`/`bundle_out`, `--stage-bin-dir` identical-companion `extra_crates` deduplication (full spec incl. `target`/`source_date_epoch` + byte-identical SHA-256 verification without overwrite; fail-closed on any mismatch), `--target host` (strictly refused under `--jail`/`rebuild-release`/`--sysroot`/`--build-std`/`no_std_static`), and automatic clean cross C/C++ env (`CC_`, `CXX_`, `AR_`, `CFLAGS_`/`CXXFLAGS_` with `-g0` and `-f*-prefix-map`, `ZERO_AR_DATE=1`). Host `portcullis` suite: **236 passed, 0 failed, 2 ignored** (`fabrica` **28 unit + 35 integration = 63/63**), FreeBSD `x86_64-unknown-freebsd` `--all-targets` check clean with `-D warnings`.
  - *Full first-party catalog (`recipes/`, `recipes/sets/`):* expanded from 57 to **83 recipes** (**20 `kind = "app"`** + **61 `kind = "system"`** + **2 runnable examples**, covering **155 unique binaries + 2 shared `.so` libs + 1 static `.a` archive**) and **11 declarative sets**: `bootstrap-userspace.toml` (13 / 26 bins incl. `fresco-renderer`), `live-installer.toml` (9 / 18 bins), `portcullis-stack.toml` (7 / 15 bins), `runtime-clients.toml` (6 / 14 bins), `runtime-host-tools.toml` (2 / 6 bins), `prelum-r7.toml` (11 / 28 unique bins), `c-sdk.toml` (1: `libatrium.so` + `libatrium.a`), `hospes.toml` (2 / 4 bins, supporting sysroot-less `no_std` FreeBSD builds via `sysroot="none"` in `scripts/lib/fabrica-build.sh` / `scripts/hospes-build.sh`), `system-services.toml` (61 / 129 bins + 2 `.so` + 1 `.a`), `desktop-apps.toml` (20 / 26 unique bins), and `all.toml` (81 first-party recipes). Minimally refreshed **37 drifted `Cargo.lock`** files, added tracked `lyra/Cargo.lock` (un-ignoring it in `lyra/.gitignore`), and added FreeBSD `x86_64` `compiler_rt` linkage in `atrium-tessera/rs/tessera-sys/build.rs` so `tessera-tools` links `-DBLAKE3_USE_X86=1` `__builtin_cpu_supports` cleanly with `rust-lld`. `python3 scripts/licence-audit.py` across all 124 lockfiles (**1,011 crate versions**): **0 failing, 0 not checked**. `fabrica vendor recipes/sets/all.toml` vendored **992 crates across 91 manifests (81 recipes)** cleanly under `--locked`. `scripts/fabrica-recipes-check.sh` expanded to **444 ok, 0 failed** (including `lib = true` `Cargo.toml` `cdylib`/`staticlib` + output name parity and all 11 sets).
  - *Exhaustive 81-recipe `x86_64-unknown-freebsd` cross-build + host-tools proof (`~/atrium-vm-amd64/sysroot`, `--enforce-license`):*
    - **77 / 81 first-party recipes PASSED end-to-end** -> **142 unique stripped FreeBSD `x86_64` ELFs** (139 PIE + 3 static `no_std` Hospes: `hospes-codec`, `hospes-cdm`, `sigillum-p11`) **+ 2 shared C-ABI `.so` libs** (`libatrium.so` with verified `DT_SONAME = libatrium.so.0`, `libatrium_vk_icd.so`) **+ 1 static `ar` archive** (`libatrium.a`, full `ar` + `ET_REL` `EM_X86_64` verified to exact EOF), including live identical-companion deduplication on `officina-convert` across `sheets` + `slides` + `write` in a single `fabrica build-set --stage-bin-dir` run, and **100% pass** on `bootstrap-userspace` (**13/13**), `live-installer` (**9/9**), `portcullis-stack` (**7/7**), `runtime-clients` (**6/6**), `runtime-host-tools` (**2/2** both FreeBSD and `--target host` = 6 host ELFs), `c-sdk` (**1/1**), and `hospes` (**2/2**).
    - **4 / 81 recipes with upstream / external-dep blockers** (transparently documented): `org.atrium.system.carillon-guest` (`carillon-guest/src/main.rs:146,216,298` missing `samples` in `ImageCreatePayload`), `org.atrium.system.prelum` (`prelum/prelumd/src/jail.rs:176,192` missing `readbps`/`readiops`/`writebps`/`writeiops` in `RctlLimits`), `org.atrium.player` (`atrium-player/decode/build.rs:8` external `libdav1d` via `pkg-config` absent from base sysroot), and `org.atrium.system.peregrinus` (`peregrinus/peregrinus-launch/build.rs:33` requires prebuilt `libperegrinus.so` / `PEREGRINUS_LIB_DIR`).
    - *Deferred / non-FreeBSD omissions:* `atrium-spv-compile` deferred while `atrium-spv-backend-bespoke` references out-of-repo `../../pptk/crates/pptk-codegen-arm64`; `hospes/sigillum-p11-usb` omitted from `hospes-tools` (Linux-only `usbfs` `libc::Ioctl` test tool); `navigator-render/nsg-raster` omitted from `navigator-workers` (review-only `required-features = ["raster"]`).
- **Verification:**
  - Host suites: **236 passed, 0 failed, 2 pre-existing ignored** (Vulkan host fixture) in
    `portcullis` across `fabrica` (**28 unit + 35 integration = 63/63**, incl. `kind = "system"`,
    `[build].lib`/`soname`/`output.static_libs`, `[build].no_std_static`, hardened ELF64 LE &
    full POSIX/GNU/BSD `ar` + `ET_REL` auditors, `--stage-lib-dir`, open `O_DIRECTORY` FD
    pinning, `--target host`, identical-companion deduplication, `[[build.extra_crates]]`,
    `[build].package`, `HostCrossConfig` `0700`/non-world-writable cache + target-derived
    `system.toml` `arch` + cross C/C++ env, `rebuild_release` library-level cross refusal,
    strict undeclared `system` file refusal, bootstrap/kmod checkout staging exclusions,
    `RecipeSet`, `build-set`, cross-subdir `--cargo-target-cache` `RUSTFLAGS` parity,
    two-directory CMake & Meson `repro-check`, real `opifex-fetch --dir`, hardened `git`,
    `archive_sha256` round-trip, mock-`jaild` lifecycle, and staged-commit TOCTOU/rollback/zero-emission
    tests), `jaild-policy` (14 unit + 4 `deploy_merge` = 18), `opifex-catalog` (35 unit, incl.
    optional `archive_sha256`), and `opifex` (53 lib + 1 `opifex` bin + 5 `opifexd` bin + 10
    `source_rebuild` + 35 `daemon` + 16 other integration = 120), plus `opifex-sheet` (20 lib + 5
    `opifex-sheetd` = 25, **261 total**) and `atrium-gpu-app` (`9/9` default, `11/11` `--features
    graphics`); 0 warnings under `RUSTFLAGS="-D warnings"` in `portcullis`/`opifex-sheet`;
    `python3 scripts/licence-audit.py` across all 124 fleet lockfiles (**1,011 crate versions**:
    `0` failing, `0` not checked); host CI recipe + set + publish pipeline gate
    `scripts/fabrica-recipes-check.sh` (**444 ok, 0 failed**); FreeBSD guest gates
    `scripts/vm-fabrica-check.sh`, live non-dry-run `jaild` gate `scripts/vm-fabrica-m2-check.sh`
    (**36 ok, 0 failed**), live signed `rust@1.100.1` Cargo jailed-rebuild gate
    `scripts/vm-fabrica-rust-check.sh` (**26 ok, 0 failed**), and live interactive sheet E2E
    gate `scripts/vm-fabrica-sheet-check.sh` (**28 ok, 0 failed** against **real headless
    `frescod`**, `USE_REAL_FRESCOD=1`, with visually verified 3-row and 2-row PNG renders).
  - **Hostkey `amd64` KVM (`ATRIUM-NODEBUG #0 atrium-os-456c30b0356c`, FreeBSD `16.0-CURRENT`):**
    with `kern.racct.enable=1` and live `security.jail.param.sysfil.mode` enforcing
    `[sysfil_class_modes] develop = 2`, all three Fabrica gates passed **149/149**
    (`scripts/fabrica-recipes-check.sh` **85 ok, 0 failed** at `b907eb8`;
    `scripts/vm-fabrica-m2-check.sh` **36 ok, 0 failed** at `405cda3`;
    `scripts/vm-fabrica-sheet-check.sh` **28 ok, 0 failed** at `405cda3`, evidence
    `hostkey:/root/evidence/fabrica-20261207T043329Z`).

### 8.2 Remaining work

- Fix the 2 upstream Rust struct-drift compile bugs (`carillon-guest/src/main.rs`
  `ImageCreatePayload.samples`, `prelum/prelumd/src/jail.rs` `RctlLimits` I/O fields), provide
  target `libdav1d` (`org.atrium.player`) and `libperegrinus.so` (`org.atrium.system.peregrinus`)
  in cross-build/runtime layers, and bring `pptk-codegen-arm64` in-tree/vendored to add
  `org.atrium.system.atrium-spv-compile`.
- Run `scripts/vm-fabrica-rust-check.sh` (`VM_ALREADY_UP=1`) and re-run
  `USE_REAL_FRESCOD=1 scripts/vm-fabrica-sheet-check.sh` (`VM_ALREADY_UP=1`) on Hostkey
  Atrium `16.0-CURRENT` `ATRIUM-NODEBUG` (live `jail-sysfil` `[sysfil_class_modes] develop = 2`
  enforcement across real `rustc`/`cargo` build jails and real headless `frescod`), plus
  `vm-fabrica-rust-check.sh` on `aarch64` (`RUST_LAYER_TREE=...` from
  `scripts/layers/build-rust-layer.sh`).
- Freeze the v1 `recipe.toml` schema and split third-party community recipes into
  `atrium-os/fabrica-recipes` once third-party submissions begin (keeping
  `portcullis/fabrica` and first-party `recipes/org.atrium.*` recipes in `atrium-os/atrium`).
