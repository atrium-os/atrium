# Native Graphics Stack — Linux Box (`girivs-ubuntu`) Execution Runbook

**Target machine:** Linux hardware host with AMD RDNA2 iGPU (`gfx1036`, VFIO-capable) + FreeBSD `amd64` kernel build tree (`~/freebsd-src`, `~/obj-amd64`) and base VM image (`~/atrium-vm-amd64-ludus`).  
**Baseline commit on `main`:** `f199f3f3` (2026-12-30).  
**Owner specs:**
- [Native graphics & compute stack](native-graphics-compute-stack.md) (§6.1–§6.5 as-built, §8 D1–D8)
- [`gpu-brokerd` spec](../spec/gpu-brokerd.md) (§9 Gates B1–B5, §12 as-built)
- [`atrium-gpu-abi-v3` spec](../spec/atrium-gpu-abi-v3.md) (§8 Steps 2b.1–2b.5, §9 Gates V1–V5, §12 as-built)

---

## 0. What Is Already Done on `main` vs. What Needs the Linux Box

Everything verifiable without physical AMD silicon or a booted FreeBSD guest is **already implemented, adversarially approved (`0` open findings), and green on `main`**, and Tracks 1–3 + §4.5 already passed on RDNA2 (`atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`):

| Workstream | Host / Silicon Gate on `main` | Status |
|---|---|---|
| Stage 1 (RDNA2 silicon + default flipped to `native`) | Gates 1.1–1.3 (`0.2785×` vs. Vulkan, `-53.5%` RSS) | **CLOSED** (`2f8c9a0`) |
| Stage 2a (`gpu-brokerd` + cutover daemons + kernel leases) | Gates B1–B5 ALL PASS (`0.2680×` Native vs. Vulkan, `-53.6%` RSS) | **CLOSED** (RDNA2 silicon verified 2026-12-30) |
| Stage 3A + 3B (System Quality Control + zero-alloc DRS) | `scripts/native-quality-host-check.sh` (**7/7 PASS**) + RDNA2 DRS verified | **CLOSED** (live ABI v3 thermal waits on Track 4) |
| Track A (`bevy-atrium` + `Readback::None` + pass timings + `--present`) | `scripts/bevy-atrium-host-check.sh` (**6/6 PASS**, `read.count == 0`) + §4.5 RDNA2 `3×300` | **CLOSED** (`3e9472b4`) |
| Stage 1 Step 1.4 (Visibility Buffer + Tile Compute Shading, OFF by default) | `scripts/ludus-visbuf-host-check.sh` (**8/8 PASS**) + §4.5 RDNA2 A/B (`0.0003%–0.0007%` `>2`, `+45–50%` slower → D8 OFF) | **CLOSED** (`3e9472b4`, D8 forward default) |
| **§6.5 CPU/IPC/PM4 Optimization Pass** (GPU `RGBA32F` DMA clear, auto-instancing, PM4 dedup, `SubpassEncodeCache`, `ludus-render` hot loops) | All 5 crate suites + 3 host gates PASS, `extreme` **6.0×** draw collapse (`1,739 → 290`, `max_diff=1`, `0/9,216 >1`), `APPROVE` (`0` open) | Host-verified (`f199f3f3`); **ready for RDNA2 silicon re-measure (§4.6)** |
| Stage 2b Steps 2b.1–2b.2 (ABI v3 headers + `#![no_std]` `atrium-gpu-fe`) | `scripts/gpu-abi-v3-host-check.sh` (**Gate V1: 9/9 PASS**) | Host-verified (`09cc9f3`); **needs Track 4 / Gate V2 after `rdna2-vgq` merges** |

**Active next run on `girivs-ubuntu`:** Run **§4.6 (Single-Boot RDNA2 Re-Measure for §6.5 CPU/IPC/PM4 Optimization Pass)** — no kernel module or AOT archive rebuild is required (reuse `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6` and the 58-entry `ludus-gfx1036.aota`). Tracks 4 and 5 follow once `rdna2-vgq` merges and a dedicated non-display R9700 is available.

---

## 1. Hard Safety Guards (Read Before Running Anything)

1. **iGPU host-hang warning (`docs/HANDOFF.md` row 42):** `girivs-ubuntu` hung hard on 2026-12-28 while starting an iGPU VFIO guest (`kit next46` on branch `rdna2-vgq`).
   - **Track 1** (Linux native `atrium-bevy-bench --features desktop`) and **Track 2** (host cross-builds) do **not** touch VFIO or boot any guest — safe to run immediately.
   - **Do NOT boot any VFIO iGPU guest (Tracks 3–4) until Shankar explicitly approves the boot** (and confirms the 2026-12-28 hang is cleared / acceptable to test).
2. **Do NOT touch the R9700 on `girivs-ubuntu`:** On `girivs-ubuntu`, the R9700 drives the host monitor (`vfio-run.sh` refuses). Track 5 (RDNA4 Steps 2b.4–2b.5, Gates V3–V5) runs only on a dedicated non-display R9700 box under a shared group 1 reservation.
3. **Never boot `~/atrium-vm-amd64-ludus` directly:** Always clone a disposable `.raw` disk copy per run, stop with `scripts/vshutdown`, and clean up temporary disks after the run (`scripts/disposable-vm-cleanup.py`).
4. **Never run `cargo build --release` inside the FreeBSD guest:** Cross-compile everything on the Linux host (`. scripts/cloud-vm.sh env` + per-command `RUSTFLAGS="$CROSS_RUSTFLAGS"`), stage binaries onto guest local disk via `scp` or stage tar, and execute from guest local disk.
5. **Pin and record provenance for every silicon run (`AGENTS.md`):**
   - Pin `LUDUS_IGPU_KMOD_MD5` to the exact freshly built `atrium_gpu_amd_rdna2.ko` MD5.
   - Run on a quiet host (`1m loadavg <= 1.0`), `>= 3` runs per arm for timings, and save all logs, JSON reports, PPM frames, `big-play-cleans.txt`, and `md5sum` manifests under `~/atrium-vm/evidence/native-graphics-<date>/`.

---

## 2. Track 1 — Zero-Risk Linux Native Baseline (No VM, No VFIO)

