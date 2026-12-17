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

## 6. Kernel Stack Budget & Swarm 2 Addendum

### 6.1 Kernel Stack Budget
- FreeBSD `arm64` and `amd64` kernel stacks are 16 KiB. Kernel C and `atrium_ksig` verification code must keep frame sizes small (`< 512 B` per frame in C, `< 1024 B` in Rust) and heap-allocate scratch buffers (`M_KLP`, `M_WAITOK | M_ZERO`).

---

## §Swarm 2 Addendum (`amd64` KLP, Kmod Hot-Swap, Zero-Drop Reload, & `atrium-liveupd` Status)

### S2.1 `amd64` (`x86_64`) KLP Backend
- **Build-time preparation (`kern.mk` / `kmod.mk` / `ldscript.amd64`):**
  - Objects under `options KLP` compile with `-fpatchable-function-entry=5,0` (emitting a 5-byte NOP sequence at function entry `+0`) and link with `--build-id=sha1`.
  - `ldscript.amd64` reserves `.klp_stub_pool` (64 KiB `RX` within ±2 GiB of `.text` for `jmp rel32`), `.klp.nopatch` (`__klp_nopatch_start`/`__klp_nopatch_end`), and preserves `.note.gnu.build-id` (`__build_id_start`/`__build_id_end`).
- **Relocations (`EM_X86_64` in `kern_klp.c`):**
  - Supports `R_X86_64_64`, `R_X86_64_PC32`, `R_X86_64_PLT32`, `R_X86_64_32`, `R_X86_64_32S`, and `R_X86_64_GOTPCREL`/`GOTPCRELX`/`REX_GOTPCRELX` using an allocated RO GOT arena, with strict bounds and `pmap_klookup()` checks.
- **5-byte `jmp rel32` callsite patching & `%gs:PC_CURTHREAD` veneer (`sys/amd64/amd64/klp_machdep.c`):**
  - `klp_md_validate_site()` validates exact 5-byte NOP prologue forms at `+0` (refusing unrecognized prologues).
  - `klp_md_alloc_veneer_ex()` emits a `.klp_stub_pool` veneer using only SysV AMD64 volatile scratch `%r11`: reads `%gs:PC_CURTHREAD`, checks `td->td_klp_universe` against `target_universe` (unless `KLP_UNIVERSE_SETTLED == 0xff`), and dispatches to `new_addr` or `fallback_addr` / `old_addr + 5` (`jmp *target(%rip)`) while preserving all argument/return/callee-saved registers.
  - `klp_md_patch_callsite()` / `klp_md_restore_callsite()` verify the signed `rel32` fits within ±2 GiB, write through a temporary single-page DMAP RW+NX alias (never creating global `RWX` mappings) coordinated across online CPUs via `smp_rendezvous` serialization.
- **Fail-closed `amd64` stack check (`klp_md_check_thread_stack`):**
  - Unwinds sleeping/non-running thread stacks across `calltrap`, `Xfast_syscall`, and IRQ trapframes checking `tf_rip` and all active `[old_start, old_end)` / `[new_start, new_end)` / `.klp_stub_pool` PC ranges, failing closed (`EBUSY`) on corrupt or unrecognized frames.

### S2.2 Generic Kernel Module Hot-Swap State Machine (`atrium-liveupd`)
`atrium-liveupd` (`atrium-liveupd/src/kmod_hotswap.rs`) provides a policy-driven, fail-closed state machine for kernel modules that support clean detach/re-attach (`atrium-gpu-amd`, `atrium-gpu-amd-display`, `fresco`, `aura_wlan`, `hospes_trap`, `atrium_bootfb`, `carillon`), reusing the drain/re-certify substrate from `docs/spec/gpu-driver-hotswap.md` and `docs/spec/fresco-recovery.md`:

