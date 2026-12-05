# Bootless Kernel & Kmod Live Updates (KLP)

**Status:** spec, 2026-12-05
**Target:** FreeBSD 16.0-CURRENT (`arm64` / `aarch64`, `ATRIUM` / `ATRIUM-NODEBUG`)
**License:** BSD-2-Clause (kernel C/asm) and MIT / BSD-2-Clause (Rust tools and `atrium-ksig`)
**Frozen headers:**
- `freebsd-src/usr/src/sys/sys/klp.h`
- `freebsd-src/usr/src/sys/arm64/include/klp_machdep.h`

---

## 1. Purpose and Scope

Atrium separates full OS image upgrades (reboot into a new A/B root) from targeted, zero-reboot security and bugfix updates for the running FreeBSD kernel (`kernel`) and core kernel modules (`tessera_fs.ko`). **Bootless updates (KLP)** allow signed, function-level replacements to be loaded into the live kernel without tearing down active user sessions, jails, or filesystems.

### Design boundaries (fail-closed)
- **Function-body updates only.** Any patch that changes struct/union/enum layout, global ABI, or function signatures is rejected at build time by the DWARF ABI safety guard and must ship as a full reboot update.
- **No GPL or CDDL code.** The entire stack—kernel core, `arm64` backend, in-kernel signature verifier (`atrium-ksig`), host patch builder (`atrium-klp`), and guest CLI (`klpctl`)—is clean-room BSD-2-Clause / MIT.
- **Hostile-input posture.** `/dev/klp` is root-only (`0600`, `PRIV_KLD_LOAD`, never exposed inside jails), all buffers and timeouts are strictly bounded, and signature verification fails closed (`EACCES`) when `kern.klp.require_sig=1`.

---

## 2. Architecture Overview

1. **Build-time preparation (`sys/conf/kern.mk`, `sys/conf/kmod.mk`, `ldscript.arm64`, `atrium-tessera/kmod`):**
   - Kernel and kmod objects compile with `-fpatchable-function-entry=2,0` (two 4-byte `nop` slots at function entry) and link with `--build-id=sha1` so each binary carries a runtime-inspectable `NT_GNU_BUILD_ID`.
   - `kernel` reserves a 64 KiB `.klp_stub_pool` `RX` section adjacent to `.text` (within ±128 MiB for direct `B <imm26>` branches). `tessera_fs.ko` reserves a 16 KiB `.klp_stub_pool` `RX` section alongside its `.text`.
2. **Host patch generation (`atrium-klp build` & `atrium-klp sign`):**
   - Compares baseline and patched `.o` sections (`-ffunction-sections -fdata-sections -gdwarf-4`).
   - Enforces the DWARF struct/ABI layout guard (`gimli`) and unpatchable denylist / `.klp.nopatch` checks.
   - Emits a `.klp.ko` ELF containing replacement code/rodata, `.klp.funcs`, and `.klp.reloc`.
   - Wraps the `.klp.ko` digest and target `NT_GNU_BUILD_ID` in a signed `atrium-klp-sig/1` envelope using an Opifex `"boot"` P-256 ECDSA key.
3. **In-kernel trust gate (`atrium-ksig` / `atrium_ksig.ko`):**
   - Registers a `klp_verify_fn_t` callback with `kern_klp.c` via `klp_register_verifier()`.
   - Verifies `atrium-klp-sig/1` envelopes using pinned `"boot"` public keys, exact `target_name` + `NT_GNU_BUILD_ID` binding, `SHA-256` payload digest, and strictly monotonic `patch_epoch > min_epoch`.
4. **Kernel live-patch engine (`sys/kern/kern_klp.c` + `sys/arm64/arm64/klp_machdep.c`):**
   - Loads `.klp.ko`, resolves `.klp.reloc` against the target `linker_file`, validates callsites, allocates BTI/PAC-safe veneers in `.klp_stub_pool`, patches callsites with a single atomic 32-bit `B <veneer>`, and transitions threads across universes (`td_klp_universe`) using hybrid `stack_save_td(9)` inspection plus `TDA_KLP` ASTs on `userret`.

---

## 3. Frozen Binary & ABI Contracts

### 3.1 `.klp.ko` ELF Sections (`sys/sys/klp.h`)

`.klp.ko` is emitted as an `ET_DYN` (`EM_AARCH64`) ELF image with `4096`-byte aligned `PT_LOAD` segments (`RX` code, `RO` rodata, `RW` data/bss) where `base_vaddr = trunc_page(segs[0].p_vaddr)` (typically `0`). `kern_klp.c` maps the image at `load_base` with strict W^X protections and resolves image-relative offsets (`vaddr - base_vaddr`) against `load_base`.