Pull `main` and establish the real Linux `wgpu` (RADV/Vulkan) reference numbers for `benchmarks/atrium-bevy-bench` so we have an apples-to-apples baseline before running the Atrium native arm on RDNA2 silicon:

```sh
git pull --rebase origin main
EVID="$HOME/atrium-vm/evidence/native-graphics-$(date -u +%Y%m%d)"
mkdir -p "$EVID/linux-desktop"

# 1. Build release Linux desktop benchmark (stock Bevy 0.20 wgpu -> RADV/Vulkan)
cd benchmarks/atrium-bevy-bench
cargo build --locked --release

# 2. Optional visual sanity check (if on desktop session):
# ./target/release/atrium-bevy-bench --preset med --mode interactive

# 3. Deterministic 3-run headless/offscreen or windowed baselines at 1080p
#    (use --headless if running over SSH without a display; record adapter string!)
for preset in low med high extreme; do
  for run in 1 2 3; do
    ./target/release/atrium-bevy-bench \
      --preset "$preset" --headless --extent 1920x1080 \
      --frames 300 --warmup 30 \
      --json "$EVID/linux-desktop/bench-${preset}-run${run}.json" \
      2>&1 | tee "$EVID/linux-desktop/bench-${preset}-run${run}.log"
  done
done
```

**Verify in each JSON report:**
- `"adapter"` is the real AMD GPU (`RADV ...`, **not** `llvmpipe`). If headless Vulkan picks `llvmpipe`, pass `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.x86_64.json` (or `MESA_VK_DEVICE_SELECT=...`).
- Record median/p95/p99 frame times and `scene` counts (`opaque_meshes`, `cutout_meshes`, `translucent_meshes`, `est_triangles`) for each preset.

*(Optional sanity check on Linux host toolchain — zero VM needed):*
```sh
sh scripts/gpu-brokerd-host-check.sh
sh scripts/gpu-abi-v3-host-check.sh
sh scripts/native-quality-host-check.sh
sh scripts/bevy-atrium-host-check.sh
```

---

## 3. Track 2 — Cross-Build Kernel Modules & Cutover Userspace on Linux Host

### 3.1 Rebuild FreeBSD `amd64` GPU Kernel Modules (`ATRIUM-NODEBUG`)

This builds the updated `atrium_gpu_amd_pci.ko`, `atrium_gpu_amd.ko`, `atrium_gpu_amd_display.ko`, and `atrium_gpu_amd_rdna2.ko` carrying Stage 2a `broker_lease` / `compositor_lease` sysctls, `'A', 97..99` (`SCHED_JAIL`, `ENUM_USAGE`, `VRAM_EVICT_JAIL`), and retired `/dev/atrium-gpuNsched`:

```sh
# Ensure only ONE make.py build uses $OBJ at a time (AGENTS.md)
TARGET=amd64 KERNCONF=ATRIUM-NODEBUG sh scripts/gpu-kmod-rust.sh build

KMOD_OUT=atrium-gpu-amd/out/amd64-ATRIUM-NODEBUG
md5sum "$KMOD_OUT"/*.ko | tee "$EVID/kmod-md5.txt"
export LUDUS_IGPU_KMOD_MD5=$(md5sum "$KMOD_OUT/atrium_gpu_amd_rdna2.ko" | awk '{print $1}')
echo "Pinned RDNA2 kmod MD5: $LUDUS_IGPU_KMOD_MD5"
```

### 3.2 Cross-Build FreeBSD `x86_64-unknown-freebsd` Release Binaries + AOT Archive

```sh
. scripts/cloud-vm.sh env
STAGE="$EVID/stage-amd64"
mkdir -p "$STAGE/bin" "$STAGE/shaders" "$STAGE/aot"

# Compile all Ludus + Step 1.4 VisBuf SPIR-V shaders (gitignored `.spv` outputs)
sh ludus-render/shaders/build.sh

# Host-built 58-entry AOT shader archive for RDNA2 (gfx1036, SystemShaderId 1..=58)
(cd atrium-shader-compile && cargo build --locked --release)
./atrium-shader-compile/target/release/atrium-shader-compile \
  --aot-ludus --shaders ludus-render/shaders \
  --out "$STAGE/aot/ludus-gfx1036.aota" --target gfx1036
cp ludus-render/shaders/*.spv "$STAGE/shaders/"

# Cross-compile FreeBSD x86_64 release binaries (RUSTFLAGS per-command, never exported globally)
for crate in \
  gpu-brokerd \
  portcullis/portcullisd \
  portcullis/jaild \
  portcullis/portcullis-cli \
  portcullis/opifex \
  frescod \
  moderamen \
  memfed \
  memoryd \
  curia \
  aqueduct-gpu-host \
  atrium-gpu-native-executor \
  atrium-shader-compile \
  ludus-render
do
  (cd "$crate" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release --target x86_64-unknown-freebsd)
done

# Cross-compile atrium-bevy-bench with clean-room bevy-atrium native stack (zero wgpu/Vulkan)
(cd benchmarks/atrium-bevy-bench && \
  RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release \
    --no-default-features --features atrium-native \
    --target x86_64-unknown-freebsd)

# Collect staged binaries into $STAGE/bin
cp gpu-brokerd/target/x86_64-unknown-freebsd/release/atrium-gpu-brokerd "$STAGE/bin/"
cp portcullis/portcullisd/target/x86_64-unknown-freebsd/release/portcullisd "$STAGE/bin/"
cp portcullis/jaild/target/x86_64-unknown-freebsd/release/jaild "$STAGE/bin/"
cp portcullis/portcullis-cli/target/x86_64-unknown-freebsd/release/portcullis "$STAGE/bin/"
cp portcullis/opifex/target/x86_64-unknown-freebsd/release/opifexd "$STAGE/bin/"
cp portcullis/opifex/target/x86_64-unknown-freebsd/release/opifex "$STAGE/bin/"
cp frescod/target/x86_64-unknown-freebsd/release/frescod "$STAGE/bin/"
cp moderamen/target/x86_64-unknown-freebsd/release/moderamend "$STAGE/bin/"
cp memfed/target/x86_64-unknown-freebsd/release/memfed "$STAGE/bin/"
cp memoryd/target/x86_64-unknown-freebsd/release/memoryd "$STAGE/bin/"
cp curia/target/x86_64-unknown-freebsd/release/curia "$STAGE/bin/"
cp aqueduct-gpu-host/target/x86_64-unknown-freebsd/release/aqueduct-gpu-host "$STAGE/bin/"
cp atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor "$STAGE/bin/"
cp atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile "$STAGE/bin/"
cp ludus-render/target/x86_64-unknown-freebsd/release/ludus-worker "$STAGE/bin/"
cp benchmarks/atrium-bevy-bench/target/x86_64-unknown-freebsd/release/atrium-bevy-bench "$STAGE/bin/"
```

