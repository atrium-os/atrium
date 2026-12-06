# Content-Addressed Storage (CAS) Delta Updates

> **Status:** v1 normative specification (2026-12-06).
> **Scope:** Static CAS chunking and verified differential downloads for both lockstep A/B FreeBSD rootfs updates (`atrium-liveupd` + `opifex stage-os`) and Opifex app/runtime/layer catalog updates (`opifex-catalog` + `opifex`).

---

## 1. Why Static CAS Chunking (Not `rsync` or Pairwise Binary Diffs)

Atrium rejects `rsync`, stateful delta servers, and pairwise binary patches (`bsdiff`/`xdelta`) for distribution:

1. **Zero server CPU & static CDN hosting:** Publishers chunk once offline and upload immutable content-addressed blobs alongside static catalog files ([opifex.md](opifex.md) §5). Clients compute missing chunks locally and fetch only what they lack over plain HTTPS through `opifex-fetch` / Nuntius.
2. **Version-independent (`N -> M`) deltas:** Any installed version `N` (or installed file tree) serves as a local seed for any target version `M` without maintaining an `O(V^2)` matrix of pairwise patches.
3. **Permissive licensing:** Upstream `rsync` is GPL-3.0. Atrium implements FastCDC + SHA-256 + bounded zlib (`flate2` pure-Rust `miniz_oxide` backend) purely in permissively licensed Rust (`MIT OR Apache-2.0`).
4. **Native alignment with Tessera-FS:** Chunking reuses Tessera's exact FastCDC gear hash table and cut-point distribution ([tessera-fs.md](tessera-fs.md) §6.5).

---

## 2. Deterministic FastCDC Parameters

FastCDC splits an arbitrary byte stream identically across hosts (`atrium-tessera/core/src/cdc.c` parity):

- **Gear table:** 256 `u64` entries initialized once from `xorshift64` seeded with `0x9e3779b97f4a7c15`:
  ```text
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; gear_table[i] = s;
  ```
- **Defaults:** `min_chunk = 16 KiB`, `avg_chunk = 64 KiB`, `max_chunk = 256 KiB`.
- **Bounds accepted by index parser:**
  - `MIN_CDC_CHUNK = 4 KiB` (`4096`), `MAX_CDC_CHUNK = 4 MiB` (`4_194_304`).
  - `cdc_avg` must be a power of two with `MIN_CDC_CHUNK <= cdc_min <= cdc_avg <= cdc_max <= MAX_CDC_CHUNK`.
- **Normalized two-stage masks (`avg_log2 = floor(log2(cdc_avg))`):**
  - Positions `< cdc_min`: no boundary possible (skip rolling hash for speed).
  - Positions in `[cdc_min, cdc_avg)`: update `fp = (fp << 1).wrapping_add(gear_table[byte])`, cut when `(fp & mask_s) == 0` where `mask_s = (((1u64 << (avg_log2 + 1)) - 1) << 32)`.
  - Positions in `[cdc_avg, cdc_max)`: same rolling update, cut when `(fp & mask_l) == 0` where `mask_l = (((1u64 << (avg_log2 - 1)) - 1) << 32)`.
  - Position `== cdc_max` or EOF: forced cut. Tail shorter than `cdc_min` emits a single final chunk.

---

## 3. Canonical Index Format (`atrium-cas-index/1`)

An index file is canonical UTF-8 text:

```text
atrium-cas-index/1
target_sha256 <64-lowercase-hex>
target_size <u64>
cdc_min <u32>
cdc_avg <u32>
cdc_max <u32>
encoding <raw|deflate>
chunks <count>
<chunk_0_size> <chunk_0_sha256_64_hex>
...
```

Validation invariants enforced by `CasIndex::parse`:

- `MAX_CAS_INDEX_BYTES = 16 MiB` (`16 * 1024 * 1024`).
- `MAX_TARGET_SIZE = 8 GiB` (`8 * 1024 * 1024 * 1024`), matching `atrium-liveupd` rootfs limits.
- `MAX_CAS_CHUNKS = 200_000`.
- Every chunk size satisfies `1 <= size <= cdc_max`, and the checked sum of all chunk sizes equals `target_size`.
- Empty target (`target_size == 0`) requires `chunks == 0`.
- Canonical round-trip check: `parsed.to_canonical_string() == raw` (rejects trailing spaces, comments, duplicate keys, uppercase hex, or non-canonical ordering).

---

## 4. Static Wire Layout & Bounded Chunk Codec

Relative to a CAS mirror URL or local CAS store directory:

- Index path: `indexes/<cas_index_sha256>.casidx`
- Chunk path: `chunks/<aa>/<bb>/<chunk_sha256>.<raw|zlib>`, where `<aa>` = `hex[0..2]` and `<bb>` = `hex[2..4]`.

Wire bounds and decompression-bomb defense (`decode_and_verify_chunk`):

- `max_wire_bytes(expected_size)`:
  - `Raw`: exactly `expected_size` bytes.
  - `Deflate` (zlib wrapper via `flate2` pure-Rust backend): `expected_size + 1024` bytes wire cap (covers small incompressible chunks + zlib framing).
- Before decoding, reject any payload exceeding `max_wire_bytes(expected_size)`.
- During `Deflate` decode, wrap `ZlibDecoder` with `.take(expected_size as u64 + 1)`. Reject immediately if output length `!= expected_size` or `SHA-256(plaintext) != expected_sha256`.

---

## 5. Integration Points

### 5.1 Lockstep OS A/B Rootfs Deltas (`atrium-liveupd` + `opifex stage-os`)
- `boot.manifest` (`atrium-boot-manifest/1` + `<key_id> <base64_der_sig>` in `opifexd`, or also `atrium-klp-sig/1` in `atrium-liveupd` directly) signs `rootfs.manifest` (`atrium-rootfs-manifest/1`), which pins `cas_index_sha256 <64-hex>` and `cas_index_size <u64>` (mutually exclusive with fixed `chunk_size`/`chunk` records).
- `opifexd` (`opifex stage-os --rootfs-cas-url <https://...>`) verifies `boot.manifest` + `boot.manifest.sig` (`roles == ["boot"]`), fetches and verifies `indexes/<cas_index_sha256>.casidx`, indexes the local active root slot when deterministically identified by `vfs.root.mountfrom` / `kern.bootfile` (or explicit `--rootfs-seed`), fetches only missing verified chunks via `opifex-fetch` into a root-only `0700` staging CAS store (`cas-stage`), and dispatches to `atrium-liveupd stage-ab --rootfs-cas-index ... --rootfs-cas-store ...`.
- `atrium-liveupd` re-verifies `boot.manifest`, `rootfs.manifest`, `casidx`, every non-seed staged store chunk in Pass 1 before opening the target partition, every seed chunk reused from Slot A in Pass 2 (falling back to `--rootfs-cas-store` when available, or failing closed before touching `/boot/nextboot.conf` if an incomplete staged store lacks a concurrently mutated chunk), whole-partition readback `SHA-256`, and `tessera-fsck`.

### 5.2 Opifex Catalog Packages (`opifex-catalog` + `opifex`)
- Catalog `Release` entries carry optional backward-compatible fields `cas_index_sha256`, `cas_index_size`, and `cas_urls` (`1..=16` plain `https://` URLs).
- `check_release` requires either all three empty or all three valid (`unhex32` lowercase hex, `1..=MAX_CAS_INDEX_BYTES`, `1..=16` plain `https://` URLs with non-empty host and no credentials/control chars).
- On install/upgrade, `opifexd` indexes local seeds — the prior release's cached `.insula` in `dl/` plus regular non-symlink files inside the currently installed package tree (`apps/<id>` or `runtimes/<id>`, bounded file count `4096` and cumulative scan budget `512 MiB`) — reassembles the target `.insula` into an `O_EXCL` `0600` temp file fetching only missing chunks via `opifex-fetch`, verifies full-archive size and `SHA-256`, and falls back cleanly to full `urls` only if CAS mirrors fail. A local root-only CAS chunk cache (`$OPIFEX_STATE/cas`, `0700`) is bounded incrementally to `128 MiB`.

---

## 6. Security & Corruption Invariants

1. **Zero trust in network, mirrors, and local seeds:** Every local seed chunk read from active Slot A or an installed app tree is re-hashed (`SHA-256`) before emission into the target. Any bitrot, truncation, or seed mismatch increments `seed_corrupt_fallbacks` and automatically falls back to remote fetch in `opifexd` (or offline `--rootfs-cas-store` when populated in `atrium-liveupd`; an incomplete staged store aborts cleanly before touching `/boot/nextboot.conf`).
2. **Fail closed:** Mismatched chunk sizes, oversized wire streams, decompression bombs, `openat(..., O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK)` symlink/FIFO refusals, or target SHA-256 mismatches abort staging before touching `/boot/nextboot.conf` or `opifexd`'s installed archive.
3. **Hostile path and privilege isolation:** `opifex-fetch` holds only `net-fetch` and has no filesystem authority over target slots or `/boot`; `atrium-liveupd` executes no network requests; `StageOs` enforces `uid == 0`.
