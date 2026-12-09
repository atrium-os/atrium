# Tessera Full Disk Encryption (FDE)

**Status:** Accepted 2026-12-08 (completes [tpm-boot.md](tpm-boot.md) P7 and [tessera-encryption.md](tessera-encryption.md) §11).
**Scope:** Native Sealed Tessera full disk encryption for `/` and `/var` (`atrium-data`), TPM 2.0 salted-CFB unattended and Boot-PIN unlock, Tier N passphrase unlock, mandatory 6×5 recovery keys, PCR 11 post-loader sealing, `arcad` machine-store binding, hardened read-only UFS `/boot`, A/B OS upgrades on sealed slots, and Conditor fresh-install provisioning.
**Related:** [tessera-encryption.md](tessera-encryption.md), [tpm-boot.md](tpm-boot.md), [conditor.md](conditor.md), [bootless-updates.md](bootless-updates.md), [arca.md](arca.md), [atrium-zram-v2.md](atrium-zram-v2.md).

---

## 1. Design Summary

1. **Native Sealed Tessera, never GELI:** Internal system partitions (`/`, A/B root slots, and `/var` `atrium-data`) use `TESSERA_INCOMPAT_SEALED` (**XAES-256-GCM** default, **XChaCha20-Poly1305** fallback, HMAC-SHA-256 superblock, Merkle-by-tag B+trees, hash-chained journal). Unlike GELI AES-XTS, every metadata block, inode, pack front, and blob is AEAD-authenticated before decoding, closing offline Evil Maid modification of userspace binaries and `/etc`.
2. **Zero double encryption for persona data:** `/` and `/var` carry `TESSERA_INCOMPAT_SEALED | TESSERA_INCOMPAT_KEY_GROUPS`. System files and all volume-level B+tree metadata (including inode sizes, timestamps, owners, and modes) are sealed under the volume key `VK`; persona home folders and app overlays remain sealed once under their persona group key `GK` (`EACCES` even to `root` until login).
3. **Unified hardened UFS `/boot`:** All FDE topologies (UEFI A/B, UEFI single-root FDE, Legacy BIOS) place `/boot` on a dedicated 512 MiB `UfsBoot` partition formatted with plain `newfs` (**no `-U` Soft Updates, no `-j`**), mounted **`ro,noatime`** by default, with `entropy_boot_file="NO"`, `background_fsck="NO"`, `fsck_y_enable="YES"`, and an RAII `rw,sync,noatime` remount window with dual `.bak` files for `atrium-liveupd` and `atrium-fde`. Every kernel and kmod in `/boot` is SHA-256 verified against the `"boot"`-key-signed `boot.manifest` (PCR 9); `fde.hdr` and `fde.hwm` are HMAC-authenticated under `FDE_MK`.
4. **Unlock posture by hardware tier ([tpm-boot.md](tpm-boot.md) §3):**
   - **Tier T / M (TPM 2.0):** Unattended TPM2 `PolicyAuthorize` to `vestibulum` by default, or opt-in **TPM2 + Boot PIN** (`PolicyAuthorize` + `PolicyAuthValue`). User files remain locked behind `vestibulum` login passcode + TPM.
   - **Tier N (No TPM / Legacy BIOS / known-bad TPM):** Opt-in pre-boot **Passphrase** (`Argon2id` + `XChaCha20-Poly1305` in loader; no plaintext keyfile on `/boot`).
   - **Mandatory FDE Recovery Key:** Every FDE install generates a 128-bit **6×5 Crockford base-32** recovery key (`XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`, Type 3 slot) confirmed during Conditor setup.
5. **Fresh install only for v1:** Conditor formats `/` and `/var` sealed from sector zero so no plaintext ever lands on SSD flash. Live in-place conversion is out of scope for v1.

---

## 2. Key Hierarchy

A single 32-byte random **Machine FDE Master Key (`FDE_MK`)** with 16-byte random `fde_key_id` is unlocked once in the loader and derives all subkeys via RFC 5869 `HKDF-SHA-256`:

```text
FDE_MK (32 B random, fde_key_id[16])
 ├─ K_fde_hdr   = HKDF-SHA-256(salt="atrium-fde-v1", ikm=FDE_MK, info="hdr" || fde_key_id[16])
 ├─ K_fde_check = HKDF-SHA-256(salt="atrium-fde-v1", ikm=FDE_MK, info="check" || fde_key_id[16])
 │    └─ fde_check = HMAC-SHA-256(K_fde_check, "atrium-fde-check/v1")   [32 B]
 ├─ K_arca_bind = HKDF-SHA-256(salt="atrium-fde-v1", ikm=FDE_MK, info="arca-bind" || fde_key_id[16])
 └─ VK(role, uuid) = HKDF-SHA-256(salt="atrium-fde-vk/v1", ikm=FDE_MK, info=role_ascii || volume_uuid[16])
```

Canonical `role` enum and `role_ascii` strings:

| `role` byte | `role_ascii` | Partition |
|---|---|---|
| `1` | `"root"` | Single-root `/` |
| `2` | `"root-a"` | A/B Slot A `/` |
| `3` | `"root-b"` | A/B Slot B `/` |
| `4` | `"data"` | Persistent `/var` (`atrium-data`) |

`VK(role, uuid)` is derived strictly inside the kernel (or inside `conditord` during fresh install formatting) and is never written to `/boot`.

---

## 3. On-Disk & Wire Formats (Frozen)

All multi-byte integers in `ATRMFDE1`, `ATRMHWM1`, and `TESSFDE1` are **little-endian**.

### 3.1 `/boot/fde.hdr` (+ `/boot/fde.hdr.bak`) — `ATRMFDE1` (Fixed 6,576 Bytes)

Maximum accepted read size: `16,384` bytes; canonical serialized size: **6,576 bytes**.

| Offset | Size | Field | Notes |
|---|---|---|---|
| `0` | `8` | `magic` | `"ATRMFDE1"` |
| `8` | `4` | `version` | `1` |
| `12` | `4` | `flags` | `FDE_HDR_ROOT_REQUIRED = 1<<0`, `FDE_HDR_TPM_PINNED = 1<<1`, `FDE_HDR_HAS_NV_HWM = 1<<2` |
| `16` | `16` | `fde_key_id` | Random 16-byte ID |
| `32` | `32` | `fde_check` | `HMAC-SHA-256(K_fde_check, "atrium-fde-check/v1")` |
| `64` | `4` | `tpm_nv_index` | `0x01800041` when `HAS_NV_HWM`, else `0` |
| `68` | `1` | `enc_suite` | `1 = XAES-256-GCM`, `2 = XChaCha20-Poly1305` |
| `69` | `3` | `pad` | Zero |
| `72` | `32` | `srk_pub_x` | Pinned P-256 SRK X coordinate (when `TPM_PINNED`) |
| `104` | `32` | `srk_pub_y` | Pinned P-256 SRK Y coordinate (when `TPM_PINNED`) |
| `136` | `1` | `nvols` | `1..=4` |
| `137` | `1` | `nslots` | `1..=8` |
| `138` | `6` | `reserved` | Zero |
| `144` | `256` | `vols[4]` | 4 × 64-byte `FdeVolumeEntry` |
| `400` | `6144` | `slots[8]` | 8 × 768-byte `FdeKeySlot` |
| `6544` | `32` | `hdr_mac` | `HMAC-SHA-256(K_fde_hdr, bytes[0..6544])` |

Each `FdeVolumeEntry` (64 bytes):
- `role: u8` (`1..=4`), `pad[3]`, `uuid[16]`, `key_id[16]`, `gpt_label[28]` (NUL-padded).