1. **`VerifyCandidate` (pre-`kldload`, before `kldunload`):**
   - Validates module name token (`^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$`; zero shell execution — direct `/sbin/kldstat`, `/sbin/kldunload`, `/sbin/kldload` exec).
   - Reads candidate `.ko` (`1..=16 MiB`, `O_NOFOLLOW`) and `.sig` (`320` bytes) bounded.
   - Extracts `NT_GNU_BUILD_ID` from candidate `.ko` and verifies the canonical `atrium-klp-sig/1` envelope with `kind = 2 (KMOD)`, pinned `"boot"` P-256 key(s), `patch_epoch >= min_epoch`, exact `target_name` (`<module>.ko`), and `payload_sha256`.
   - Refuses unsigned, wrong-key, tampered, wrong-kind, or replayed `.ko` **before** unloading the incumbent.
   - Stages verified bytes into a per-transaction `0700` subdirectory under `/var/db/atrium/liveupd/staged` (`<tx>/<module>.ko`, created via `O_EXCL` `0600`), syncs, and re-reads/re-hashes (`SHA-256`) before `kldload` to eliminate TOCTOU while preserving FreeBSD `kldstat`/`kldunload` `<module>.ko` matching. Internal state (`state.json`) lives under `/var/db/atrium/liveupd/private/` (`0700`/`0600`), separate from `/var/db/atrium/liveupd/status.json` (`0755`/`0644`).
2. **`BackupIncumbent`:** Copies the incumbent `.ko` into the root-only `0700`/`0600` staging directory before unloading; aborts before `kldunload` if no backup can be secured.
3. **`Drain(timeout_ms)` & `Quiesce`:** Bounded drain (`100..=60000 ms`) per policy (e.g., force-pinning GPU surfaces to Tier-2 CPU rendering or holding DCN scanout CRTC); drain timeout or quiesce failure aborts cleanly without calling `kldunload`.
4. **`UnloadOld` -> `LoadNew` -> `Certify` -> `Resume`:**
   - If `kldload(new)` fails, automatically runs `kldload(backup_old)` and `Resume`.
   - If post-load `Certify` fails, automatically unloads `new`, reloads `backup_old`, and calls `Resume`.
   - If both swap and rollback fail, `atrium-liveupd` sets `reboot_required = true` with a plain-language `reboot_reason`.

### S2.3 Zero-Drop Jailed Service Reload (`portcullisd` Supervisor IPC)
- `portcullisd`'s `Supervisor` (`atrium-portcullisd-bootstrap`) listens on `/var/run/atrium/portcullisd-supervisor.sock` (`0600` / authorized `atrium-liveupd` uid via `getpeereid`), speaking newline-delimited JSON (`MAX_FRAME_BYTES = 16384`, `PROTO_VERSION = 1`).
- Wire protocol (`atrium-liveupd/src/service_reload.rs`):
  - Handshake: `{"op":"hello","version":1}` -> `{"kind":"hello","version":1}`
  - Request: `{"op":"reload_service","name":"<service>","timeout_ms":5000}` (`name` validated `[a-zA-Z0-9._-]`, `timeout_ms` in `500..=30000`)
  - Response: `{"kind":"service_reloaded","name":"<service>","rolled_back":false,"pid":<i32>}` (or `"rolled_back":true,"reason":"..."` / `{"kind":"error","message":"..."}`).
- `portcullisd` retains its pre-bound `[[sockets]]` listening `OwnedFd`s across `SIGTERM` stop of the old jail and `ExecSpec::listen` launch of the replacement revision, preventing `ECONNREFUSED` or dropped queued connections and automatically rolling back to the prior working revision if readiness fails within `timeout_ms`.

### S2.4 `atrium-liveupd` CLI, Opifex Receipts, & `LiveUpdateStatus` Schema
- **CLI subcommands:** `status [--json]`, `swap-kmod <name> <new.ko> <new.sig> [--boot-key <pem>] [--root-toml <toml>] [--min-epoch N] [--timeout-ms N] [--dry-run]`, `reload-service <name> [--timeout-ms N] [--socket <path>]`, `apply-klp <patch.klp.ko> <patch.sig> [--boot-key <pem>] [--timeout-ms N]`, `revert-klp <name> [--timeout-ms N]`, `serve [--socket <path>] [--snapshot <path>]`.
- **Opifex `kind = "klp"` receipts:** Verified exclusively against `"boot"` keys in `root.toml` (`opifex_catalog::boot::KlpCatalogEntry::verify_with_root`) and persisted under `/var/db/atrium/liveupd/receipts/` (`0700`/`0600`).
- **Read-only status endpoints (16 KiB bounded):**
  1. Unix socket: `/atrium/sockets/liveupd/liveupd.sock` (writes one JSON line on accept and closes).
  2. Snapshot file: `/var/db/atrium/liveupd/status.json` (atomic `0644` snapshot).
  3. CLI fallback: `klpctl status --json`.