| Section | Macro | Contents |
|---|---|---|
| `.klp.funcs` | `KLP_FUNCS_SEC` | Array of `struct klp_func_desc` |
| `.klp.reloc` | `KLP_RELOC_SEC` | Array of `struct klp_reloc_desc` |
| `.klp.name` | `KLP_NAME_SEC` | Optional NUL-terminated patch name (`1..63` chars, `[a-zA-Z0-9._:-]`) |
| `.klp.nopatch` | `KLP_NOPATCH_SEC` | Code/data excluded from live patching |
| `.klp_stub_pool` | `KLP_STUB_POOL_SEC` | Pre-reserved `RX` veneer pool within ±128 MiB of target `.text` |

#### `struct klp_func_desc` (240 bytes, 8-byte aligned)

```c
#define KLP_FUNC_DESC_MAGIC     0x4b4c5046U /* "KLPF" */
#define KLP_FUNC_DESC_VERSION   1U
#define KLP_OBJ_NAME_MAX        64
#define KLP_SYM_NAME_MAX        128

struct klp_func_desc {
    uint32_t magic;            /* 0x4b4c5046 ("KLPF") */
    uint32_t version;          /* 1 */
    char     target_obj[64];   /* NUL-terminated: "kernel" or "tessera_fs.ko" */
    char     old_name[128];    /* NUL-terminated original symbol name */
    uint64_t old_sympos;       /* 0 for unique/global, >=1 for static disambiguation */
    uint64_t new_addr;         /* image-relative offset (func_vaddr - base_vaddr) */
    uint64_t old_size;         /* expected byte size of original function */
    uint64_t new_size;         /* byte size of replacement function */
    uint32_t flags;            /* must be 0 */
    uint32_t reserved;         /* must be 0 */
} __aligned(8);
```

#### `struct klp_reloc_desc` (224 bytes, 8-byte aligned)

```c
struct klp_reloc_desc {
    char     target_obj[64];   /* NUL-terminated: "kernel" or module name */
    char     sym_name[128];    /* NUL-terminated target symbol name */
    uint64_t sympos;           /* 0 for unique/global, >=1 for static disambiguation */
    uint64_t patch_offset;     /* image-relative offset (vaddr - base_vaddr) */
    int64_t  addend;           /* ELF addend */
    uint32_t reloc_type;       /* ELF relocation type (e.g. R_AARCH64_*) */
    uint32_t reserved;         /* must be 0 */
} __aligned(8);
```

Validation rules enforced by `kern_klp.c`:
- `magic == KLP_FUNC_DESC_MAGIC` and `version == KLP_FUNC_DESC_VERSION`.
- `flags == 0` and `reserved == 0`.
- All fixed character buffers (`target_obj`, `old_name`, `sym_name`) must be NUL-terminated within bounds.
- Patch naming: if `.klp.name` (`KLP_NAME_SEC`) is present, it must contain a NUL-terminated string (`1..63` chars) matching `[a-zA-Z0-9._:-]`; if absent, `kern_klp.c` defaults `patch->name` to `target_obj`.
- Section sizes must be exact multiples of their descriptor struct sizes (`>= 1` entry in `.klp.funcs`).

---

### 3.2 `/dev/klp` Device and Ioctl Interface (`sys/sys/klp.h`)

- **Device node:** `/dev/klp`, mode `0600` (`root:wheel`), guarded by `priv_check(td, PRIV_KLD_LOAD)`. Never exposed inside jail devfs rulesets.
- **Bounds:**
  - `KLP_MAX_ELF_SIZE` = `16 * 1024 * 1024` (16 MiB)
  - `KLP_MAX_SIG_SIZE` = `4096` bytes
  - `KLP_TIMEOUT_MIN_MS` = `100`
  - `KLP_TIMEOUT_MAX_MS` = `60000`
  - `KLP_TIMEOUT_DEFAULT_MS` = `15000`
  - `KLP_PATCH_NAME_MAX` = `64`
  - Note: `timeout_ms == 0` selects `KLP_TIMEOUT_DEFAULT_MS`; non-zero values outside `[KLP_TIMEOUT_MIN_MS, KLP_TIMEOUT_MAX_MS]` are clamped or rejected consistently (requests are bounded before any wait loop).
- `flags != 0` in `klp_ioc_apply` or `klp_ioc_revert` must be rejected with `EINVAL`.
- `struct klp_ioc_status` is `104` bytes on 64-bit (`LP64`, including 4 bytes of trailing padding at offsets `100..104`). `kern_klp.c` must zero-initialize the entire struct before `copyout()` so no kernel stack bytes leak.