Each `FdeKeySlot` (768 bytes):
- `slot_type: u8` (`0=unused`, `1=passphrase`, `2=tpm2`, `3=recovery`)
- `kdf_alg: u8` (`0=none`, `1=argon2id`)
- `slot_flags: u16` (`TPM_PIN_REQUIRED = 1<<0`, `TPM_PCR7_BOUND = 1<<1`)
- `argon2_mem_kib: u32` (enforced `16384..=262144`), `argon2_time: u32` (enforced `1..=16`), `argon2_lanes: u32` (enforced `1`)
- `salt[16]`
- `wrapped_key[72]`: `nonce[24] || ct[32] || tag[16]` (`XChaCha20-Poly1305` over `FDE_MK` with `AAD = "atrium-fde-slot/v1" || fde_key_id[16] || slot_type`)
- `tpm_pub_len: u16` (`<= 256`), `tpm_priv_len: u16` (`<= 256`), `tpm_policy_ref_len: u8` (`<= 32`), `pad[3]`
- `tpm_policy_ref[32]` (`"atrium-fde-v1"` zero-padded)
- `tpm_pub[256]`, `tpm_priv[256]` (TPM `TPM2B_PUBLIC` / `TPM2B_PRIVATE`)
- `reserved[112]` (zero)

**Security invariant:** The loader parses bounds before unlocking, and **must** verify both `fde_check` and `hdr_mac` in constant time **after** unlocking `FDE_MK` before trusting `flags`, `tpm_nv_index`, `nvols`, or any `vols[]` entry.

### 3.2 `/boot/fde.hwm` (+ `/boot/fde.hwm.bak`) — `ATRMHWM1` (Fixed 128 Bytes)

| Offset | Size | Field | Notes |
|---|---|---|---|
| `0` | `8` | `magic` | `"ATRMHWM1"` |
| `8` | `4` | `version` | `1` |
| `12` | `4` | `pad` | `0` |
| `16` | `16` | `fde_key_id` | Must match `fde.hdr` |
| `32` | `8` | `nv_counter` | Expected TPM NV counter `>= TPM2_NV_Read(0x01800041)` |
| `40` | `8` | `gen_root` | Minimum accepted superblock generation for `root` |
| `48` | `8` | `gen_root_a` | Minimum accepted superblock generation for `root-a` |
| `56` | `8` | `gen_root_b` | Minimum accepted superblock generation for `root-b` |
| `64` | `8` | `gen_data` | Minimum accepted superblock generation for `data` |
| `72` | `24` | `reserved` | Zero |
| `96` | `32` | `hwm_mac` | `HMAC-SHA-256(K_fde_hdr, "atrium-fde-hwm/v1" || bytes[0..96])` |

### 3.3 `MODINFOMD_KEYBUF` Handoff — `TESSFDE1` (264 Bytes)

In `freebsd-src/usr/src/sys/crypto/intake.h`, `KEYBUF_TYPE_TESSERA_FDE = 2` stores `struct tessera_fde_keybuf` inside `kb_ents[i].ke_data` (`MAX_KEY_BYTES = 512`):

- `magic[8]` = `"TESSFDE1"`, `version: u32 = 1`, `flags: u32`:
  - `TESSERA_FDE_KBUF_ROOT_REQUIRED = 1<<0`
  - `TESSERA_FDE_KBUF_RECOVERED     = 1<<1`
  - `TESSERA_FDE_KBUF_TPM_UNLOCKED  = 1<<2`
  - `TESSERA_FDE_KBUF_TPM_PIN       = 1<<3`
- `fde_key_id[16]`, `fde_mk[32]`, `enc_suite: u8`, `nvols: u8`, `pad[6]`
- `vols[4]` (4 × 48 B = 192 B): `{ role: u8, pad[7], uuid[16], key_id[16], high_water: u64 }`

Immediately on ingestion at `SI_SUB_MOUNT_ROOT`, `tessera_keyring.c` copies `FDE_MK` and derived `VK`s into non-paged `M_TESSERA_KEYS`, wipes `kb_ents[i].ke_data` with `explicit_bzero`, and sets `ke_type = KEYBUF_TYPE_NONE`.

---

## 4. PCR 11 State Machine & TPM Bus Protection

### 4.1 PCR 11 Contract (Zero-Reseal A/B Updates)