- **Canonical `LiveUpdateStatus` JSON schema (`schema_version = 1`):**
  ```json
  {
    "schema_version": 1,
    "klp_enabled": true,
    "verifier_registered": true,
    "require_sig": true,
    "klp_active": true,
    "active_count": 1,
    "min_epoch": 6,
    "active_epoch": 6,
    "transitions_ok": 12,
    "transitions_timeout": 0,
    "active_patches": [
      { "name": "kern-mib-v1", "target": "kernel", "epoch": 6, "key_id": "<hex>", "key_role": "boot" }
    ],
    "hotswapped_kmods": [
      { "name": "atrium-gpu-amd", "epoch": 2, "key_id": "<hex>", "key_role": "boot" }
    ],
    "reloaded_services": ["atrium-frescod"],
    "reboot_required": false,
    "reboot_reason": ""
  }
  ```
- Curia (`curia/src/app_updates.rs`) consumes this schema read-only (bounded `<= 16 KiB` with `.take()`), rendering live-patch status (`"Live-patched (no reboot needed)"`, `"Restart required"`, or `"Kernel live-patch ready"`) using `atrium-chrome` and `theme::Semantic`.

---

## §Swarm 3 Addendum (Tier 3 A/B Kernel/Base Slots, One-Shot `nextboot` Trial, & Health-Gated Commit)

### S3.1 Dual Kernel Slots & Root-Only State
- **Slots (`atrium-liveupd/src/ab_boot.rs`):** Exactly two validated kernel slots, `A` (`/boot/kernel.A`) and `B` (`/boot/kernel.B`), configurable via `--boot-dir` for isolated tests.
- **Persistent state:** Root-only (`0700`/`0600`) JSON state at `/var/db/atrium/liveupd/private/ab-state.json` (`schema_version = 1`), recording `active_slot`, `pending_slot`, `last_failed_slot`, `last_failed_reason`, `last_fallback_from_slot`, `rollback_pending`, `reboot_mode` (`cold_reboot` vs `kexec_optional`), and per-slot verified `SlotMetadata` (`release`, `manifest_sha256`, `pcr9_digest`, `signer_key_id`, `kernel_sha256`, `file_count`, `staged_at_unix`).
- **Public status schema preserved:** `LiveUpdateStatus` (`status.json` `0755`/`0644`, `schema_version = 1`) retains its exact existing fields; A/B transitions drive `reboot_required` and `reboot_reason` cleanly without breaking Curia consumers.

### S3.2 Fail-Closed Staging (`atrium-liveupd stage-ab`)
1. **Boot manifest & signature verification:** Parses canonical `atrium-boot-manifest/1` (`BootManifest::parse`) and verifies `boot.manifest.sig` before touching any slot or boot configuration. Supports native `opifex-catalog` `SignedBootManifest` (`<key_id> <base64_der_sig>` verified exclusively against `"boot"`-role P-256 keys in `root.toml` or `--boot-key <pem>`) as well as `atrium-klp-sig/1` 320-byte envelopes over `boot.manifest`.
2. **Hostile bundle guards:** Walks `--bundle-dir` using step-by-step `openat(..., O_NOFOLLOW | O_CLOEXEC)` so intermediate or leaf symlinks are refused (`ELOOP`). Rejects setuid/setgid bits (`0o6000`), non-regular files, `..` traversal or paths escaping the manifest's `/boot/<kernel_dir>/` prefix, per-file sizes above `128 MiB`, and bundles exceeding `256 MiB` total.
3. **Atomic slot swap:** Streams and verifies every manifest file's `SHA-256` into an `O_EXCL` `0755` staging directory under `/boot`, writes executables (`kernel`, `*.ko`) as `0555` and data files as `0444`, re-reads and re-hashes every staged file from disk, and atomically swaps the directory into the inactive slot (`kernel.A` or `kernel.B`).
4. **One-shot trial latch & TPM tier posture:** Atomically writes `/boot/nextboot.conf` (`0644`) containing strictly:
   ```text
   nextboot_enable="YES"
   kernel="kernel.<slot>"
   ```
   On TPM Tiers `T` and `M` (`docs/spec/tpm-boot.md`), marks `reboot_mode = cold_reboot` so PCR 4/7/9 reflect the new release cleanly; on Tier `N`, marks `kexec_optional`. Updates `status.json` with `reboot_required = true`.