```c
struct klp_ioc_apply {
    const void *elf_ptr;
    size_t      elf_len;
    const void *sig_ptr;
    size_t      sig_len;
    uint32_t    timeout_ms;
    uint32_t    flags;
};

struct klp_ioc_revert {
    char     name[64];
    uint32_t timeout_ms;
    uint32_t flags;
};

struct klp_ioc_status {
    uint64_t min_epoch;
    uint64_t active_epoch;
    uint32_t active_count;
    uint32_t transitions_ok;
    uint32_t transitions_timeout;
    uint32_t require_sig;
    uint32_t verifier_registered;
    char     active_name[64];
};

#define KLP_IOC_APPLY   _IOW('K', 1, struct klp_ioc_apply)
#define KLP_IOC_REVERT  _IOW('K', 2, struct klp_ioc_revert)
#define KLP_IOC_STATUS  _IOR('K', 3, struct klp_ioc_status)
```

Error semantics:
- `EPERM`: caller lacks `PRIV_KLD_LOAD`.
- `EACCES`: `require_sig == 1` and either no verifier is registered or signature/epoch/build-id verification failed.
- `EINVAL`: malformed ELF, invalid `.klp.funcs` / `.klp.reloc`, denylisted/nopatch function, invalid callsite instructions, or out-of-range buffer lengths.
- `EBUSY`: consistency transition failed to converge within `timeout_ms` (all callsites are automatically reverted).
- `EEXIST` / `ENOENT`: duplicate active patch name / unknown revert target.

---

### 3.3 In-Kernel Verifier C-ABI (`sys/sys/klp.h`, `#ifdef _KERNEL`)

```c
typedef int (*klp_verify_fn_t)(const uint8_t *elf, size_t elf_len,
    const uint8_t *sig, size_t sig_len, const char *target_name,
    const uint8_t *target_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch);

int klp_register_verifier(klp_verify_fn_t fn);
int klp_unregister_verifier(klp_verify_fn_t fn);
```

- Protected internally by a kernel lock in `kern_klp.c`.
- `klp_register_verifier(NULL)` returns `EINVAL`; registering when one is already active returns `EBUSY`.
- `klp_unregister_verifier(fn)` only clears the active verifier if it matches `fn` (else `EINVAL`/`ENOENT`), and cannot race with an in-flight verification call.
- **Anti-rollback:** On successful verification and patch apply, `min_epoch` advances to `*out_epoch`. `KLP_IOC_REVERT` **MUST NOT** decrement `min_epoch`.

### 3.4 Kernel Sysctls

`kern_klp.c` exposes `kern.klp.*`:
- `kern.klp.enabled` (read-only boolean/int)
- `kern.klp.min_epoch` (`uint64_t`, read-only)
- `kern.klp.active_epoch` (`uint64_t`, read-only)
- `kern.klp.active_count` (`uint32_t`, read-only)
- `kern.klp.transitions_ok` (`uint32_t`, read-only)
- `kern.klp.transitions_timeout` (`uint32_t`, read-only)
- `kern.klp.require_sig` (`uint32_t`, default `1`; writable only when `securelevel <= 0`)
- `kern.klp.verifier_registered` (`uint32_t`, read-only)

---

### 3.5 `arm64` Machine-Dependent Backend (`sys/arm64/include/klp_machdep.h`, `#ifdef _KERNEL`)

```c
struct linker_file;
struct thread;

#define KLP_UNIVERSE_SETTLED 0xffU

int  klp_md_register_pool(struct linker_file *target_lf,
         uintptr_t pool_start, uintptr_t pool_end);
void klp_md_unregister_pool(struct linker_file *target_lf);
int  klp_md_validate_site(uintptr_t func_addr);
int  klp_md_alloc_veneer(struct linker_file *target_lf, uintptr_t old_addr,
         uintptr_t new_addr, uint8_t target_universe, uintptr_t *out_veneer);
int  klp_md_alloc_veneer_ex(struct linker_file *target_lf, uintptr_t old_addr,
         uintptr_t new_addr, uintptr_t fallback_addr, uint8_t target_universe,
         uintptr_t *out_veneer);
int  klp_md_patch_callsite(uintptr_t old_addr, uintptr_t veneer_addr);
int  klp_md_restore_callsite(uintptr_t old_addr);
void klp_md_free_veneer(struct linker_file *target_lf, uintptr_t veneer_addr);
void klp_md_sync_cpus(void);
int  klp_md_check_thread_stack(struct thread *td, const uintptr_t *starts,
         const uintptr_t *ends, size_t count);
```