- Before FDE unlock: `PCR 11 == 0^32`.
- In `stand/efi/loader/main.c`, `efi_atrium_secure_boot_init()` stays in `main()`, while `atrium_boot_init()` (manifest + PCR 9) and `atrium_fde_unlock()` are deferred into `atrium_efi_autoload()` after Lua parses `loader.conf`, `loader.conf.d/atrium-ab.conf`, and `nextboot.conf`. An idempotency guard (`fde_unlock_done`) prevents double PCR 11 extension on retried `boot`.
- FDE TPM2 objects bind `boot.policy` (`ATRMBPL2`, signed by offline `"boot"` key) over `PCR [4, (7 if SecureBoot), 9, 11 = 0^32]` with `policyRef = "atrium-fde-v1"` (+ `PolicyAuthValue` if `TPM_PIN_REQUIRED`). `atrium_fde.c` checks the per-slot `/boot/<kernel>/boot.policy` first (using a validated canonical slot token matching `[A-Za-z0-9._-]+`), falling back to `/boot/boot.policy`, so A/B fallback boots unseal without TPM resealing even when top-level `/boot/boot.policy` belongs to a failed trial slot.
- Unconditionally before `ExitBootServices`, `loader_lua.efi` extends **PCR 11** via `EFI_TCG2_PROTOCOL.HashLogExtendEvent` with the exact ASCII string (no NUL):
  - `"atrium-fde-post-loader/1:tpm-sealed"`
  - `"atrium-fde-post-loader/1:passphrase"`
  - `"atrium-fde-post-loader/1:recovery"`
  - `"atrium-fde-post-loader/1:none"`
- Once PCR 11 is extended, no post-loader kernel/root code can re-unseal `FDE_MK` from the TPM.
- Because PCR 11 carries only the machine-independent posture string, `"boot"`-key `ATRMBPL2` policies (`boot.policy` and `boot-post.policy`) remain release-wide and require zero local TPM resealing across A/B updates.

### 4.2 `arcad` `machine.tpm` Binding Against Evil-FDE-Slot Forgery

On a TPM machine with empty owner auth, an offline attacker could forge their own TPM2 slot sealing `evil_FDE_MK` to the same release `boot.policy`, boot an evil sealed root, and achieve `PCR 11 = "atrium-fde-post-loader/1:tpm-sealed"`. To stop that attacker from unsealing `arcad`'s `machine.tpm`:

1. `machine.tpm` sits inside sealed `/var` (`TesseraData`).
2. `machine.tpm`'s TPM policy combines `PolicyAuthorize(boot-post.policy)` **AND** `PolicyAuthValue(K_arca_bind)`.
3. When `ARCA_BOOT_POLICY` is unset, `arcad` queries FreeBSD's `kern.bootfile` sysctl, validates a regular non-symlink slot path under `ARCA_BOOT_DIR` (default `/boot`), and auto-discovers `<slot_dir>/boot-post.policy` + `<slot_dir>/boot.manifest(.sig)` (falling back to top-level `<boot_dir>/*`) alongside `/etc/atrium/opifex/root.toml` (fallback `<boot_dir>/root.toml`), keeping `machine.tpm` unseal seamless across Slot A, Slot B, and unattended fallback rollbacks.
4. `arcad` retrieves `K_arca_bind` from `/dev/tesserakeys` (`TKEY_FDE_GET_ARCA_BIND`, restricted to `allow.tessera_keys`). An `evil_FDE_MK` yields the wrong `K_arca_bind` and fails TPM unseal with `TPM_RC_AUTH_FAIL`.

### 4.3 Loader Salted AES-128-CFB TPM Session

To defeat SPI/LPC bus sniffing of `FDE_MK` and Boot PINs during `loader_lua.efi`:
1. `TPM2_CreatePrimary` recreates the fixed P-256 SRK and compares `(Q.x, Q.y)` in constant time against pinned `(srk_pub_x, srk_pub_y)` in `/boot/fde.hdr`.
2. Loader collects entropy from `EFI_RNG_PROTOCOL`, `TPM2_GetRandom`, and CPU `RNDR`/`RDRAND` (failing closed if none).
3. Loader generates an ephemeral P-256 keypair via BearSSL (`br_ec_p256_m31`), computes `KDFe(SHA-256, Z, "SECRET", Q_e.x, Q_srk.x)`, and opens a salted `TPM_SE_POLICY` session with `symmetric = AES-128-CFB`, `authHash = SHA-256`.
4. `PolicyAuthValue` (Boot PIN) uses `TPMA_SESSION_DECRYPT`; `TPM2_Unseal` uses `TPMA_SESSION_ENCRYPT` and decrypts the sealed `FDE_MK` with `KDFa` + BearSSL `br_aes_ct` CFB.
5. All transient TPM handles (`SRK`, external key, loaded object, session) are flushed with `TPM2_FlushContext` on every success and error exit path.