### S3.3 Health-Gated Commit & Auto-Rollback (`atrium-liveupd commit-ab`, `etc/rc.d/atrium-ab-commit`)
- `etc/rc.d/atrium-ab-commit` (`PROVIDE: atrium_ab_commit`, `REQUIRE: FILESYSTEMS`, `BEFORE: LOGIN`) invokes `atrium-liveupd commit-ab` at boot:
  - **Trial slot booted (`pending_slot == booted_slot`):** Checks `kern.klp.enabled == 1`, `kern.klp.verifier_registered == 1`, and optional `--health-cmd` (absolute non-symlink executable exiting `0` within `30 s`).
    - **PASS:** Atomically writes `/boot/loader.conf.d/atrium-ab.conf` (`kernel="kernel.<pending_slot>"\n`, `0644`), removes `/boot/nextboot.conf`, sets `active_slot = pending_slot`, clears `pending_slot`, and clears `reboot_required = false` / `reboot_reason = ""` in `status.json`.
    - **FAIL:** Leaves `/boot/loader.conf.d/atrium-ab.conf` untouched (preserving the previous `active_slot` as default), removes `/boot/nextboot.conf`, records `last_failed_slot`, sets `reboot_required = true` (`"Trial slot failed health check; reboot to restore fallback slot"`), and exits non-zero.
  - **Fallback boot (`pending_slot != booted_slot`):** Clears stale `pending_slot` and records `last_fallback_from_slot` without corrupting `active_slot`, removing any leftover `/boot/nextboot.conf`.

### S3.4 Explicit Rollback & A/B Status (`rollback-ab`, `ab-status`)
- `atrium-liveupd rollback-ab` cancels an unbooted pending trial (`nextboot.conf` removed) or, when running a committed/trial slot, re-verifies the fallback slot's `kernel` `SHA-256` against recorded `SlotMetadata` before writing `/boot/loader.conf.d/atrium-ab.conf` to the fallback slot and setting `reboot_required = true`.
- `atrium-liveupd ab-status [--json]` emits current `booted_kernel`, `booted_slot`, `active_slot`, `pending_slot`, `last_failed_slot`, `reboot_mode`, slot presence, and per-slot metadata.

---

## §Swarm 4 Addendum (Live GPU Protocol A Bridge, Tier-Aware A/B Reboot, & A/B Status Fields)

### S4.1 Live GPU Protocol A Bridge (`aqueduct-gpu-host` <-> `atrium-liveupd`)
- **Host control endpoint (`aqueduct-gpu-host/src/hotswap.rs`):**
  - `HotswapControlServer` accepts an optional injectable Tier-3 backend factory via `with_attach_factory` (`Tier3BackendFactory: Fn() -> Result<Box<dyn Backend>, String> + Send + Sync`) or `with_attach_hook`.
  - When `HotswapCommand::AttachTier3` arrives without a configured factory/hook, the server returns an explicit `HotswapResponse::Err` (`"no tier-3 factory configured"`); factory or attach errors are sanitized and length-bounded (`<= 1024` bytes) so every response remains strictly within the `4096`-byte `MAX_FRAME_BYTES` wire bound.
  - On successful attach, `RoutingBackend::attach_tier3_arc` resets all pipeline certifications to `Uncertified` and clears Tier-3 residency; upon `HotswapCommand::Resume`, the next rendered frame triggers differential auto re-certification and seamless migration back to Tier-3.
- **Orchestrator bridge (`atrium-liveupd/src/gpu_drain.rs`):**
  - `GpuHotswapDrainOps` implements `DrainOps` for `atrium-liveupd swap-kmod ... --gpu-hotswap-sock <path>`.
  - Validates the socket path (absolute, no `..`, `< 104` bytes, non-symlink Unix socket owned by `uid == 0 || uid == euid`, not world-writable, non-symlink/non-world-writable parent) and bounds every wire frame to `<= 4096` bytes before allocation.
  - `drain()` sends `Drain`, polls `Status` in a bounded loop until `quiesced == true` (returning `DrainTimedOut` before `kldunload` if the `timeout_ms` deadline expires), and then sends `DetachTier3` (failing closed before `kldunload` on any error).
  - `quiesce()` re-verifies `detached && quiesced && inflight_tier3 == 0`.
  - `certify()` sends `AttachTier3`; if attach fails, returns `Err` so `KmodHotSwapOrchestrator` automatically unloads the bad candidate kmod and reloads the backed-up incumbent kmod (`CertifyFailedRolledBack`).
  - `resume()` sends `Resume` and verifies active Tier-3 routing is restored.

