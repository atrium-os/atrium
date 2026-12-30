# Stage 1 Teamwork Plan: Native Atrium Graphics Stack (Steps 1.1–1.4)

**Status:** Ready for `/teamwork` execution (**D1–D8 accepted 2026-12-28, Shankar**).
**Design authority:** [`native-graphics-compute-stack.md`](native-graphics-compute-stack.md) (review closed at `1dd2cf9`), [`../spec/ludus.md`](../spec/ludus.md) §6 & §9.30–§9.33, [`../spec/gpu-placement.md`](../spec/gpu-placement.md) §7, [`../spec/gpu-security-model.md`](../spec/gpu-security-model.md).

---

## 0. Mission & Execution Strategy

Execute **Stage 1** on **today's existing `'A'` GPU ABI** (do **not** modify kernel ABI v2 or start `atrium-gpu-fe`/`gpu-brokerd` yet — per D2/D4/D5). Change **one variable per step**, enforce every security invariant from [`native-graphics-compute-stack.md` §1.1](native-graphics-compute-stack.md#11-non-negotiable-security-invariants), and split work so **all code, host unit tests, protocol fuzzers, and FreeBSD cross-builds for Steps 1.1–1.3 complete immediately without waiting for physical iGPU hardware**:

- **Off-hardware waves (Waves 1–3 — start now):** Build, fuzz, host-test, cross-compile (`x86_64-unknown-freebsd` and `aarch64-unknown-freebsd`), license-audit, and adversarially review Steps 1.1, 1.2, and 1.3.
- **Silicon wave (Wave 4 — runs as soon as `girivs-ubuntu` recovers):** Run the alternating-arm iGPU timing and isolation gates for Steps 1.1–1.3 (≥ 3 runs per arm, quiet host, `scripts/lib/gate.sh`).
- **Conditional wave (Wave 5 — Step 1.4):** **Do NOT start** until Wave 4 Gate 1.1 proves hidden fragments cost `≥ 25%` of the scene pass on silicon (D3).

### Non-negotiable engineering rules for every worker
- Follow [`AGENTS.md`](../../AGENTS.md): permissive licenses only (`python3 scripts/licence-audit.py <crate>` on any new/updated crate); build on host never in VM; every `unsafe` block needs a `SAFETY:` comment; zero `unwrap`/`expect`/unchecked slicing on peer-controlled bytes; every error on an authority check denies; every gate script sources `scripts/lib/gate.sh`.
- **Keep [`ludus-render/src/vulkan.rs`](../../ludus-render/src/vulkan.rs) working and passing all existing tests** (D1 / §3.2: Vulkan remains the dev-host and software-gate backend until the native backend can run those gates without a GPU).
- **Strict file ownership per track:** Workers stay inside their assigned files/crates so Waves 1 and 2 run concurrently with zero merge conflicts.

---

## 1. Dependency Graph & Parallel Waves