---

## 5. Hardened UFS `/boot` & A/B Sealed Updates

- **Formatting & mounting:** `UfsBoot` is formatted with plain `/sbin/newfs` (NO `-U` Soft Updates, NO `-j` SU+J). Target `/etc/fstab` mounts `/boot` as `ro,noatime`. Target `/etc/rc.conf` sets `entropy_boot_file="NO"`, `background_fsck="NO"`, `fsck_y_enable="YES"`.
- **RAII write window (`BootRwGuard`):** Only `atrium-liveupd` and `atrium-fde` remount `/boot` writable (`mount -u -o rw,sync,noatime /boot`), write atomic temp + `fsync` + dual `.bak` + `rename` + `fsync(dir)`, then `sync` and remount `ro,noatime` on drop.
- **A/B Slot B staging under FDE:** `atrium-liveupd stage-ab` refuses `--kexec` when FDE is active (`RefusedFdeRequiresColdReboot`), formats inactive Slot B sealed via `TKEY_FORMAT_FDE_SLOT` (in-kernel derivation from `FDE_MK`), populates and SHA-256 verifies the staged rootfs tree (or accepts `--fde-slot-rootfs` for an already populated sealed slot), updates `/boot/fde.hdr` (+ `.bak`) with the Slot B binding while retaining Slot A for auto-rollback, and co-stages `boot.policy` + `boot-post.policy` into both `<staging_dir>` (`kernel.<slot>/`) and top-level `/boot/`. `sig::ensure_owned_dir` skips redundant `chmod(2)` on existing directories matching permissions so staging does not fail with `EROFS` before `BootRwGuard` acquires `/boot`.
- **Privilege-separated trial commit & rollback:** `etc/rc.d/atrium-ab-commit` runs `atrium-liveupd commit-ab --skip-fde-hwm` before `LOGIN`; on trial health-check failure, it clears `nextboot.conf` without promoting `loader.conf.d/atrium-ab.conf` or creating `/var/db/atrium/liveupd-fde-hwm-pending`, so neither `fde.hwm` nor TPM NV `0x01800041` is bumped and the next cold boot rolls back unattended to the fallback slot via `/boot/<fallback_slot>/boot.policy`. On health pass, `atrium-ab-commit` creates `0600 root:wheel` `/var/db/atrium/liveupd-fde-hwm-pending` and runs privilege-separated `u_liveupd` `atrium-liveupd commit-fde-hwm --boot-dir <tmp> --bump-nv` via `arcad`, atomically updating `/boot/fde.hdr`, `/boot/fde.hwm` (+ `.bak`), and TPM NV `0x01800041` idempotently.

---

## 6. Threat Model & Adversarial Review Summary

| Threat | Mitigation |
|---|---|
| Offline Evil Maid edit of `/`, `/var`, or binaries/configs | `TESSERA_INCOMPAT_SEALED` AEAD + Merkle-by-tag verifies every block before decode. |
| Offline edit to `/boot` (`loader.conf`, `vfs.root.mountfrom`, `fde.hdr` deletion) | `atrium.fde.*` forbidden in `loader.conf`; `fde.hdr` verified by `hdr_mac`; loader binds `FDE_FLAG_ROOT_REQUIRED` + UUIDs into `KEYBUF`; kernel refuses unsealed/wrong-UUID `/` with no `mountroot>` fallback; PCR 11 enforces `machine.tpm` consistency. |
| Empty-owner-auth TPM evil FDE slot forgery | `machine.tpm` requires `PolicyAuthValue(K_arca_bind)` derived from legitimate `FDE_MK`. |
| SPI/LPC bus sniffing of `FDE_MK` or Boot PIN | SRK-pinned salted ECDH AES-128-CFB `TPM2_Unseal` / `PolicyAuthValue` in `loader_lua.efi`. |
| Post-boot `/dev/tpm0` or `MODINFOMD_KEYBUF` secret extraction | Loader wipes key buffers before `ExitBootServices` and caps PCR 11; kernel wipes `MODINFOMD_KEYBUF` immediately at `SI_SUB_MOUNT_ROOT`. |
| Whole-disk / `/boot/fde.hwm` rollback | TPM NV counter `0x01800041` + `hwm_mac` + kernel `ESTALE` refusal below `high_water`. |
| `kexec` or crash dump key bypass | `--kexec` refused when FDE active; `dumpdev="NO"` enforced. |
| UFS `/boot` `fsck` corruption on power cut | Plain UFS (no `-U`), default `ro,noatime`, `entropy_boot_file="NO"`, `rw,sync` updates, dual `.bak`, `fsck_y_enable="YES"`. |