### S4.2 Tier-Aware A/B Reboot Enforcement (`atrium-liveupd reboot-ab`)
- `atrium-liveupd reboot-ab --tier-aware [--dry-run] [--kexec] [--tpm-dev <path>]`:
  - Probes TPM presence via `detect_tpm_present` (`/dev/tpm0` default, injectable for tests), failing closed on symlinks, directories, `..` traversal, or unexpected `lstat` errors so a TPM machine can never silently downgrade to Tier N.
  - **TPM Tiers T/M (TPM present):** Enforces `reboot_mode = "cold_reboot"` (mandatory cold reset to clear PCR 4/7/9 for `arcad` `PolicyAuthorize`) and refuses `--kexec`.
  - **Tier N (no TPM):** Allows `"cold_reboot"` or optional `"kexec"` when a staged A/B kernel is present on disk; refuses `--kexec` if no kernel is staged.
  - Records `last_reboot_mode` (`"cold_reboot"` / `"kexec"`) in root-only `ab-state.json` and refreshes `status.json`.

### S4.3 Backward-Compatible A/B Slot Fields in `LiveUpdateStatus`
- `LiveUpdateStatus` (`atrium-liveupd/src/status.rs`) adds three optional fields with `#[serde(default, skip_serializing_if = "Option::is_none")]`:
  - `ab_active_slot: Option<String>` (`"A"` or `"B"`)
  - `ab_pending_slot: Option<String>` (`"A"` or `"B"`)
  - `ab_last_failed_slot: Option<String>` (`"A"` or `"B"`)
- Existing Swarm 2/3 JSON producers and consumers remain 100% backward-compatible (fields are omitted when `None`, and validated strictly as `"A"` / `"B"` when present), while `ab_boot.rs` (`stage_ab`, `commit_ab`, `rollback_ab`, `reboot_ab`) syncs them into `OrchestratorState` and `status.json` for Curia.

---

## §Swarm 5 Addendum (`.ko.sig` Co-Staging for `require_sig=1` & Tier-N-Only `kexec_load(2)`)

### S5.1 Companion `.ko.sig` Co-Staging & Incumbent Rollback Under `kern.kld.require_sig=1`
- **`stage_verified_kmod` (`atrium-liveupd/src/sig.rs`):** Co-stages `<tx_dir>/<module>.ko` and `<tx_dir>/<module>.ko.sig` (`O_EXCL | O_NOFOLLOW | O_CLOEXEC`, `0600`, `sync_all`, bounded re-read + SHA-256 verification) inside a verified `0700` per-transaction directory, cleaning up both files and `tx_dir` in `cleanup_staged_tx` and on any staging error (`stage_verified_file` remains as a `None`-signature wrapper).
- **`KmodHotSwapOrchestrator` (`atrium-liveupd/src/kmod_hotswap.rs`):**
  - Registers `atrium_gpu_amd` (`Tier2RouterForcePin`) and `atrium_gpu_amd_display` (`HoldScanoutCrtc`) alongside hyphenated aliases in `KmodPolicyRegistry::with_defaults()`.
  - Co-stages the candidate `<module>.ko.sig` alongside `<module>.ko` (`swap-kmod`, including `--gpu-hotswap-sock`).
  - `KmodOps::require_sig_enabled()` queries `/sbin/sysctl -n kern.kld.require_sig` in `FreeBsdKmodOps` (`"1"` -> `true`; `"0"` or `unknown oid` -> `false`; fails closed if present and unparseable).
  - `BackupIncumbent` validates `<inc_path>.sig` (regular non-symlink file, `1..=MAX_SIG_SIZE`) and co-stages `<old_tx_dir>/<module>.ko.sig`; when `require_sig_enabled() == true` and `<inc_path>.sig` is missing or unreadable, fails closed with `HotSwapError::BackupFailed` before `Drain` or `UnloadOld`.