```text
  WAVE 1 (Parallel — starts immediately, no iGPU needed)
  ┌──────────────────────────┐  ┌──────────────────────────┐  ┌──────────────────────────────┐
  │ Track A: Step 1.1        │  │ Track B: Step 1.2        │  │ Track C: Step 1.3 Contracts  │
  │ GPU Timestamps +         │  │ Persistent Executor-     │  │ • Native Executor Wire Crate │
  │ Depth Pre-Pass A/B       │  │ Owned Shader Cache       │  │ • Hostile-Input Fuzz Suite   │
  │ (ludus-render + probe)   │  │ (tier3_common/rdna4 +    │  │ • One-Shot Compiler Jail     │
  │                          │  │  broker/jail-gate)       │  │   (0 GPU fd, 0 network)      │
  └────────────┬─────────────┘  └────────────┬─────────────┘  └──────────────┬───────────────┘
               │                             │                               │
               │                             │                ┌──────────────┴──────────────┐
               │                             │                ▼                             ▼
               │                             │   WAVE 2 (Parallel — after Track C wire freeze)
               │                             │   ┌───────────────────────┐  ┌────────────────────────┐
               │                             │   │ Track D: Step 1.3     │  │ Track E: Step 1.3      │
               │                             │   │ Minimal Native GPU    │  │ ludus-render Native    │
               │                             │   │ Executor Jail         │  │ Device + Alternating   │
               │                             │   │ (direct 'A' ABI+PM4)  │  │ Arm Gate Harness       │
               │                             │   └───────────┬───────────┘  └───────────┬────────────┘
               └─────────────────────────────┼───────────────┴──────────────────────────┘
                                             ▼
  WAVE 3 (Mandatory before silicon or flipping defaults)
  ┌──────────────────────────────────────────────────────────────────────────────────────────┐
  │ Track R: Adversarial Security, Isolation, License & Cross-Build Review                   │
  │ • Audit hostile worker→executor boundary, compiler jail isolation, W^X, fuzz coverage    │
  │ • Verify host tests + x86_64/aarch64 FreeBSD cross-builds + licence-audit.py             │
  └──────────────────────────────────────────┬───────────────────────────────────────────────┘
                                             ▼  (waits for girivs-ubuntu recovery)
  WAVE 4 (iGPU Silicon Gates on girivs-ubuntu — >= 3 runs/arm, quiet host)
  ┌──────────────────────────────────────────────────────────────────────────────────────────┐
  │ Gate 1.1 (Timestamps + Overdraw) -> Gate 1.2 (Cold vs Warm Cache) ->                     │
  │ Gate 1.3 (Vulkan vs Native alternating in one boot, <= 3% median bar + si_* isolation)   │
  └──────────────────────────────────────────┬───────────────────────────────────────────────┘
                                             │  ONLY IF Gate 1.1 hidden fragments >= 25%
                                             ▼
  WAVE 5 (Conditional — Step 1.4 Visibility Buffer + Tile Compute Shading, >= 25% scene win)
```

---

## 2. Detailed Workstream Breakdown

### Wave 1 — Parallel Tracks (Immediate Start)

#### Track A — Step 1.1: GPU Hardware Timestamps & Depth Pre-Pass Measurement
- **Goal:** Separate true GPU execution time from CPU/Vulkan/IPC submission time in Ludus's `21.8–23.6 ms` lit 1080p frame, and measure what hidden fragments actually cost (determining whether a depth pre-pass joins forward rendering and whether Step 1.4's `≥ 25%` trigger is met).
- **Owned files:**
  - [`ludus-render/src/device.rs`](../../ludus-render/src/device.rs) (additive optional trait methods for GPU timestamps + `PipelineDesc::depth_only` / `depth_equal` flag — keep existing trait calls backward-compatible)
  - [`ludus-render/src/vulkan.rs`](../../ludus-render/src/vulkan.rs) (`vkCreateQueryPool` / `vkCmdResetQueryPool` / `vkCmdWriteTimestamp` when `timestamp_valid_bits > 0`, reading `timestamp_period`; depth-only pre-pass pipeline + colour-only `COMPARE_OP_EQUAL`, `depthWriteEnable = false` pipeline)
  - [`ludus-render/src/scene.rs`](../../ludus-render/src/scene.rs), [`ludus-render/src/bin/ludus-worker.rs`](../../ludus-render/src/bin/ludus-worker.rs), `ludus-render/shaders/` (depth pre-pass mode toggle + reporting both CPU-timed `parts-us` and GPU-timed `gpu-parts-us` with p10/median/p90)
  - New host/gate script: `scripts/ludus-stage1-overdraw-check.sh` (sources `scripts/lib/gate.sh`)