### 3.3 Guest Config Files to Stage Alongside Binaries

Stage these updated system files into the disposable guest clone (before restarting services / rebooting the guest):
- Kernel modules: `$KMOD_OUT/*.ko` → `/boot/modules/` (verify `md5` inside guest matches `$LUDUS_IGPU_KMOD_MD5`).
- Devfs & jaild policy:
  - `etc/atrium.devfs.rules` → `/etc/atrium.devfs.rules` (ruleset `23` stripped of `atrium-gpu0` & `atrium-gpu0sched` with `atrium-bootfb0` unhidden; ruleset `38` exposes `atrium-gpu[0-9]*ctl`).
  - `etc/jaild.policy.toml` → `/etc/jaild.policy.toml` (pins `38` → `broker_lease`, `23` → `display.lease` + `compositor_lease`).
- Service manifests:
  - `gpu-brokerd/etc/services.d/34-atrium-gpu-brokerd.toml` → `/etc/atrium/services.d/34-atrium-gpu-brokerd.toml` (remove legacy `45-atrium-aqueduct-gpu.toml`!).
  - `frescod/etc/services.d/40-atrium-frescod.toml` → `/etc/atrium/services.d/40-atrium-frescod.toml`.
- User account: ensure `_gpu-broker` (`65014:65014`) exists in guest `/etc/master.passwd` (replacing old `_aqueduct-gpu` on UID `65014` per Q1) and rebuild `pwd_mkdb`.
- Worker bundles (inside guest): run `scripts/aqueduct-gpu-bundle.sh` with the staged `aqueduct-gpu-host`, `atrium-spv-compile`, signing key, `opifex`, `atrium-gpu-native-executor`, `atrium-shader-compile`, and `$STAGE/aot` so `org.atrium.aqueduct.gpu-native` (`descriptors = 3`) and `org.atrium.shader-compile` (`descriptors = 1`) are installed and signed.

---

## 4. Track 3 — Stage 2a (`gpu-brokerd`) + Stage 3B (DRS) + `atrium-bevy-bench` Silicon Gates

> **GATE GUARD:** Confirm Shankar's explicit OK before booting the VFIO RDNA2 iGPU guest on `girivs-ubuntu`. Clone `~/atrium-vm-amd64-ludus` into a fresh disposable run directory and export `VM_SSH_PORT` / `VSSH_CONNECT_TIMEOUT=30`.

### 4.1 Stage 2a Gates B2–B4 (Boot, Devfs Strip, Crash/Watchdog, Federation)

Run from the Linux host against the booted disposable FreeBSD guest:

```sh
export VSSH_CONNECT_TIMEOUT=30

# Gate B2 (6 checks): uid 65014, broker_lease & compositor_lease sysctls,
# frescod devfs stripped of gpu0 + gpu0sched, compositor.sock auth refusal, watchdog PING/PONG
sh scripts/gpu-brokerd-boot-vm-check.sh 2>&1 | tee "$EVID/gate-b2.log"

# Gate B3 (5 checks): SIGKILL broker -> frescod survives & <5s supervisor restart,
# SIGSTOP broker -> watchdog detects 3 misses & restarts broker cleanly
sh scripts/gpu-brokerd-crash-vm-check.sh 2>&1 | tee "$EVID/gate-b3.log"

# Gate B4 + B5.1 (5 checks): moderamen.sock & memfed.sock peer auth, status.sock AGBP v1
# snapshot, atomic drawing status file, all GPU ctl units leased to atrium-gpu-broker:65014
sh scripts/gpu-brokerd-federation-vm-check.sh 2>&1 | tee "$EVID/gate-b4-b5.log"
```

**Also verify the negative / live-workload items from `docs/spec/gpu-brokerd.md` §9:**
- `BootFb` fallback: stop `atrium-gpu-broker`, restart `frescod` with `/dev/atrium-bootfb0` present, confirm `frescod` falls back cleanly after its 1.5 s backoff without entering `State::Held`, then restore `atrium-gpu-broker`.
- Live `FocusLease` + `opifexd` compile pause + `memfed` APU `gpu_system_bytes` query without false `rctl memoryuse` kills.

### 4.2 Stage 2a Gate B5 (Full Stage 1 Parity Through `gpu-brokerd`)

Re-run Stage 1 Gates 1.2 and 1.3 through `atrium-gpu-brokerd` (quiet host, `loadavg <= 1.0`, pinned `$LUDUS_IGPU_KMOD_MD5`):

```sh
# Gate 1.2 jailed shader cache + isolation parity
LUDUS_IGPU_KMOD_MD5="$LUDUS_IGPU_KMOD_MD5" \
  sh scripts/ludus-jail-gate.sh 2>&1 | tee "$EVID/gate-b5-ludus-jails.log"

# Gate 1.3 alternating Vulkan vs. Native (3x600 frames 1920x1080 + si_quota/si_leftover/si_privreg)
# Verify zero regression vs. Stage 1 baseline (0.2785x median, 98.0 MiB RSS, 4/4 pixel-reference).
sh scripts/ludus-stage1-native-gate.sh --silicon \
  --runs 3 --extent 1920x1080 --frames 600 \
  --prebuilt-dir "$STAGE" \
  --evidence-dir "$EVID/gate-b5-stage1-parity" \
  2>&1 | tee "$EVID/gate-b5-native-gate.log"
```

### 4.3 Stage 3B Live-Silicon Quality Control & Zero-Allocation DRS Check