### S5.2 Tier-N-Only FreeBSD `kexec_load(2)` (`atrium-liveupd/src/kexec.rs`, `ab_boot.rs`)
- **FreeBSD kernel ABI (`freebsd-src/usr/src/sys`):** Uses `SYS_kexec_load = 599`, `SYS_reboot = 55`, `RB_KEXEC = 0x1000000`, `KEXEC_SEGMENT_MAX = 16`, and `repr(C)` `KexecSegment` (`struct kexec_segment`, 32 bytes LP64).
- **Clean-room validation:** Bounds kernel ELF64 to `<= 64 MiB`, `PT_LOAD` segments to `1..=16`, requires `4096`-byte page alignment (`p_paddr`, `p_memsz`), checked `p_paddr + p_memsz` / `p_offset + p_filesz`, non-overlapping physical intervals, physical `e_entry` resolution, and full containment of each segment within a single parsed `vm.phys_segs` range.
- **Strict Tier-N-only policy:** `atrium-liveupd reboot-ab --tier-aware --kexec [--dry-run] [--json]` fails closed (`RefusedTpmRequiresColdReboot`, JSON `"action":"refused_tpm_requires_cold_reboot"`, non-zero exit) whenever `/dev/tpm0` exists (or cannot be proven absent) or `SecurityTier != TierN`; on Tier N, stages via `kexec_load(2)`, persists `ab-state.json`, and executes `reboot(RB_KEXEC)`.

---

## §Swarm 6 Addendum (Protocol B `HoldScanoutCrtc`, FreeBSD `arm64` KVA `kexec` Relocator/Trampoline, & `--stage-only`)

### S6.1 Protocol B (`HoldScanoutCrtc`) via `SysctlOps` (`atrium-liveupd/src/kmod_hotswap.rs`)
- **`SysctlOps` & `PolicyDrainOps<K, S>`:** Wires `DrainStrategy::HoldScanoutCrtc` (used by `atrium_gpu_amd_display` / `atrium-gpu-amd-display`) in `FreeBsdDrainOps` via `/sbin/sysctl` (with injectable `SysctlOps` for deterministic tests):
  - `drain()`: checks `hw.atrium_display.preserve_crtc_on_detach` exists (`read_int`, failing closed before `kldunload` if missing) and writes `1`.
  - `quiesce()`: verifies `hw.atrium_display.preserve_crtc_on_detach == 1`.
  - `certify()`: verifies the reloaded module is reported loaded by `kldstat` (`KmodOps::is_loaded`).
  - `resume()`: verifies the one-shot sysctl was consumed (`0`) by `atrium_display_detach()` and explicitly resets it to `0` if still `1` on both normal and failure/rollback paths (`quiesce`, `kldunload`, `kldload`, `certify` failures) so no stale flag lingers.

### S6.2 Tier-N-Only FreeBSD `arm64` KVA `kexec` Relocator & Trampoline (`atrium-liveupd/src/kexec_stub.rs`)
- **`build_freebsd_arm64_kexec_plan`:** Invoked by `kexec.rs` when staging a FreeBSD `EM_AARCH64` kernel whose `PT_LOAD` segments use KVA addresses (`p_paddr >= 0xffff000000000000`, `KERNBASE`); raw physical-addressed ELF64 kernels keep their direct segment path.
- **Single-`vm_phys_seg` layout:** Finds a single `vm.phys_segs` range fitting `[trampoline (4 KiB, seg 0) | 2 MiB-aligned relocated kernel image (seg 1) | page-aligned envp + optional dtb + modulep (seg 2)]` with checked arithmetic and `KEXEC_SEGMENT_MAX = 16` enforcement, relocating all `PT_LOAD` segments by `p_vaddr - KERNBASE` (preserving sub-page `.data`/`.bss` alignment from `ldscript.arm64`).
- **Preload metadata (`modulep`) & `locore.S` / `machdep.c` ABI:** Synthesizes 8-byte-aligned `preload_metadata` (`MODINFO_NAME = "kernel"`, `MODINFO_TYPE = "elf kernel"`, `MODINFO_ADDR = 0xffff000000000000`, `MODINFO_SIZE`, `MODINFOMD_HOWTO`, `MODINFOMD_ENVP`, optional `MODINFOMD_DTBP`, `MODINFOMD_KERNEND`, `MODINFO_END`). Places `envp`, optional `dtbp`, and `modulep` after `kernel_pa` so their addresses are TTBR1 KVAs (`>= KERNBASE`), avoiding `locore.S`'s `booti_fdt` TTBR0 path and keeping `preload_metadata` / `md_envp` mapped after `initarm()` clears `TTBR0`.
- **AArch64 trampoline page:** Emits a 4 KiB position-independent page at `tramp_pa` (`entry = tramp_pa`, segment 0) loading `x0 = modulep_va` and `x1 = kernel_entry_pa = kernel_pa + (e_entry - KERNBASE)` from an in-page literal pool (`0x20`/`0x28`), zeroing `x2/x3`, and executing `dsb sy; isb; br x1`.
- **`--stage-only` (`atrium-liveupd reboot-ab --tier-aware --kexec --stage-only [--dry-run]`):** Strictly refuses `/dev/tpm0` presence or `SecurityTier != TierN` (`RefusedTpmRequiresColdReboot`). On FreeBSD Tier N, calls `SYS_kexec_load (599)` to verify `kern_kexec_load()` + `kexec_load_md()` acceptance, outputs JSON `"staged":true`, and cleanly unloads (`kexec_load(0, 0, NULL, 0)`) without rebooting.

