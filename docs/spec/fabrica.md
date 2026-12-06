# Fabrica: reproducible source builds and bundle recipes

> *Fabrica* (Latin): a Roman workshop or manufactory. *"Fabrica builds the bundle; Opifex
> verifies and installs it."*

**Status:** M1 + Wave 2 catalog/CLI bridge built 2026-12-06 (§8); M2 on-device FreeBSD
`jaild` execution over signed `rust` toolchain layers & networked Nuntius fetch, and M3
CMake/Meson backends + community recipes planned.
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
| `url` | `String` | Required | Plain `https://` git repository URL; `<= 512` bytes (`MAX_URL_LEN`); ASCII graphic characters only (`0x21..=0x7e`, no whitespace or control characters); valid non-empty host (and optional non-zero port); no `@` (no userinfo/credentials in authority); no `\` or `#` fragment; no empty `//` segments; no `.` or `..` path segments (raw or percent-encoded); no malformed percent-encoding or percent-encoded control chars/slashes. |
| `commit` | `String` | Required | Exact 40 lowercase hexadecimal characters (`[0-9a-f]{40}`). |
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
| `id` | `String` | Validated reverse-DNS package id (e.g. `org.atrium.edit`, `com.example.tool`). Refuses `dev.` ids in release recipes (`portcullis_trust::is_dev`), refuses `/`, leading `.`, whitespace, quotes, semicolons, and control chars. Must match `[app].id` in `[build].manifest`. |
| `kind` | `String` | Allowlisted `"app"` \| `"runtime"` \| `"font"` \| `"driver"` \| `"layer"`. |
| `version` | `String` | Non-empty ASCII graphic string (semver, no whitespace/control chars). Must match `[app].version` in `[build].manifest`. |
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
| `kind` | `String` | Typed backend: `"cargo"` (implemented in M1–M2); `"cmake"` \| `"meson"` (parsed and cleanly rejected as unsupported until M3). |
| `manifest` | `String` | Safe relative path to the bundle's `atrium.toml` manifest overlay. |
| `bins` | `Vec<String>` | `1..=16` unique validated binary names (ASCII alphanumerics, `-`, `_`; cannot start with `-`). |
| `features` | `Vec<String>` | `0..=64` validated feature tokens (cannot start with `-`, no whitespace/control chars). Default `[]`. |
| `no_default_features` | `bool` | Default `false`. Passes `--no-default-features` to Cargo when `true`. |
| `profile` | `String` | Default `"release"`. Safe allowlisted profile token (cannot start with `-`). |
| `target` | `String` (optional) | Validated Rust target triple (e.g. `aarch64-unknown-freebsd`, `x86_64-unknown-freebsd`; ASCII alphanumerics, `-`, `_`; cannot start with `-`). |

#### `[output]` (optional, `#[serde(default)]`)

Controls how build artifacts and static files are staged into the unsigned bundle tree.
Compiled binaries in `[build].bins` are placed at the executable paths declared by
`[build].manifest` (`Manifest::entry()` — `[app].entry` optionally overridden by
`[bundle].entry` — and any `[[workers]].entry`).