Inside the booted RDNA2 guest (with `atrium-gpu-brokerd` running):
1. Write a valid per-user policy `/var/db/atrium/<user>/gpu-policy.toml` (via `curia` or atomic policy write) setting `target_fps = 120`, `quality_bias = "responsive"` (and a per-app override stanza `[apps."org.atrium.ludus-yard"]` if testing app-specific resolution).
2. Launch `ludus-worker --quality auto` (and a control run with `--quality fixed`) through `atrium-gpu-brokerd`.
3. Confirm in logs/evidence:
   - `atrium-gpu-brokerd` resolves `(owner, app_id)` via `portcullis-ipc` and passes a **48-byte sealed read-only memfd** on fd 5 (`target_frame_us`, `quality_bias`, `thermal_tier`).
   - `atrium-gpu-native-executor` accepts the 48-byte memfd before Capsicum entry, reports `CAP_DYNAMIC_RENDER_SCALE`, and renders scaled viewports (`SetRenderScale`) + `Show` bilinear upscaling with **zero BO reallocation** (`bo_alloc` count steady after warmup).
   - `--quality fixed` holds 100% native scale bit-exact.

### 4.4 `atrium-bevy-bench --features atrium-native` on RDNA2 Silicon (vs. Track 1 Linux `wgpu`)

Stage `$STAGE/bin/atrium-bevy-bench`, `$STAGE/shaders`, and `$STAGE/aot/ludus-gfx1036.aota` onto guest local disk and run through the real RDNA2 `atrium-gpu-brokerd` socket:

```sh
# Inside the FreeBSD RDNA2 guest (or via scripts/vssh) on a quiet host:
for preset in low med high; do
  for run in 1 2 3; do
    LUDUS_SHADERS_DIR=/root/stage/shaders \
    LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
    /root/stage/bin/atrium-bevy-bench \
      --preset "$preset" --extent 1920x1080 \
      --frames 300 --warmup 30 --quality fixed \
      --json "/root/stage/bevy-native-${preset}-run${run}.json" \
      --dump-ppm "/root/stage/bevy-native-${preset}-run${run}.ppm"
  done
done
```

Copy JSON reports + PPMs back to `$EVID/atrium-bevy-rdna2/` and record:
- Adapter string (`atrium-native-gfx1036`), `compiles = 0` (AOT hit), `per_frame_readback = false` (`cpu_parts_us.read.count == 0`, with `--dump-ppm` captured once on demand after the timed loop), `gpu_parts_us` (`shadow`, `depth_prepass`, `scene_colour`, `show`), median / p95 / p99 frame times, and peak RSS vs. Track 1 Linux `wgpu` RADV numbers.
- Optionally pass `--present` (or `--fresco-socket <PATH>`, mutually exclusive with `--headless`) when `frescod` is running in the Atrium guest to render live into a decorated double-buffered sealed-`memfd` SHM desktop window and record `present_hand_over_us`.
- Visually inspect the `low`/`med`/`high` PPMs (or verify pixel stats + linear PBR lighting parity vs. Linux `desktop`).
- **Step 1.4 Decision Check (D3):** Also run an A/B depth pre-pass timing check (`--preset high --depth-prepass off` vs. `on`) to measure pure GPU `scene_colour` vs. `depth_prepass + scene_colour` via `gpu_parts_us` without readback noise.

### 4.5 Combined Single-Boot RDNA2 Re-Measure + `--present` + Step 1.4 VisBuf Silicon A/B (Decision D8)

This single disposable RDNA2 guest boot covers **all three remaining items on `girivs-ubuntu`**:
1. **Clean readback-free `atrium-bevy-bench` re-measure** (`Readback::None`, `cpu_parts_us.read.count == 0`, full `gpu_parts_us` breakdown across `low` / `med` / `high` / `extreme` + readback-free D3 `high --depth-prepass off`).
2. **Optional live `frescod` SHM `--present` check** (`present_hand_over_us` + `present_shared_memory = true`).
3. **Step 1.4 Visibility Buffer silicon A/B** (`--visbuf off` vs. `--visbuf on`, alternating `3×300` frames on `high` and `extreme`, evaluating the **Decision D8 `>= 25%` faster scene-pass bar**).

No kernel module rebuild is required (reuse the existing RDNA2 `atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6` already verified in Track 3).

#### 4.5.1 Minimal Host Cross-Build & 58-Entry AOT Archive (Linux Host)

```sh
git pull --rebase origin main
EVID="$HOME/atrium-vm/evidence/native-graphics-step14-$(date -u +%Y%m%d)"
STAGE="$EVID/stage-amd64"
mkdir -p "$STAGE/bin" "$STAGE/shaders" "$STAGE/aot" "$EVID/rdna2-remeasure" "$EVID/step14-visbuf-rdna2"

# 1. Compile all Ludus + Step 1.4 VisBuf SPIR-V shaders (gitignored `.spv` outputs!)
sh ludus-render/shaders/build.sh
cp ludus-render/shaders/*.spv "$STAGE/shaders/"

# 2. Build 58-entry RDNA2 AOT archive (SystemShaderId 1..=58; older 48-entry AOT fails closed on --visbuf on)
(cd atrium-shader-compile && cargo build --locked --release)
./atrium-shader-compile/target/release/atrium-shader-compile \
  --aot-ludus --shaders ludus-render/shaders \
  --out "$STAGE/aot/ludus-gfx1036.aota" --target gfx1036

# 3. Cross-compile ONLY the 4 crates changed since Track 3 (RUSTFLAGS per-command, never global)
. scripts/cloud-vm.sh env
for crate in atrium-gpu-native-executor atrium-shader-compile ludus-render; do
  (cd "$crate" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release --target x86_64-unknown-freebsd)
done
(cd benchmarks/atrium-bevy-bench && \
  RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release \
    --no-default-features --features atrium-native \
    --target x86_64-unknown-freebsd)

cp atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor "$STAGE/bin/"
cp atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile "$STAGE/bin/"
cp ludus-render/target/x86_64-unknown-freebsd/release/ludus-worker "$STAGE/bin/"
cp benchmarks/atrium-bevy-bench/target/x86_64-unknown-freebsd/release/atrium-bevy-bench "$STAGE/bin/"
md5sum "$STAGE/bin"/* "$STAGE/aot/ludus-gfx1036.aota" | tee "$EVID/stage-md5.txt"
```