---

## §7. Lockstep A/B Kernel + Base Userland (`rootfs`) Updates

Full upstream FreeBSD updates that change kernel/userland interfaces or DWARF-guarded kernel structs upgrade **kernel + FreeBSD base userland in lockstep** via dual A/B root partitions (`atrium-root-a` / `atrium-root-b`) paired with `/boot/kernel.A` / `/boot/kernel.B` and persistent `/var` (`atrium-data`):

1. **Slot-canonical `boot.manifest` verification (`stand/common/atrium_boot_manifest.c`):**
   - `atrium_boot_manifest_check_file_hash()` checks exact `file <path> <sha256>` first, then maps only the two explicit slot prefixes `/boot/kernel.A/<rel>` and `/boot/kernel.B/<rel>` to canonical `/boot/kernel/<rel>` entries (refusing any other prefix with `EAUTH`).
   - `stage_ab` (`atrium-liveupd/src/ab_boot.rs`) co-stages the verified `boot.manifest` (`0644`) and `boot.manifest.sig` (`0644`) inside the target `/boot/kernel.<slot>/` directory so `loader_lua.efi` verifies and sets `atrium.boot.manifest_verified=1` for both Slot A and Slot B.
   - When `/boot` resides on its own dedicated partition separate from the A/B rootfs slots (`disk0p2:` -> `/boot`), the pinned boot trust anchor must be provisioned at `/boot/root.toml` on the `/boot` partition (since `/etc/atrium/opifex/root.toml` sits inside the unmounted rootfs slot when `loader_lua.efi` verifies `boot.manifest`).

2. **Signed `atrium-rootfs-manifest/1` & Chunked/Image Staging (`atrium-liveupd stage-ab`):**
   - Passing `--rootfs-image <path>` or `--rootfs-chunks-dir <dir>` with `--slot-a-root <dev> --slot-b-root <dev> [--fsck-bin <path>]` requires `/boot/<kernel_dir>/rootfs.manifest` (`<= 128 KiB`) to be listed in the signed `boot.manifest` with matching `release`:
     - `atrium-rootfs-manifest/1`, `release <token>`, `fstype tessera|ufs`, `sha256 <64-hex>`, `size <1..=8GiB>`, optional `mount_options ro|rw`.
     - Optional chunked format (avoiding single-file materialize caps >512 MiB on Tessera `/var`): `chunk_size <4096-aligned in 1MiB..=64MiB>` plus contiguous `chunk <idx> <size> <64-hex>` records (`idx = 0..N-1`, `N <= 1024`) naming `chunk-{idx:04}.bin` files whose sizes sum to `size`.
   - Before writing a byte to the inactive root partition, `stage_ab` verifies every chunk (or the single image) and the combined `SHA-256` against the manifest, confirms `<slot_a_root>` and `<slot_b_root>` are distinct non-symlink `/dev/*` paths that are not the active `vfs.root.mountfrom` or mounted in `/sbin/mount -p`, streams directly into the target partition, `sync_all()`s, reads back exact `size` bytes from the target device to re-verify `SHA-256`, and runs `tessera-fsck` when `fstype == "tessera"`.