| Field | Type | Default / Validation rules |
|---|---|---|
| `strip` | `bool` | Default `true`. Deterministically strips debug symbols from staged ELF binaries when `llvm-strip` / `strip` is available. |
| `assets` | `Vec<{ src, dst }>` | Default `[]`, `0..=64` entries. Copies static regular files from verified source (`src`) into bundle staging (`dst`). Both `src` and `dst` must be safe relative paths (`O_NOFOLLOW`, no `..`, no symlinks). `dst` forbids reserved top-level bundle files (`atrium.toml`, `atrium.toml.sig`, `content.index`, and `opifexd`'s revision marker) and forbids colliding with staged binaries or duplicate destinations. |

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
| `fabrica check <recipe.toml> [--enforce-license] [--allow-file-url]` | Parse and strictly validate `recipe.toml`, bounds, paths, SPDX syntax (and permissive allowlist with `--enforce-license`), and manifest reference without running a build. |
| `fabrica build <recipe.toml> (--source-dir <dir> \| --source-archive <tar>) [--vendor-dir <dir> \| --vendor-archive <tar>] [--manifest-dir <dir>] [--patch-dir <dir>] --out <dir> [--enforce-license] [--allow-file-url]` | Execute Phases 1–3 on verified inputs, writing an unsigned packed bundle tree into `--out` and printing the 4-field `opifex sign --list` line (`id version content manifest`). |
| `fabrica repro-check <recipe.toml> (--source-dir <dir> \| --source-archive <tar>) [--vendor-dir <dir> \| --vendor-archive <tar>] [--manifest-dir <dir>] [--patch-dir <dir>] [--enforce-license] [--allow-file-url]` | Run two independent builds in two differently named temporary directories (distinct path lengths) and assert byte-identical `content` and `manifest` SHA-256 digests. Exits non-zero with file-level diffs on any divergence. |
| `fabrica provenance <recipe.toml> [--out <file>] [--enforce-license]` | Derive and emit canonical `opifex_catalog::SourceProvenance` TOML from a recipe (requiring a pinned `commit` and `https://` URLs; writes via `O_EXCL \| O_NOFOLLOW` when `--out` is set, otherwise stdout). Output feeds `opifex catalog add --source`. |
| `fabrica rebuild-release <release.toml> --source-dir <dir> [--vendor-dir <dir> \| --vendor-archive <tar>] [--expected-index <file>] --out <dir> [--dev-tag <tag>] [--enforce-license]` | Read a serialized `opifex_catalog::Release` TOML (`O_NOFOLLOW <= 512 KiB`), synthesize the recipe strictly from the signed `Release` + `SourceProvenance` (staging `release.manifest` privately so `--source-dir/atrium.toml` is never trusted), run Phases 1–3, and apply Phase 4: on `VerifiedMatch` copy hash-verified files into empty `--out` and attach verified `release.sig` (`O_EXCL \| O_NOFOLLOW`); on `Diverged` downgrade into unsigned `dev.<tag>.<id>` (default `--dev-tag local`) with file diffs. |
| `fabrica jail-plan <recipe.toml> [--run-id <id>] [--root <path>] [--src <path>] [--vendor <path>] [--work <path>] [--toolchains <path>] [--fstab <path>] [--user <name>] [--allow-file-url]` | Validate and render the FreeBSD `FreeBsdJailPlan` (`jail.conf` parameters, `nullfs` mounts, `rctl` rules, and `jaild` `sysfil_class = "develop"` metadata) without calling `jail_set(2)`. |

### 5.2 Opifex integration (`portcullis/opifex`)

`opifex` does not depend on `fabrica` in Cargo (preserving the DAG
`opifex-catalog <- opifex <- fabrica` so `opifexd` stays lean and free of build code).

| Command | Purpose |
|---|---|
| `opifex catalog add <cat> <pkg-dir> --arch <a> --archive <file> --url <https://...> [--source <provenance.toml>]` | Append a signed release to `<cat>`. When `--source` is supplied (at most once), reads it via `read_regular_nofollow` (`<= 8 KiB`), validates via `SourceProvenance::parse`, and records `Release.source` via `release_entry_with_source` (preserving `release_entry` when omitted). |
| `opifex source <id> --source-dir <dir> --out <dir> [--state <dir>] [--arch <a>] [--version <ver>] [--vendor-dir <dir>] [--dev-tag <tag>] [--enforce-license] [--fabrica <path>]` | Look up `<id>` in the local synced catalog (`<state>/catalog.toml` or `<state>/catalog/catalog.toml`; `--state` defaults to `OPIFEX_STATE` or `/var/db/atrium/opifex`; `--arch` defaults to host arch). Refuses symlinked/oversized (`> 32 MiB`) `catalog.toml`, yanked/revoked releases, `dev.` ids, and releases lacking `source` (`"source not published"`). Serializes the verified `Release` (`<= 512 KiB`) into a `/dev/urandom`-named `0700` temp dir (`0600` `O_EXCL \| O_NOFOLLOW`, RAII-cleaned on exit), resolves `fabrica` safely without `$PATH` (explicit `--fabrica`, sibling of `current_exe()`, or `/usr/local/bin/fabrica`; rejecting symlinks, world-writable, setuid/setgid, and unsafe ancestors), and delegates via `Command::arg` to `fabrica rebuild-release`. *(M2 adds automatic Phase 1 networked fetch via `opifex-fetch`/Nuntius, `--keep-work`, `jaild` execution, and the `opifex-sheet` UI action.)* |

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
- **Verification gate (FreeBSD VM `scripts/vm-fabrica-m2-check.sh`):**
  - Rebuild a signed Atrium app from a hermetic HTTPS mirror inside a real `jaild` build
    jail on arm64/amd64 FreeBSD:
    - `VerifiedMatch` installs with the published signature and preserves publisher identity;
    - a hostile `build.rs` attempting outbound TCP/UDP or host NIC enumeration fails with
      empty `vnet = new` (no interfaces, no route) and `rctl` bounds kill an OOM/fork probe;
    - a modified source rebuild triggers `Diverged`, prints the changed file path, and
      installs only as `dev.local.<id>` signed by the dev key;
    - no lingering build jail or `/build/work` remains after completion.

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
  - Freeze v1 `recipe.toml` schema and split third-party community recipes into a separate
    repository (`atrium-os/fabrica-recipes`), keeping `portcullis/fabrica` and first-party
    `org.atrium.*` recipes in `atrium-os/atrium`.
- **Verification gate:** two-directory `fabrica repro-check` passes for both a CMake fixture
  and a Meson fixture, producing byte-identical `content` and `manifest` hashes.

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

### 8.1 Completed (M1 + Wave 2 catalog/CLI bridge)

- **`opifex-catalog` provenance (`portcullis/opifex-catalog/src/source.rs`, `lib.rs`, `tests.rs`):**
  - Implemented `SourceProvenance` (`#[serde(deny_unknown_fields)]`, `parse <= 8 KiB`,
    `validate`, `canonical_toml`, `digest_hex`) and optional `Release.source` (preserving
    100% backward compatibility for existing `source: None` entries and the existing
    `release_entry` signature; added `release_entry_with_source`, `Release::with_source`,
    `Entry::with_source`).
  - Fail-closed validation enforced in `Entry::parse` (with `MAX_ENTRY` bound),
    `check_release`, `Log::append`, `Log::replay`, `Client::update`, and `Client::local`.
- **Core orchestrator (`portcullis/fabrica/`, member `"fabrica"` in `portcullis/Cargo.toml`,
  zero new third-party dependencies in `portcullis/Cargo.lock`):**
  - `recipe.rs`: strict `recipe.toml` parser & validator (`read_regular_nofollow <= 256 KiB`,
    `#[serde(deny_unknown_fields)]`, `SourceProvenance`-parity URL/host/percent-encoding
    validation, gated permissive SPDX enforcement via `--enforce-license`,
    `Recipe::to_source_provenance`, and `Recipe::from_release` deriving `[build].bins`
    strictly from signed `release.manifest` entries).
  - `fetch.rs`: single-fd `open_nofollow` stream-hash verification before tar extraction
    (zero TOCTOU), pure-Rust USTAR/PAX extractor with gzip decompression and entry/byte
    ceilings, unconditional refusal of all symlinks (blocking chained-symlink escapes),
    hard links, setuid/setgid/sticky bits, devices/FIFOs, and upstream `.cargo/` dirs,
    `Cargo.lock` & pure-Rust unified `[[patch]]` SHA-256 verification, and generated offline
    `.cargo/config.toml`.
  - `build.rs`: `HostIsolated` backend resolving real sysroot `cargo`/`rustc`, checking
    all raw and canonical ancestor directories up to `/` to block `/tmp/.cargo/config{,.toml}`
    hijacking, passing `--config build.rustc-wrapper=""` / `build.rustc-workspace-wrapper=""`
    / `net.offline=true`, running `Command::env_clear()` with `process_group(0)` timeout
    termination and non-SIGPIPE stream draining, and deterministic `--remap-path-prefix` +
    `-C debuginfo=0 -C codegen-units=1 -C strip=symbols`. Also `FreeBsdJailPlan` generating
    token-validated FreeBSD `jail.conf` (`vnet = new;`, zero `ip4`/`ip6`,
    `devfs_ruleset = 22`, `_fabrica`, `sysfil_class = "develop"` metadata), `nullfs` fstab
    (`/var/lib/atrium/layers`), and `rctl` rules (`wallclock:sigkill=<timeout_secs>/process`).
  - `audit.rs`: `O_NOFOLLOW` / `symlink_metadata` hostile-output audit, vendor manifest
    indexing by parsed `(package.name, package.version)` across all `vendor/*` subdirs
    (blocking decoy directory spoofing), `src_dir` local/nested workspace license walk
    supporting monorepo `[source].subdir` sibling path deps, SPDX evaluator matching
    `scripts/licence-audit.py`, unsigned `opifex::app::pack(..., None)`, and 4-field
    `opifex::sign::read`.
  - `rebuild.rs` & `main.rs`: `fabrica check | build | repro-check | provenance |
    rebuild-release | jail-plan`. `rebuild-release` stages signed `release.manifest` in a
    private `0700` dir (never trusting `--source-dir/atrium.toml`), requires exact `id`,
    `version`, `content`, `manifest`, verbatim `atrium.toml`, and on-disk `content.index`
    for `VerifiedMatch` before attaching verified base64-DER `release.sig` (`O_EXCL |
    O_NOFOLLOW`), and downgrades any mismatch via `prepare_dev_bundle` into bounded,
    unsigned `dev.<tag>.<id>` with exact file diffs.
- **Opifex catalog & CLI bridge (`portcullis/opifex/src/{catalog.rs,main.rs}`,
  `tests/source_rebuild.rs`):**
  - `opifex catalog add ... [--source <provenance.toml>]` (bounded `read_regular_nofollow`,
    at most one `--source`, validated via `SourceProvenance::parse`).
  - `opifex source <id> ...` (no Cargo dependency from `opifex` on `fabrica`; refuses
    missing provenance with `"source not published"`, yanked/revoked releases, symlinked or
    oversized `catalog.toml`, and unsafe/world-writable `fabrica` binaries; never searches
    `$PATH`; writes `0600` `O_EXCL` `release.toml` in `/dev/urandom`-named `0700` dir with
    RAII cleanup and delegates via `Command::arg` to `fabrica rebuild-release`).
- **Verification & FreeBSD guest gate:**
  - Wave 1–2 host suites (adversarially reviewed, 0 open P0/P1 findings): `cargo test -p
    opifex-catalog -p opifex -p fabrica` (**149+ passed, 0 failed, 2 ignored** Vulkan host
    fixture: `opifex-catalog` 32, `fabrica` 13+ unit + 16+ integration, `opifex` 88 + 2
    ignored); zero warnings under `RUSTFLAGS="-D warnings"`; `python3
    scripts/licence-audit.py portcullis/fabrica` clean (0 failing, 0 new external crates);
    live real-binary E2E interop smoke test (`fabrica build` -> `fabrica provenance` ->
    `opifex sign` -> `opifex catalog add --source` -> `opifex source` -> `fabrica
    rebuild-release`) passed for both `VerifiedMatch` and `Diverged`.
  - FreeBSD guest gate script: `scripts/vm-fabrica-check.sh` (cross-builds and stages
    `fabrica` + `opifex` onto a FreeBSD guest and exercises `check`, `provenance`,
    `jail-plan`, `catalog add --source` + `sync`, and `opifex source` delegation/refusals).

### 8.2 Remaining for M2 (on-device FreeBSD jailed rebuild)

- Add a generic build-jail profile to `etc/jaild.policy.toml` (`vnet = new`,
  `sysfil_class = "develop"`, `devfs_ruleset = 22`, `_fabrica` UID range, `rctl` limits,
  `ro_subtrees` for verified source/vendor/toolchain layers, quota-bounded `/build/work`)
  and wire Phase 2 execution in `fabrica` through `jaild` over signed on-device
  `rust@<version>` toolchain layers (zero per-app code in `portcullisd`).
- Wire Phase 1 networked fetching (`git` commit / `vendor_url` tarball) through jailed
  `opifex-fetch` / Nuntius so `opifex source <id>` fetches directly without requiring a
  pre-staged `--source-dir`, and add `--keep-work`.
- Wire the *Rebuild from source* action in `opifex-sheet` and enforce required
  `Release.source` + two-build `--expect` reproducibility checks in
  `portcullis/opifex/catalog-repo/`.

### 8.3 Remaining for M3 (C/C++ backends & community recipes)

- Implement typed `"cmake"` and `"meson"` backends over the signed `c-dev` toolchain layer
  with `-ffile-prefix-map` / `-fdebug-prefix-map` / `-fmacro-prefix-map`, deterministic
  archiving/linking, private shared library closure auditing, and `components.index`
  emission ([opifex.md](opifex.md) §11.1, §14.12).
- Freeze the v1 `recipe.toml` schema and split third-party community recipes into
  `atrium-os/fabrica-recipes` (keeping `portcullis/fabrica` and first-party `org.atrium.*`
  recipes in `atrium-os/atrium`).