#### 4.5.2 Stage Into the Disposable RDNA2 Guest & Re-Bundle `org.atrium.aqueduct.gpu-native`

> **Important:** Because `atrium-bevy-bench` connects through `atrium-gpu-brokerd`, the broker spawns the jailed `org.atrium.aqueduct.gpu-native` bundle — **you MUST re-run `scripts/aqueduct-gpu-bundle.sh`** inside the guest with the updated `atrium-gpu-native-executor`, `atrium-shader-compile`, and 58-entry `$STAGE/aot/ludus-gfx1036.aota` so the brokered executor advertises `CAP_VISBUF` and loads `SystemShaderId(49..=58)` with `compiles = 0`.

1. Copy `$STAGE/{bin,shaders,aot}` onto guest local disk (`/root/stage/`).
2. Re-install & sign the `org.atrium.aqueduct.gpu-native` and `org.atrium.shader-compile` worker bundles with `scripts/aqueduct-gpu-bundle.sh` pointing at `/root/stage/bin/atrium-gpu-native-executor`, `/root/stage/bin/atrium-shader-compile`, and `/root/stage/aot`.
3. Record guest kmod provenance (`md5 /boot/modules/atrium_gpu_amd_rdna2.ko`, confirm `9d0b5dd02b45c2634734a1460a6fb3a6`) and host `uptime` (`1m loadavg <= 1.0`).

#### 4.5.3 Part A — Clean Readback-Free RDNA2 Bevy Re-Measure + D3 Pre-Pass Check

```sh
# Inside the FreeBSD RDNA2 guest (or via scripts/vssh) on a quiet host:
for preset in low med high extreme; do
  for run in 1 2 3; do
    LUDUS_SHADERS_DIR=/root/stage/shaders \
    LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
    /root/stage/bin/atrium-bevy-bench \
      --preset "$preset" --extent 1920x1080 \
      --frames 300 --warmup 30 --quality fixed --visbuf off \
      --json "/root/stage/remeasure-${preset}-run${run}.json" \
      --dump-ppm "/root/stage/remeasure-${preset}-run${run}.ppm"
  done
done

# Readback-free Decision D3 control (`high --depth-prepass off`)
for run in 1 2 3; do
  LUDUS_SHADERS_DIR=/root/stage/shaders \
  LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
  /root/stage/bin/atrium-bevy-bench \
    --preset high --extent 1920x1080 \
    --frames 300 --warmup 30 --quality fixed --depth-prepass off --visbuf off \
    --json "/root/stage/remeasure-high-noprepass-run${run}.json"
done
```

Verify in every JSON report: `"per_frame_readback": false`, `"cpu_parts_us.read.count": 0`, `"visbuf": false`, `"compiles": 0` in executor logs, and full `gpu_parts_us` (`shadow`, `depth`, `scene`, `show`).

#### 4.5.4 Part B — Optional Live `frescod` SHM `--present` Smoke

If `frescod` is active in the guest, run one live top-level window smoke test (mutually exclusive with `--headless`) and record `present_hand_over_us`:

```sh
LUDUS_SHADERS_DIR=/root/stage/shaders \
LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
/root/stage/bin/atrium-bevy-bench \
  --preset med --extent 1280x720 \
  --frames 60 --warmup 10 --quality fixed --present \
  --json /root/stage/present-med.json
```

#### 4.5.5 Part C — Step 1.4 Visibility Buffer Silicon A/B (Decision D8)

Alternate `--visbuf off` (forward + reverse-Z depth pre-pass) and `--visbuf on` (Step 1.4 VisBuf raster + 8×8 tile classify + 3-class indirect compute shade) in the same boot for `3` runs/arm on `high` (and `extreme` to test heavier draw/overdraw scaling):

```sh
# Inside the FreeBSD RDNA2 guest (or via scripts/vssh) on a quiet host:
for preset in high extreme; do
  for run in 1 2 3; do
    for arm in off on; do
      LUDUS_SHADERS_DIR=/root/stage/shaders \
      LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
      /root/stage/bin/atrium-bevy-bench \
        --preset "$preset" --extent 1920x1080 \
        --frames 300 --warmup 30 --quality fixed --visbuf "$arm" \
        --json "/root/stage/visbuf-${preset}-${arm}-run${run}.json" \
        --dump-ppm "/root/stage/visbuf-${preset}-${arm}-run${run}.ppm"
    done
  done
done
```

Copy all JSON reports, PPMs, and executor logs back to `$EVID/rdna2-remeasure/` and `$EVID/step14-visbuf-rdna2/`, then run a quick host-side verification script on the captured PPMs & JSONs:

```sh
python3 - "$EVID/step14-visbuf-rdna2" <<'PYEOF'
import json, os, statistics, sys

d = sys.argv[1]
for preset in ("high", "extreme"):
    for arm in ("off", "on"):
        reps = [json.load(open(os.path.join(d, f"visbuf-{preset}-{arm}-run{r}.json"))) for r in (1, 2, 3)]
        frame_med = statistics.median(r["frame_us"]["median"] for r in reps)
        scene_gpu_med = statistics.median(
            r["gpu_parts_us"]["depth"]["median"] + r["gpu_parts_us"]["scene"]["median"]
            for r in reps
        )
        print(f"{preset} visbuf={arm}: frame_med={frame_med/1000:.2f}ms scene_gpu_med={scene_gpu_med/1000:.2f}ms (read_cnt={[r['cpu_parts_us']['read']['count'] for r in reps]})")
    # PPM parity check on run 1
    p_off = open(os.path.join(d, f"visbuf-{preset}-off-run1.ppm"), "rb").read()
    p_on  = open(os.path.join(d, f"visbuf-{preset}-on-run1.ppm"), "rb").read()
    hdr = b"P6\n1920 1080\n255\n"
    assert p_off.startswith(hdr) and p_on.startswith(hdr), "bad PPM header"
    a, b = p_off[len(hdr):], p_on[len(hdr):]
    max_d, gt2 = 0, 0
    for i in range(0, len(a), 3):
        diff = max(abs(a[i] - b[i]), abs(a[i+1] - b[i+1]), abs(a[i+2] - b[i+2]))
        if diff > max_d: max_d = diff
        if diff > 2: gt2 += 1
    print(f"{preset} PPM parity (run1): max_diff={max_d}, gt2_pixels={gt2}/{1920*1080} ({100.0*gt2/(1920*1080):.4f}%)")
PYEOF
```