---

## 7. As-Built Verification

| Gate / Suite | Scope | Result |
|---|---|---|
| `arca/arcad` `cargo test` | Machine/user TPM binding, `parse_boot_slot_dir`, `discover_slot_boot_files` symlink/traversal guards, FDE IPC | **PASS** (18 lib unit + all integration tests) |
| `scripts/tessera-fde-vm-check.sh` | `arm64` HVF `loader_lua.efi` passphrase & 6×5 recovery unlock, plain `ro,noatime` UFS `/boot`, dirty `/boot` auto-`fsck -y`, `TKEY_FDE_EXPORT_ONCE`, tampered header fail-closed | **12/12 PASS** |
| `scripts/tessera-fde-tpm-vm-check.sh` | `amd64` OVMF-SB + TPM2 salted-CFB unseal, Boot PIN, `arcad` `PolicyAuthorize` + `K_arca_bind`, PCR 11 lockout | **14/14 PASS** |
| `scripts/installer-fde-vm-check.sh` | `amd64` OVMF-SB Conditor live installer (`xchacha` & `FDE_SUITE=xaes` XAES-256-GCM) -> OOBE `FDE_IMPORT` -> `TKEY_FORMAT_FDE_SLOT` -> `atrium-liveupd` | **12/12 PASS** (`xchacha` & `xaes`) |
| `scripts/installer-fde-tpm-ab-vm-check.sh` | `amd64` OVMF-SB + TPM2 Tier T Conditor A/B install -> `arcad` slot auto-discovery -> Slot B unattended cold boot without reseal -> `atrium-ab-commit` NV HWM bump `1 -> 2` -> failed Slot A trial non-bump -> unattended Slot B fallback rollback | **14/14 PASS** |
| `hostkey-r9700` native `x86_64` KVM + E2 OCF / E3 Sealed CAS fast paths | Intel i9-9900K KVM (`ATRIUM-NODEBUG`, `ossl0` + `aesni0`): `XAES-256-GCM` passphrase & 6×5 recovery boot, `tunefs` `su=0`/`no journal`, `TKEY_FDE_EXPORT_ONCE` `EALREADY`, tampered header halt, plus matched 3-arm I/O benchmarks: E2 (`tessera_crypt_ocf.c` `CSP_F_SEPARATE_OUTPUT` + stack `cryptop` + sync wait: `sealed-xaes` write `1825.21 MiB/s`) + E3 (`tessera_fs.c` `key_group == 0` Tier A/B/C CAS pack cache, reusable `tmp_->read_scratch`, and direct Tier C slice reads: `sealed-xaes` cold 4K randread `39,059.8 IOPS` = **100.7%** of plain `38,777.7 IOPS`, warm seqread `28,011.65 MiB/s`, cold seqread `2,585.20 MiB/s`; `sealed-xchacha` cold 4K randread `46,175.7 IOPS` = **119.1%**) | **PASS** (`arm64` FDE **12/12**, `arm64` keygroups **13/13**, `xaes` installer **12/12**) |
| `scripts/licence-audit.py` | `atrium-fde`, `atrium-liveupd`, `arca/arcad`, `arca/atrium-tpm`, `conditor` | **0 failing** across all lockfiles |