#### ARMv8 CMODX, BTI, PAC, and W^X Invariants
1. **Patchable prologue:** With `-mbranch-protection=standard -fpatchable-function-entry=2,0`, Clang places `bti c` (`0xd503245f`) at `+0` when indirect-call landing protection applies, followed by two `nop` instructions (`0xd503201f`) at `+4` and `+8` (or `nop; nop` at `+0`, `+4` on internal/leaf functions). `klp_md_validate_site()` inspects the exact instructions at `func_addr`, accepts only the recognized patchable prologue layouts, and fails closed (`EINVAL`) on anything else.
2. **Single-word CMODX safety:** Live text patching **never** modifies more than a single 4-byte aligned instruction word: replacing one `nop` slot (`0xd503201f`)—or swapping an active `B <veneer1>` to `B <veneer2>` during cumulative replacement or rollback—with an unconditional direct branch `B <imm26>` (`0x14000000 | ((off >> 2) & 0x03ffffff)`) to the veneer in `.klp_stub_pool`, verifying `-(1 << 27) <= off < (1 << 27)` (±128 MiB).
3. **BTI-safe veneer dispatch & cumulative fallback:**
   - The veneer lives in `target_lf`'s `.klp_stub_pool` (`RX`), reads `curthread` via `x18` (`pcpu->pc_curthread`), loads `td->td_klp_universe`, and compares it against `target_universe`.
   - **Converted thread (`td_klp_universe == target_universe`):** loads `new_addr` into `x16` and executes `br x16` (valid for `bti c` at `new_addr`, preserves `x30`/PAC).
   - **Unconverted thread (`td_klp_universe != target_universe`):**
     - When `fallback_addr == 0` (baseline transition): executes a direct PC-relative `B <old_resume_addr>` back into the original function immediately past the patched `nop` slot. Because direct `B` leaves `PSTATE.BTYPE = 0`, landing past `bti c` never triggers a Branch Target Exception.
     - When `fallback_addr != 0` (cumulative `A -> B` replacement): branches to `fallback_addr` (`new_A` via `ldr x16; br x16` if `new_A` is a `bti c` function entry, or `veneer_A` via direct `B` inside `.klp_stub_pool`).
   - **Deferred veneer free (no UAF):** Old veneers (e.g., `veneer_A` after a cumulative swap to `veneer_B`, or after `klp_md_restore_callsite`) **must not** be freed or reused until transition convergence (or timeout rollback) has completed AND `klp_md_sync_cpus()` has flushed instruction pipelines across all CPUs.
4. **Strict W^X:** `.text` and `.klp_stub_pool` remain `RX` at all times. Writes to veneers or callsites use a temporary RW alias or serialized `pmap_change_prot` around the single target page and restore `RX` immediately—never creating an `RWX` mapping.
5. **Coherency:** Every callsite or veneer update executes `cpu_icache_sync_range` followed by `klp_md_sync_cpus()` (`smp_rendezvous` executing `isb` on every online CPU).

---

## 4. Signed Envelope Format: `atrium-klp-sig/1`

Maximum size: `4096` bytes (`KLP_MAX_SIG_SIZE`). All integer fields are **big-endian** (network byte order). Trailing bytes after `sig_der[80]` are rejected. All unused bytes in fixed-size arrays (`target_name`, `target_build_id`, `key_id`, `sig_der`) **must be zero-padded**.

| Offset | Size | Field | Constraints |
|---|---|---|---|
| `0` | `16` | `magic` | Exact ASCII bytes `"atrium-klp-sig/1"` |
| `16` | `4` | `version` | `u32`, must be `1` |
| `20` | `4` | `kind` | `u32`: `1` = `KLP`, `2` = `KMOD` |
| `24` | `8` | `patch_epoch` | `u64`: for `KLP`, must be `> min_epoch`; for `KMOD`, `>= min_epoch` |
| `32` | `2` | `target_name_len` | `u16`, `1..=64` |
| `34` | `64` | `target_name` | ASCII `[a-zA-Z0-9._-]`, zero-padded beyond `target_name_len` |
| `98` | `2` | `target_build_id_len` | `u16`, `20` (SHA-1) or `32` (SHA-256) |
| `100` | `32` | `target_build_id` | Raw `NT_GNU_BUILD_ID` bytes, zero-padded beyond `target_build_id_len` |
| `132` | `8` | `payload_len` | `u64`, `1..=16*1024*1024` |
| `140` | `32` | `payload_sha256` | `SHA-256(elf_bytes)` |
| `172` | `2` | `key_id_len` | `u16`, `1..=64` |
| `174` | `64` | `key_id` | Lowercase ASCII hex, zero-padded beyond `key_id_len` |
| `238` | `2` | `sig_der_len` | `u16`, `1..=80` |
| `240` | `80` | `sig_der` | ASN.1 DER-encoded ECDSA P-256 signature, zero-padded |