Evaluate against **Decision D8** (`docs/design/native-graphics-compute-stack.md` §8):
1. **Pixel parity:** Confirm `--visbuf on` vs. `--visbuf off` PPM frames match cleanly (no missing/black tiles, cutout/translucent/lights intact, zero GPU VM faults or resets).
2. **Scene-pass GPU time:** Compare median `(gpu_parts_us.depth + gpu_parts_us.scene)` across the 3 runs of `--visbuf on` vs. `--visbuf off`. Keep `visbuf` **OFF by default** unless silicon proves **`>= 25%` faster scene pass** cleanly with pixel parity.
3. **Record evidence:** Save exact `atrium_gpu_amd_rdna2.ko` MD5, `stage-md5.txt`, `compiles = 0`, `gpu_parts_us`, `cpu_parts_us`, `frame_us`, PPM parity stats, and `dmesg` / clean counters under `$EVID/`.

**Shutdown & cleanup:** Stop the disposable VM cleanly with `scripts/vshutdown` and remove its temporary `.raw` disk with `scripts/disposable-vm-cleanup.py` once evidence is copied off.

### 4.6 Single-Boot RDNA2 Re-Measure for CPU/IPC/PM4 Optimization Pass (§6.5)

**Goal:** Measure on real RDNA2 silicon (`gfx1036`, `1920×1080`, `Readback::None`) how much of the §4.5 non-GPU overhead (`low 7.5 ms`, `med 15.3 ms`, `high 23.3 ms`, `extreme 40.1 ms` between total frame median and GPU pass sum) is eliminated by commit `f199f3f3` (GPU `RGBA32F` `DmaRepeatSeed` clear, `bevy-atrium` auto-instancing + material dedup, PM4 static pipeline dedup + `SubpassEncodeCache`, and `ludus-render` hot-loop opts), and verify 1080p silicon pixel parity + zero VM faults/resets.

**Prerequisites:**
- Same pinned RDNA2 kernel module from Track 3 / §4.5 (`atrium_gpu_amd_rdna2.ko` md5 `9d0b5dd02b45c2634734a1460a6fb3a6`) — **no kernel rebuild needed**.
- Same 58-entry `ludus-gfx1036.aota` & `ludus-render/shaders/*.spv` from §4.5 — **no shader or AOT format change** (re-generate only if `$STAGE/aot/ludus-gfx1036.aota` is not cached from §4.5).
- Quiet host (`1m loadavg <= 1.0`), disposable `.raw` clone of `~/atrium-vm-amd64-ludus` (never boot the base image directly).

#### 4.6.1 Host Cross-Build (Only 2 Crates Needed)

```sh
git pull --rebase origin main
EVID="$HOME/atrium-vm/evidence/native-graphics-opt65-$(date -u +%Y%m%d)"
STAGE="$EVID/stage-amd64"
mkdir -p "$STAGE/bin" "$STAGE/shaders" "$STAGE/aot" "$EVID/sweep" "$EVID/autobatch-ab"

# 1. Reuse existing shaders + 58-entry AOT archive (or rebuild if absent)
if [ ! -f ludus-render/shaders/vis.vert.spv ]; then
  sh ludus-render/shaders/build.sh
fi
cp ludus-render/shaders/*.spv "$STAGE/shaders/"

if [ -f "$HOME/atrium-vm/evidence/native-graphics-20261230/stage-amd64/aot/ludus-gfx1036.aota" ]; then
  cp "$HOME/atrium-vm/evidence/native-graphics-20261230/stage-amd64/aot/ludus-gfx1036.aota" \
     "$STAGE/aot/ludus-gfx1036.aota"
else
  (cd atrium-shader-compile && cargo build --locked --release)
  ./atrium-shader-compile/target/release/atrium-shader-compile \
    --aot-ludus --shaders ludus-render/shaders \
    --out "$STAGE/aot/ludus-gfx1036.aota" --target gfx1036
fi

# 2. Cross-compile ONLY the 2 changed binaries for FreeBSD amd64 (RUSTFLAGS per-command!)
. scripts/cloud-vm.sh env
(cd atrium-gpu-native-executor && \
  RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release --target x86_64-unknown-freebsd)
(cd benchmarks/atrium-bevy-bench && \
  RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked --release \
    --no-default-features --features atrium-native \
    --target x86_64-unknown-freebsd)

cp atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor "$STAGE/bin/"
cp benchmarks/atrium-bevy-bench/target/x86_64-unknown-freebsd/release/atrium-bevy-bench "$STAGE/bin/"
# Also copy atrium-shader-compile if needed by aqueduct-gpu-bundle.sh
if [ -f atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile ]; then
  cp atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile "$STAGE/bin/"
fi
md5sum "$STAGE/bin"/* "$STAGE/aot/ludus-gfx1036.aota" | tee "$EVID/stage-md5.txt"
```

#### 4.6.2 Stage Onto Disposable RDNA2 Guest & Re-Bundle `org.atrium.aqueduct.gpu-native`

> **Important:** Because `atrium-bevy-bench` connects through `atrium-gpu-brokerd`, **you MUST re-install/re-sign the `org.atrium.aqueduct.gpu-native` worker bundle** with `scripts/aqueduct-gpu-bundle.sh` pointing at the newly built `/root/stage/bin/atrium-gpu-native-executor` so the brokered executor runs the new GPU `DmaRepeatSeed` clear, PM4 pipeline dedup, and `SubpassEncodeCache`!