- **Key technical detail to verify:** [`atrium-vk-icd/src/lib.rs:5318`](../../atrium-vk-icd/src/lib.rs#L5318) hardcodes `timestamp_period = 10.0` ns (100 MHz). Include a **positive-control calibration check** (compare a known GPU workload delta or calibrated delay against `CLOCK_MONOTONIC` on silicon, and assert non-zero monotonic deltas on host/Tier-2/RDNA2) so wrong counter frequency on `gfx1036` cannot silently corrupt timings.
- **Done criteria (off-hardware):**
  1. Existing `ludus-render` unit tests, `scripts/ludus-m1-check.sh`, `scripts/ludus-m2-check.sh`, and `scripts/ludus-cpu-driver-check.sh` remain green.
  2. Depth pre-pass mode produces bit-exact / within-tolerance colour + visibility output vs. normal forward pass on every M1/M2/M5.1 reference fixture (including cut-out alpha, batched, skinned, and blended objects).
  3. `ludus-worker` prints separate `gpu-parts-us` (shadow, depth-prepass, scene-colour, show) alongside CPU `parts-us`, and degrades cleanly when `timestamp_valid_bits == 0`.
  4. `x86_64-unknown-freebsd` and `aarch64-unknown-freebsd` release cross-builds pass.

#### Track B — Step 1.2: Persistent Executor-Owned On-Disk Shader Cache
- **Goal:** Persist compiled AOT shaders across launches per [`gpu-placement.md` §7](../spec/gpu-placement.md#L347-L360) so warm launches perform **0 shader compilations** on both Vulkan and native executors, quantifying the real startup win against the `0.53–0.56 s` (`0.35–0.47 s` small) baseline.
- **Owned files:**
  - [`aqueduct-gpu-host/src/tier3_common/isa_cache.rs`](../../aqueduct-gpu-host/src/tier3_common/isa_cache.rs), [`aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs`](../../aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs) (verify cache key covers `ir_hash + target_isa + compiler_version + pipeline_state`, add hit/miss/compile counters exposed in worker diagnostics, enforce strict size/deserialization bounds)
  - [`aqueduct-gpu-host/src/broker.rs`](../../aqueduct-gpu-host/src/broker.rs) (pass a pre-opened, executor-owned `O_DIRECTORY | O_NOFOLLOW` cache dirfd or mount an executor-only persistent cache dir — **never writable by app jails or `ludus-worker`** — into the GPU executor jail before `cap_enter`)
  - [`scripts/ludus-jail-gate.sh`](../../scripts/ludus-jail-gate.sh) (add cold-vs-warm launch cache check + verify app jail cannot read/write/symlink the executor cache directory)
- **Security invariants to verify:**
  - Cache directory is owned by the executor/broker service uid (`0700`), never shared with app jails; temp writes use `0600` + `O_NOFOLLOW | O_CLOEXEC` + atomic `renameat` on pre-opened `dirfd`.
  - Corrupt, truncated, oversized, or version-mismatched cache entries are rejected cleanly and fall back to recompilation without panicking.
  - Per-persona / per-app keying avoids cross-app cache-existence side channels (`tessera-encryption.md` principle: system/signed-bundle shaders may use a system cache; app-private custom stages stay scoped to the app/persona cache subdir).
- **Done criteria (off-hardware):**
  1. Unit tests prove: cold run records `N` compiles & `0` hits; second fresh process records `0` compiles & `N` hits; tampered/truncated/symlinked entry is rejected safely; version bump invalidates cleanly.
  2. `aqueduct-gpu-host` host test suite passes (`0` failed) + `licence-audit.py` clean + FreeBSD cross-builds pass.

#### Track C — Step 1.3 Foundation: Native Executor Wire Protocol, Fuzz Suite & One-Shot Compiler Jail
- **Goal:** Freeze the small, hostile-by-default wire contract between `ludus-worker` (`fresco-3d`) and the minimal native GPU executor, build its fuzz test suite, and build the separate **one-shot no-GPU, no-network shader compiler jail** required by [`native-graphics-compute-stack.md` §1.1](native-graphics-compute-stack.md#11-non-negotiable-security-invariants).
- **Owned files (new small crates / modules — zero conflicts with Tracks A & B):**
  - New crate `atrium-gpu-native-proto/` (zero Vulkan deps, permissive MIT/Apache-2.0):
    - Bounded wire framing + exact binary encoding/decoding for every operation needed by [`ludus-render/src/device.rs`](../../ludus-render/src/device.rs): `Handshake/Caps`, `CreateBuffer`/`WriteBuffer`/`DestroyBuffer`, `CreateTexture`/`CreateTextureLevels`/`CreateTextureGroup`/`DestroyTexture`, `CreateShadowTarget`, `LoadCompiledPipeline` (accepts bounded precompiled ISA + verified manifest, **never** raw untrusted SPIR-V), `RenderPass` (frame constants, lights, shadow refs, bounded draw list, optional show draw), `ReadColour`/`ReadVisibility`/`ReadShown`/`ExportShare`, `TimeParts`/`GpuParts`, `MakeReady`.
    - Explicit hard caps on every count/length (`MAX_DRAWS`, `MAX_DRAW_CONSTANTS`, `MAX_FRAME_CONSTANTS`, `MAX_LIGHT_TABLE`, `MAX_BUFFER_BYTES`, `MAX_TEXTURE_DIM`, `MAX_BINARY_BYTES`, `MAX_SHADER_ARGS`) checked **before** any allocation.
    - Mandatory **copy-first, validate-second** helper for any shared-memory transfer ring so no validator ever inspects peer-writable memory in place.
    - Strict state-machine validator (tracks live buffer/texture/target/pipeline IDs, usage kinds, byte sizes, and bounds so a compromised scene worker cannot pass invalid handles or OOB offsets).
  - Fuzz & adversarial property test suite (`atrium-gpu-native-proto/tests/fuzz_wire.rs` + structured corpus):
    - Hammers malformed headers, length mismatches, integer overflows (`first + count`, `width * height * 4`), invalid enum tags, unknown/destroyed IDs, wrong `BufferUse` mismatches, oversized draw lists, and truncated streams — asserting `Err` + session termination, **0 panics, 0 OOM, 0 UB**.
  - One-shot compiler helper binary `atrium-shader-compile/` (or bin inside `atrium-rdna4-compiler` / `aqueduct-gpu-host`) + Portcullis jail profile (`shader-compiler` sysfil profile: **no `/dev/atrium-gpu*`, no network, no filesystem write**, reads bounded SPIR-V + target ISA + stage metadata over stdin/pipe, outputs bounded `SerBinary` + verified reflection manifest over stdout/pipe, exits immediately).
  - Build-time AOT tool step compiling Ludus's system shaders (`ludus-render/shaders/*.spv`) into signed/bundled AOT binary archives for `gfx1036` and `gfx12`.
- **Done criteria (off-hardware):**
  1. `cargo test` in `atrium-gpu-native-proto` passes unit + adversarial fuzz suite (≥ 100k deterministic mutations, 0 panics).
  2. `atrium-shader-compile` compiles every Ludus system shader and custom `STAGE_ASSET` fixture for `Target::Gfx1036` and `Target::Gfx12`, rejects malformed/over-limit SPIR-V cleanly, and verifies capability drop (0 GPU fds, no network) in its unit/guest harness.
  3. `python3 scripts/licence-audit.py` reports `0` failing / `0` unchecked on all new/touched crates; FreeBSD `x86_64` & `aarch64` cross-builds pass.

---

### Wave 2 — Parallel Tracks (Starts Once Track C Freezes `atrium-gpu-native-proto`)

#### Track D — Step 1.3: Minimal Native GPU Executor Jail
- **Goal:** Build the minimal jailed executor binary (`atrium-gpu-native-executor`) that holds the minted `'A'` ABI `device_fd` charged to the app's `(jail_id, owner_uid)`, speaks `atrium-gpu-native-proto` to `ludus-worker`, **never compiles shaders**, validates every incoming message as hostile, loads AOT/compiler-jail binaries under GPU W^X (`BIND_READONLY | BIND_EXEC`), and emits PM4 directly via `atrium-rdna4-cmd` + today's `'A'` ABI.
- **Owned files:**
  - New crate/binary `atrium-gpu-native-executor/` (reusing `atrium-rdna4-cmd`, `atrium-rdna4`, `aqueduct-gpu-host::tier3_common::isa_cache`, and `atrium-fdpass` — **zero** dependency on `atrium-vk-icd`, `ash`, or `aqueduct-gpu-host::tier3_rdna4::direct` Vulkan state machine).
  - Host-runnable software/mock backend mode (`--backend cpu` or `gpusim`) so the executor protocol + state machine + pixel output can be tested end-to-end on Linux/macOS CI without physical AMD hardware.
  - Reuse `atrium-rdna4-cmd`'s `write_timestamp(va)` so native executor reports hardware GPU timestamps (`gpu-parts-us`) out of the box!
- **Security invariants to verify:**
  - Copies every wire frame into executor-private buffer before decoding/validating; any invalid message closes the session immediately.
  - Validates shader binary manifest (register counts, LDS size, descriptor slot bounds, stage kind, ISA magic/checksum) before mapping `BIND_READONLY | BIND_EXEC`.
  - Never executes `atrium-spv-frontend` / `atrium-gir` / `atrium-rdna4-compiler` codegen inside this binary (enforced structurally: **do not even link the compiler crate into `atrium-gpu-native-executor`'s `Cargo.toml`!**).
  - Zero writable+executable GPU BOs; handles `EBUSY` reset cooldown cleanly as in `ludus.md` §9.12.
- **Done criteria (off-hardware):**
  1. `Cargo.toml` audit confirms zero dependency on `ash`, `atrium-vk-icd`, `atrium-spv-frontend`, or `atrium-rdna4-compiler` codegen.
  2. End-to-end host tests against the protocol fuzz corpus + mock/CPU backend pass (`0` panics, `0` leaks).
  3. FreeBSD `x86_64` & `aarch64` release cross-builds and `licence-audit.py` pass.

#### Track E — Step 1.3: `ludus-render` Native Backend (`NativeDevice`) & Alternating-Arm Gate Harness
- **Goal:** Implement `NativeDevice: Device` behind [`ludus-render/src/device.rs`](../../ludus-render/src/device.rs), wire `--backend native|vulkan` in `ludus-worker`, wire broker/Portcullis minting for `atrium-gpu-native-executor` + one-shot `atrium-shader-compile` jail, and build the alternating-arm silicon gate script.
- **Owned files:**
  - New file `ludus-render/src/native.rs` implementing `Device` over `atrium-gpu-native-proto` (sends system AOT archive IDs; routes any game-supplied `STAGE_ASSET` SPIR-V to the one-shot compiler jail first, then hands the resulting bounded binary+manifest to the native executor).
  - [`ludus-render/src/lib.rs`](../../ludus-render/src/lib.rs), [`ludus-render/src/bin/ludus-worker.rs`](../../ludus-render/src/bin/ludus-worker.rs) (add `--backend native|vulkan` flag; default remains `vulkan` until Gate 1.3 passes D8!).
  - Broker/Portcullis wiring (`aqueduct-gpu-host/src/broker.rs` + jail profile config) to mint `device_fd` for `atrium-gpu-native-executor` under the same `gpu-device-executor` class, `FEAT_RESET_CHARGED`, `FEAT_ACCOUNT_PER_JAIL`, and `FEAT_CACHE_ISOLATED` checks.
  - New gate script `scripts/ludus-stage1-native-gate.sh` (sources `scripts/lib/gate.sh`):
    - Runs **both arms (`vulkan` and `native`) alternating inside one boot** (`V1, N1, V2, N2, V3, N3` — ≥ 3 runs/arm) on the exact same 1080p lit yard.
    - Runs all M1/M2/M5/M5.1 pixel-reference checks on `native` against `fresco-3d` CPU oracle.
    - Runs `si_quota`, `si_privreg`, `si_leftover` on the native executor's minted descriptor.
    - Verifies `fresco-3d` (`ludus-worker`) and `atrium-shader-compile` jails hold **0 `/dev/atrium-gpu*` descriptors**.
    - Computes and checks the D8 bar automatically: `native_median <= vulkan_median * 1.03`, and prints `median`, `p95`, `p99`, GPU time, CPU time, and RSS/GPU bytes for both arms.
- **Done criteria (off-hardware):**
  1. `ludus-render` tests pass on both `vulkan` and `native` (via Track D's host test mode), including all reference fixtures.
  2. `scripts/ludus-stage1-native-gate.sh` passes shell syntax (`sh -n`) and dry-run / host-mode verification.
  3. FreeBSD `x86_64` & `aarch64` release cross-builds and `licence-audit.py` pass.

---

### Wave 3 — Mandatory Adversarial Review (Before Any Silicon Run or Default Flip)

#### Track R — Independent Adversarial Reviewer
Must inspect actual diffs (not summaries) and verify every checklist item before Wave 4 runs:
1. **Privilege boundaries:** Confirm `ludus-worker` has no GPU fd, `atrium-shader-compile` has no GPU fd and no network, and `atrium-gpu-native-executor` does **not** link shader compiler crates and validates every message from `ludus-worker` as hostile.
2. **TOCTOU & bounds:** Confirm copy-first-then-validate on all shared-memory rings and wire payloads; zero `unwrap`/`expect`/unchecked slicing on peer bytes; integer overflow checks on all offsets/counts/dimensions.
3. **Cache isolation:** Confirm executor shader cache is `0700` executor-owned, `O_NOFOLLOW`, never app-writable, and has no cross-app/cross-persona side channel for custom shaders.
4. **Test integrity:** Confirm every new test fails on unfixed code, fuzz suite runs deterministically in CI, and all gate scripts use `scripts/lib/gate.sh` and reconcile test counts (`AGENTS.md`).
5. **Licenses & cross-builds:** Run `python3 scripts/licence-audit.py` on every new/modified crate and confirm clean `x86_64-unknown-freebsd` + `aarch64-unknown-freebsd` release cross-builds.

---

### Wave 4 — iGPU Silicon Gates (Queued on `girivs-ubuntu` Recovery)

Run strictly in order, capturing logs, frame-time distributions, and wipe counters (`big-play-cleans.txt`) as evidence:

| Gate | Command / Harness | Decision & Exit Bar |
|---|---|---|
| **Gate 1.1** | `scripts/ludus-stage1-overdraw-check.sh` (≥ 3 runs/arm, quiet host) | 1. Positive-control GPU timestamp frequency on `gfx1036` (fix `timestamp_period` if off).<br>2. Record exact GPU vs. CPU/Vulkan time breakdown of the lit 1080p frame.<br>3. Measure hidden-fragment share `(scene_no_prepass - colour_with_prepass) / scene_no_prepass`.<br>   • If depth pre-pass speeds up total frame time → adopt pre-pass in forward renderer.<br>   • **Only if hidden fragments ≥ 25% of scene pass → unlock Wave 5 (Step 1.4).** |
| **Gate 1.2** | `scripts/ludus-jail-gate.sh` (cold vs. warm launch, ≥ 3 runs/arm) | Warm launch records **0 shader compiles**, app jail cannot access/tamper cache dir, and exact startup delta vs. `0.53–0.56 s` is recorded. |
| **Gate 1.3** | `scripts/ludus-stage1-native-gate.sh` (`V1, N1, V2, N2, V3, N3` alternating in **one boot**, quiet host) | **All must pass (D8):**<br>• Pixel output matches `fresco-3d` CPU oracle on all reference fixtures.<br>• `si_quota`, `si_privreg`, `si_leftover` pass; 0 GPU fds in `ludus-worker` and `atrium-shader-compile`.<br>• Wire protocol fuzz suite green.<br>• **Native median ≤ 1.03× Vulkan median** on 1080p lit yard (`p95`, `p99`, CPU time, memory reported).<br>**On PASS:** Flip Atrium default Ludus backend to `native` (keeping `vulkan.rs` for Linux/macOS dev hosts and software gates per D1). |

---

### Wave 5 — Conditional Step 1.4 (DO NOT START Unless Gate 1.1 Hidden Fragments ≥ 25%)

#### Track F — Visibility Buffer + Tile-Classified Compute Shading Experiment
- **Prerequisite:** Gate 1.1 measures hidden fragments costing `≥ 25%` of the scene pass on `gfx1036`, and Gate 1.3 has picked the winning backend.
- **Deliverables:**
  1. Implement GFX10 `draw_indexed_indirect` in [`atrium-rdna4-cmd/src/graphics.rs`](../../atrium-rdna4-cmd/src/graphics.rs) (retiring the `gfx10_refuse` stub).
  2. Implement 2-pass opaque visibility raster (`vis_opaque`/`vis_cutout`) + 8×8/16×16 tile classification + `DISPATCH_INDIRECT` compute shading (with analytic barycentric UV gradients + 2×2 quad-shuffle derivatives for custom shaders).
  3. Benchmark alternating arms in one boot (≥ 3 runs/arm) against the **best forward renderer** (including depth pre-pass if Gate 1.1 kept it).
- **Hard pass bar (D8):** Matches CPU reference within tolerance and achieves **`≥ 25%` faster scene pass** on silicon; otherwise discard the visibility-buffer branch and stay on forward rendering.

---

## 3. Recommended `/teamwork` Roster & Handoff Protocol

| Role | Assigned Track(s) | Parallelism |
|---|---|---|
| **Orchestrator** | Owns merge ordering, `docs/HANDOFF.md` updates, cross-track interface sign-off (Track C wire freeze), and Wave 4 hardware scheduling | Continuous |
| **Worker 1 (`timers-prepass`)** | Track A (Step 1.1) | Wave 1 (immediate) |
| **Worker 2 (`shader-cache`)** | Track B (Step 1.2) | Wave 1 (immediate) |
| **Worker 3 (`proto-compiler`)** | Track C (Step 1.3 wire proto, fuzzer, compiler jail) → rolls into Track D (Native Executor) | Wave 1 → Wave 2 |
| **Worker 4 (`ludus-native`)** | Track E (`NativeDevice` + alternating-arm gate script) | Wave 2 (starts on Track C freeze; can draft harness skeleton in Wave 1) |
| **Worker 5 (`reviewer`)** | Track R (Adversarial review, fuzz/security audit, license & cross-build verification) | Wave 3 (plus early review of Track C wire proto before Wave 2) |

### Handoff & Completion Criteria
1. **End of Wave 3 (Off-Hardware Milestone):** Steps 1.1, 1.2, and 1.3 are merged to `main` (with `vulkan` still default until Gate 1.3 passes on silicon), adversarially reviewed (`0` open findings), all host tests + wire fuzz tests + `licence-audit.py` + `x86_64`/`aarch64` FreeBSD cross-builds green, and `docs/HANDOFF.md` updated with exact commands ready to run when `girivs-ubuntu` returns.
2. **End of Wave 4 (Silicon Milestone):** Gates 1.1–1.3 evidence committed to `docs/spec/ludus.md` (new §9.34+) and `docs/design/native-graphics-compute-stack.md`; if Gate 1.3 passes, flip Atrium default to `native`; trigger Wave 5 *only* if Gate 1.1 meets the `≥ 25%` overdraw threshold; unlock Stage 2 follow-on specs (`gpu-brokerd.md`, `atrium-gpu-abi-v3.md`).