Total fixed envelope size = **`320` bytes** (`0..320`), matching big-endian canonical layout with zero unvalidated trailing bytes allowed.

### Domain-Separated Signature Digest

```text
digest = SHA256("atrium-klp-sig/1\0" || envelope[0..238])
```

- `envelope[0..238]` covers `magic` through the end of `key_id[64]` (immediately before `sig_der_len`).
- Signature verification uses pinned ECDSA P-256 `"boot"` keys (Opifex catalog `kind = "klp"` refuses `"platform"` or third-party `"publisher"` keys).

---

## 5. Hybrid Consistency Model, Lock Order, & Safety Denylist

1. **Global lock hierarchy:**
   - `kld_sx` -> `klp_sx` -> `allproc_lock` -> `PROC_LOCK` -> `thread_lock`.
   - `kern_klp.c` and `klp_machdep.c` **must never** call `linker_file_foreach()`, `linker_file_lookup_symbol()`, or `linker_find_file_by_name()` while holding `klp_sx`. Resolve target `linker_file`, symbols, build-id, and `.klp_stub_pool` bounds before acquiring `klp_sx` (or from `kld_load` / `kld_unload_try` eventhandlers, registering module stub pools via `klp_md_register_pool()` / `klp_md_unregister_pool()`).
   - Never sleep while holding `PROC_LOCK` or `thread_lock`.

2. **Universe bit (`td_klp_universe`) and fail-closed arm64 stack inspection:**
   - Active patches advance to the target universe `cur_universe ^ 1`.
   - On `KLP_IOC_APPLY` or `KLP_IOC_REVERT`, threads are marked `TDF_KLP_PENDING` with `ast_sched_locked(td, TDA_KLP)`.
   - User threads returning to userspace flip `td_klp_universe` in `subr_trap.c` (`userret`) where no kernel patched function is on the stack.
   - Non-running / sleeping threads (`thread_lock(td)` + `!TD_IS_RUNNING(td)`) are inspected via `klp_md_check_thread_stack(td, starts, ends, count)` (not raw `stack_save_td(9)`). On `arm64`, `klp_md_check_thread_stack`:
     - Checks every frame PC against all `[starts[i], ends[i])` ranges (covering `[old_start, old_end)`, `[new_start, new_end)`, and superseded veneer ranges) as well as active `.klp_stub_pool` veneer regions.
     - Explicitly recognizes `handle_el1h_sync`, `handle_el1h_irq`, `handle_el1h_fiq`, and `handle_el1h_serror` trapframes (`tf = (struct trapframe *)fp - 1`), checks both `tf->tf_elr` and `tf->tf_x[30]`, and continues unwinding from `tf->tf_x[29]`.
     - **Fails closed** (`EBUSY`, refusing conversion) if frame depth exceeds the unwind cap, an unaligned/out-of-kstack FP is encountered before `fork_trampoline` / `handle_el0_*` termination, or an unrecognized trap/exception frame is seen.
   - Once a disjoint patch settles, `kern_klp.c` may swap its conditional veneer (`B <veneer_cond>`) to an unconditional `KLP_UNIVERSE_SETTLED` (`0xff`) veneer so subsequent patches flipping `cur_universe` do not disturb it, draining `veneer_cond` via `klp_md_check_thread_stack` + `klp_md_sync_cpus()` before freeing `veneer_cond`.
   - If any thread remains unconverted at `timeout_ms`, the transition aborts, callsites are restored, `klp_md_sync_cpus()` runs before freeing abandoned veneers, `transitions_timeout` increments, and `EBUSY` is returned.

2. **Unpatchable denylist (enforced by both `atrium-klp` and `kern_klp.c`):**
   - Any symbol in `.klp.nopatch`.
   - Any symbol matching prefix: `klp_`, `stack_save`, `unwind_frame`, `cpu_switch`, `pmap_change_prot`, `atrium_ksig_`, `handle_el1`.
   - Any function failing `klp_md_validate_site()`.

3. **Kernel stack budget:**
   - FreeBSD `arm64` kernel stacks are 16 KiB. Kernel C and `atrium_ksig` verification code must keep frame sizes small (`< 512 B` per frame) and heap-allocate scratch buffers (`M_KLP`, `M_WAITOK | M_ZERO`).