1. Clone a fresh disposable `.raw` copy of `~/atrium-vm-amd64-ludus` and boot it with the RDNA2 iGPU via VFIO (`LUDUS_IGPU_KMOD_MD5=9d0b5dd02b45c2634734a1460a6fb3a6`).
2. Copy `$STAGE/{bin,shaders,aot}` onto guest local disk (`/root/stage/`).
3. Re-bundle `org.atrium.aqueduct.gpu-native` using `/root/stage/bin/atrium-gpu-native-executor` and `/root/stage/aot` (keeping `compiles = 0`).
4. Verify provenance before starting timed runs:
   - `md5 /boot/modules/atrium_gpu_amd_rdna2.ko` equals `9d0b5dd02b45c2634734a1460a6fb3a6`
   - `md5 /root/stage/bin/atrium-gpu-native-executor /root/stage/bin/atrium-bevy-bench` match `$EVID/stage-md5.txt`
   - Host `uptime` shows `1m loadavg <= 1.0`; capture initial clean counters (`sysctl dev.atrium_gpu` / `dmesg` baseline) to `$EVID/cleans-before.txt`.

#### 4.6.3 Part A — Full 1080p Readback-Free Preset Sweep (`--auto-batch on` Default)

Directly comparable to §4.5's baseline (`low 37.01 ms`, `med 63.48 ms`, `high 78.11 ms`, `extreme 93.66 ms`):

```sh
# Inside the FreeBSD RDNA2 guest (or via VSSH_CONNECT_TIMEOUT=30 scripts/vssh):
for preset in low med high extreme; do
  for run in 1 2 3; do
    LUDUS_SHADERS_DIR=/root/stage/shaders \
    LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
    /root/stage/bin/atrium-bevy-bench \
      --preset "$preset" --extent 1920x1080 \
      --frames 300 --warmup 30 --quality fixed --visbuf off --auto-batch on \
      --json "/root/stage/opt65-${preset}-run${run}.json" \
      --dump-ppm "/root/stage/opt65-${preset}-run${run}.ppm"
  done
done
```

#### 4.6.4 Part B — Alternating Auto-Batch A/B (`--auto-batch off` vs. `on`) + 1080p Silicon Parity

Alternates `--auto-batch off` (isolates GPU `DmaRepeatSeed` clear + PM4 dedup + `SubpassEncodeCache` + `ludus-render` opts alone) vs. `--auto-batch on` (adds 6.0× draw collapse via opaque/cutout `InBatch` instancing) in the same boot:

```sh
# Inside the FreeBSD RDNA2 guest:
for preset in high extreme; do
  for run in 1 2 3; do
    for arm in off on; do
      LUDUS_SHADERS_DIR=/root/stage/shaders \
      LUDUS_NATIVE_GPU_AOT=/root/stage/aot/ludus-gfx1036.aota \
      /root/stage/bin/atrium-bevy-bench \
        --preset "$preset" --extent 1920x1080 \
        --frames 300 --warmup 30 --quality fixed --visbuf off --auto-batch "$arm" \
        --json "/root/stage/ab-${preset}-${arm}-run${run}.json" \
        --dump-ppm "/root/stage/ab-${preset}-${arm}-run${run}.ppm"
    done
  done
done
```

#### 4.6.5 Evidence Collection, Verification Script & Cleanup

1. Capture post-run `dmesg` (verify `0` GPU VM faults and `0` GPU resets) and clean counters to `$EVID/cleans-after.txt` and `$EVID/dmesg.txt`.
2. Copy `/root/stage/opt65-*.{json,ppm}` to `$EVID/sweep/` and `/root/stage/ab-*.{json,ppm}` to `$EVID/autobatch-ab/`.
3. Stop the disposable VM cleanly with `scripts/vshutdown` and remove its temporary `.raw` disk with `scripts/disposable-vm-cleanup.py`.
4. Run the host-side summary & 1080p PPM parity verifier:

```sh
python3 - "$EVID" <<'PYEOF'
import json, os, statistics, sys

evid = sys.argv[1]

def gpu_sum_us(d):
    g = d["gpu_parts_us"]
    return (
        g["shadow"]["median"]
        + g["depth_prepass"]["median"]
        + g["scene_colour"]["median"]
        + g["show"]["median"]
    )

print("=== Part A: 1080p Sweep (auto-batch=on, Readback::None) ===")
for preset in ("low", "med", "high", "extreme"):
    reps = [json.load(open(os.path.join(evid, "sweep", f"opt65-{preset}-run{r}.json"))) for r in (1, 2, 3)]
    assert all(not r["per_frame_readback"] for r in reps), f"{preset}: readback must be false"
    assert all(r["cpu_parts_us"]["read"]["count"] == 0 for r in reps), f"{preset}: read count must be 0"
    f_med = statistics.median(r["frame_us"]["median"] for r in reps) / 1000.0
    p95 = statistics.median(r["frame_us"]["p95"] for r in reps) / 1000.0
    p99 = statistics.median(r["frame_us"]["p99"] for r in reps) / 1000.0
    g_med = statistics.median(gpu_sum_us(r) for r in reps) / 1000.0
    ovh = f_med - g_med
    b = reps[0].get("batching", {})
    print(
        f"{preset:7s}: frame_med={f_med:6.2f}ms (p95={p95:6.2f} p99={p99:6.2f}) "
        f"gpu_sum={g_med:6.2f}ms cpu_ipc_ovh={ovh:5.2f}ms "
        f"batches={b.get('batches')} inst={b.get('batched_instances')} units={b.get('draw_units')}"
    )

print("\n=== Part B: Alternating Auto-Batch A/B + 1080p PPM Parity ===")
hdr = b"P6\n1920 1080\n255\n"
for preset in ("high", "extreme"):
    for arm in ("off", "on"):
        reps = [json.load(open(os.path.join(evid, "autobatch-ab", f"ab-{preset}-{arm}-run{r}.json"))) for r in (1, 2, 3)]
        f_med = statistics.median(r["frame_us"]["median"] for r in reps) / 1000.0
        g_med = statistics.median(gpu_sum_us(r) for r in reps) / 1000.0
        b = reps[0].get("batching", {})
        print(
            f"{preset:7s} auto_batch={arm:3s}: frame_med={f_med:6.2f}ms "
            f"gpu_sum={g_med:6.2f}ms ovh={f_med - g_med:5.2f}ms units={b.get('draw_units')}"
        )
    p_off = open(os.path.join(evid, "autobatch-ab", f"ab-{preset}-off-run1.ppm"), "rb").read()
    p_on  = open(os.path.join(evid, "autobatch-ab", f"ab-{preset}-on-run1.ppm"), "rb").read()
    assert p_off.startswith(hdr) and p_on.startswith(hdr), f"{preset}: bad PPM header"
    a, b = p_off[len(hdr):], p_on[len(hdr):]
    assert len(a) == len(b) == 1920 * 1080 * 3
    max_d, gt1, gt2 = 0, 0, 0
    sum_d = 0
    for i in range(0, len(a), 3):
        diff = max(abs(a[i] - b[i]), abs(a[i+1] - b[i+1]), abs(a[i+2] - b[i+2]))
        sum_d += diff
        if diff > max_d: max_d = diff
        if diff > 1: gt1 += 1
        if diff > 2: gt2 += 1
    tot = 1920 * 1080
    print(
        f"{preset:7s} PPM parity (off vs on): mean_max_ch={sum_d/tot:.4f}, "
        f"max_diff={max_d}, gt1={gt1}/{tot} ({100.0*gt1/tot:.4f}%), gt2={gt2}/{tot} ({100.0*gt2/tot:.4f}%)"
    )
PYEOF
```