3. **Slot-Agnostic Root, `opifex stage-os`, Auto-Commit & Rollback:**
   - **Slot-agnostic `/` remount (`etc/rc.d/atrium-root-rw`):** Both Slot A and Slot B carry identical `/etc/fstab` (`/boot` and persistent `/var` only, omitting `/`), set `root_rw_mount="NO"` and `atrium_root_rw_enable="YES"` in `/etc/rc.conf`, and remount `/` `rw` dynamically from `kenv vfs.root.mountfrom` before `root`/`mountcritlocal`. Installed apps reside on persistent `/var/lib/atrium/apps` (`opifexd` default).
   - **`opifexd` OS staging (`opifex stage-os` / `Request::StageOs`):** Root-only IPC on `opifexd` independently verifies `boot.manifest` + `boot.manifest.sig` against `root.toml` (`roles == ["boot"]`), validates `--bundle-dir`/`--rootfs-chunks-dir`/`/dev/*` slot paths, invokes `atrium-liveupd stage-ab`, and posts a Praeco notice.
   - **Boot-time commit & `refresh-base` (`etc/rc.d/atrium-ab-commit`):** Runs before `LOGIN`; on trial boots, invokes `atrium-liveupd commit-ab` (passing `--health-cmd` and, when `opifexd`'s socket is present, `--opifex-bin`), promoting both `kernel` and `vfs.root.mountfrom` in `/boot/loader.conf.d/atrium-ab.conf`. `opifex refresh-base` updates each installed app's `/libexec/ld-elf.so.1`, `/lib`, and `/usr/lib` to match the active slot's FreeBSD userland.
   - **`rollback-ab`:** Restores both `kernel="kernel.<fallback>"` and that slot's recorded `vfs.root.mountfrom` so kernel and FreeBSD userland roll back together.

4. **Installer Provisioning (`conditor` `InstallPlan::enable_ab_roots`):**
   - `GuidedErase` + `UefiGpt` defaults `enable_ab_roots` to `true` on disks `>= MIN_AB_ROOTS_DISK_BYTES` (`13 GiB + 2 MiB` + optional ZRAM backing) in `atrium-install` and `atrium-install-tui` while honoring explicit `enable_ab_roots` overrides in `InstallPlan` / `UnattendedPlanFile`. When enabled, `conditord` partitions and formats the 5-partition A/B layout (`EfiSystem`, `UfsBoot`, `TesseraRoot`, `TesseraRootB`, `TesseraData`), provisions `/boot/root.toml`, `/boot/loader.conf.d/atrium-ab.conf`, `/efi/freebsd/loader.env`, slot-agnostic `/etc/fstab`, and enables `atrium_root_rw` + `atrium_ab_commit` in `/etc/rc.conf`.

5. **CAS Differential Rootfs Staging & OS Catalog Discovery ([cas-delta-updates.md](cas-delta-updates.md) §5.1, §5.3):**
   - `rootfs.manifest` may optionally pin `cas_index_sha256` + `cas_index_size` referencing a canonical `atrium-cas-index/1` FastCDC chunk index (`atrium-liveupd stage-ab --rootfs-cas-index ... --rootfs-cas-store ...`, `opifex stage-os --rootfs-cas-url ...`), reusing unchanged verified chunks from active Slot A with `Ask::GetBatch` pipelined fetching, bounded `CAS_SEED_CHUNK_MISSING` live-mutation retries, and CAS delta byte savings recorded in `liveupd/status.json` (displayed in Curia).
   - Boot-key-signed `kind = "os"` entries in Atrium's catalog (`opifex catalog os-add`, `opifex os-list`, `opifex os-apply`, periodic `Tick` notice / `OPIFEX_AUTO_STAGE_OS=1`) drive verified OS discovery and staging cleanly through the same `opifexd` + `atrium-liveupd` pipeline.

---

## §8. Long-Uptime Retired Patch & Veneer Reaper (`kern_klp.c`)

To support reboot-free uptimes across repeated KLP apply/supersede/revert cycles ([power-and-sleep.md](power-and-sleep.md) Phase 0):
- When a drain timeout places a patch on `klp_retired_patches` (or leaves revert-path conditional veneers unfreed on `klp_do_revert()` timeout, tracked via `klp_retired_veneers`), `kern_klp.c` arms an on-demand `klp_reap_task` every `KLP_REAP_INTERVAL_SEC = 5` s (self-disarming once both retired lists are empty).
- Each reap pass re-runs a zero-wait `klp_drain_ranges()` pass, frees any drained retired patches and `.klp_stub_pool` veneers, and clears stale `kld_unload_try` `EBUSY` vetoes, exposed via read-only `kern.klp.retired_count` and `kern.klp.retired_reaped` sysctls.