5. **Record results back to `main`:** Update `docs/design/native-graphics-compute-stack.md` (§6.5 with the before/after RDNA2 silicon table & PPM parity) and `docs/HANDOFF.md` (row 51), then `git pull --rebase origin main && git push origin main`.

---

## 5. Track 4 — Stage 2b Step 2b.3 (`atrium_gpu_amd_rdna2.ko` → `atrium-gpu-fe`, Gate V2)

**Prerequisite:** Track 3 (Gates B2–B5) green **and** `rdna2-vgq` resolved/merged on `main` (per `docs/spec/atrium-gpu-abi-v3.md` §8 Step 2b.3).

1. **Driver migration:** Replace duplicated ioctl/account/syncobj/vm/queue boilerplate in `atrium-gpu-amd/rdna2/fe/` with the shared `#![no_std]` `atrium-gpu-fe/` crate + a thin `Rdna2HwBackend` adapter.
2. **ABI v3 hardware hooks on RDNA2 (`gfx1036`):**
   - 3-state `BO_SEAL` (`'A', 75`) with GPU PTE write-bit downgrade + GL2 cache flush (`si_seal`).
   - `QUERY_TELEMETRY` (`'A', 88`) wired to SMU 13.0.5 (1 Hz coarse 2-bit `ThermalTier` for apps vs. unthrottled read for `atrium-gpu-brokerd` / `ALLOW_PERF`).
   - `CLOCK_CALIBRATE` (`'A', 89`) monotonic GPU↔host clock calibration.
   - `QUERY_CAPS_V3` (`'A', 100`) reporting `CAP_SECURITY_FLOOR == SEC_FLOOR_REQUIRED` and `CAP_HW_COMPUTE`; refuse `LONG_RUNNING` with `EOPNOTSUPP`.
   - Consume `Fe::sched_leases` in `rdna2-shared-gfx-queue` turns.
3. **Verification (**Gate V2**):** Author and run `scripts/gpu-abi-v3-rdna2-vm-check.sh` on the RDNA2 iGPU guest, proving:
   - `CAP_SECURITY_FLOOR == SEC_FLOOR_REQUIRED`
   - `BO_SEAL` GPU write fault + read-only cross-VM import + GL2 coherence
   - `QUERY_TELEMETRY` live `ThermalTier` readback + 1 Hz app scrubbing + live `ludus-worker --quality auto` thermal-tier DRS transition
   - `CLOCK_CALIBRATE` monotonicity
   - Full Stage 1 (Gates 1.2/1.3) and Stage 2a (Gates B2–B5) regression parity (`0` regressions).

---

## 6. Track 5 — Dedicated Non-Display R9700 Machine Only (NOT `girivs-ubuntu`)

Once a dedicated non-display R9700 test box is available under a group 1 reservation:
- **Step 2b.4 (Gates V3 & V4):** Migrate `atrium-gpu-amd.ko` (RDNA4) onto `atrium-gpu-fe`, verify `SEC_FLOOR_REQUIRED` (`si_quota`, `si_privreg`, `si_contain`, **D6** `si_leftover` zero cross-owner leak), add `atrium-gpu-amd/sdma.c` (`COPY` queues), `BO_EXPORT_MAP` coherence, `QUERY_TELEMETRY` (`smu_metrics.rs`), `CLOCK_CALIBRATE`, and MIT-licensed CWSR `TBA` + `LONG_RUNNING` preemption (`< 50 ms`).
- **Step 2b.5 (Gate V5 — with physical monitor):** Implement VCN typed queues (`VCN_SUBMIT` `'A', 101`) and Display ABI 3.2 (`PLANES` `'D', 73`, `COMMIT_PLANES` `'D', 74`, `RGBA16F`/`NV12`/`P010`, sealed `SHARE_FD` zero-copy direct scanout + atomic fault-resilient fallback).

---

## 7. Handoff & Evidence Checklist for the Local Thread

Before ending the Linux-box session:
1. Archive all raw logs, JSON reports, PPM frames, `stage-md5.txt`, `kmod-md5.txt`, `big-play-cleans.txt`, and `uptime` / `loadavg` under `~/atrium-vm/evidence/native-graphics-<date>/` (never commit large binaries/PPMs/images to git).
2. Confirm zero leftover Vaahana/VM processes and zero leftover temporary `.raw` disks.
3. Update `docs/design/native-graphics-compute-stack.md` (§6.3 readback-free RDNA2 numbers & §6.4 Step 1.4 Decision D8 verdict), `docs/spec/atrium-gpu-abi-v3.md` (§12 if Track 4 ran), and `docs/HANDOFF.md` (row 51) with exact commit SHAs, kmod MD5s, gate pass counts, and measured numbers, then `git pull --rebase origin main && git push origin main`.
