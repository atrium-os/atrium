# Conditor: Atrium OS Installer & First-Boot OOBE

**Status:** Implemented & verified across Waves 1–7 (2026-12-04; bare-metal smoke pending — see §9).
**Name:** **Conditor** (Latin: *founder / builder of a house or city*). *Conditor founds the machine; Opifex tends its packages.*
**Components:** `conditord` (privileged live-media daemon), `atrium-install` (jailed Pergola GUI), `atrium-install-tui` (jailed serial/console client), `atrium-oobe` (first-boot setup & TPM/Arca enrollment UI).
**Related:** [tpm-boot.md](tpm-boot.md) §§3–6, [tessera-encryption.md](tessera-encryption.md) §§1, 7.4, 11, [opifex.md](opifex.md) decision 12, [ostiarius-privsep.md](ostiarius-privsep.md), [vestibulum.md](vestibulum.md) §6.1, [personas.md](personas.md) §6, [homes.md](homes.md) §§5–6, [atrium-zram-v2.md](atrium-zram-v2.md), [atrium-input.md](atrium-input.md), [fast-boot.md](fast-boot.md) §4, [fresco-recovery.md](fresco-recovery.md) §3, [device-assignment.md](device-assignment.md), [atrium-net.md](atrium-net.md), [wifi.md](wifi.md), [x86_64-port.md](x86_64-port.md), [r9700-bare-metal.md](r9700-bare-metal.md), [atrium-visual-language.md](../design/atrium-visual-language.md) §17, [NAMING.md](../NAMING.md).

---

## 1. Overview & Component Roles

Conditor installs Atrium onto bare-metal x86-64 and arm64 PCs and virtual machines from read-only live media, then hands off first-boot cryptographic enrollment and persona setup to the installed system's own boot chain.

### 1.1 Hard Invariants

- **Permissive licensing only:** Zero GPL, LGPL, AGPL, CDDL, or EPL code or dependencies (BSD-native FreeBSD APIs, RustCrypto, `atrium-tpm`, `mkfs-tessera`, `tessera-fsck`).
- **Native BSD primitives only:** No `linuxkpi`, no DRM/KMS, no `evdev`/`uinput`, no shell scraping or `sh -c` interpolation.
- **100% offline-capable:** Live boot and full installation never block on `NETWORKING`, `defaultroute`, DNS, NTP, or package catalogs.
- **Safe graphics by default:** Live media boots on the firmware linear framebuffer (`atrium_bootfb` + `frescod` Tier-2 CPU renderer) without loading native GPU drivers; native GPU promotion happens on first boot behind a crash-proof rollback latch.
- **Dual-boot and TPM safe:** Never clobbers `\EFI\Microsoft\Boot\*`, never formats an existing shared ESP, never takes TPM ownership, never clears the TPM, and never alters TPM dictionary-attack lockout settings.
- **Measured-boot compliant:** Never writes unsigned `nextboot_enable`, `nextboot_conf`, `module_blacklist`, or `*_load` overrides to `loader.conf` (which `BootManifest` in [tpm-boot.md](tpm-boot.md) §5.3 refuses).

### 1.2 Component Split

```mermaid
flowchart LR
    subgraph LiveMedia["Live Media (RO image + tmpfs/md overlay)"]
        UI["atrium-install (jailed _installer)\nPergola + atrium-chrome"]
        TUI["atrium-install-tui (jailed _installer)\nSerial / Console fallback"]
        Fresco["frescod (BootFb + Tier-2 CPU)"]
        Tactus["tactusd (jailed _tactus)\nhidraw + PS/2"]
        Daemon["conditord (root, live-only)\nCLASS_INSTALLER = 22"]
        UI -->|"fresco.sock"| Fresco
        Tactus -->|"tactus.sock"| Fresco
        UI -->|"conditord.sock (0660 root:_installer)"| Daemon
        TUI -->|"conditord.sock (0660 root:_installer)"| Daemon
    end

    subgraph TargetBoot["Installed OS First Boot (target PCRs)"]
        Trial["rc: atrium_gpu_trial\n(gpu-trial.state latch)"]
        OOBE["atrium-oobe\n(15 s GPU sheet + RecoveryKeyCard)"]
        Ostiarius["ostiarius + portcullisd"]
        Arca["arcad (/dev/tpm0, machine.tpm,\nV_CREATE + Recovery Key)"]
        Vest["vestibulum -> Forum"]
        Trial --> OOBE
        OOBE --> Ostiarius
        Ostiarius --> Arca
        OOBE --> Vest
    end

    Daemon -.->|"installs base + hardware.toml (conditord NOT installed)"| Trial
```

| Component | Privilege / Jail | Where it runs | Responsibility |
|---|---|---|---|
| **`conditord`** | `root`, unjailed host daemon | **Live media only** (never installed or enabled on the target OS) | BSD-native hardware probing, GEOM disk discovery, live-USB hard-block, plan validation, two-phase destructive arming, atomic partitioning, `mkfs-tessera`, base unpack, `kldxref`, `opifex refresh-base`, offline `tessera-fsck`, atomic ESP staging, `efibootmgr`, `/etc/atrium/hardware.toml`, reboot/poweroff. |
| **`atrium-install`** | `_installer`, jailed via `jaild` | Live media | Fullscreen (or floating in "Try Atrium Live") Pergola + `atrium-chrome` 7-step graphical wizard. Zero block device nodes, zero direct disk/host writes, no raw network. |
| **`atrium-install-tui`** | `_installer`, jailed via `jaild` | Live media (serial / text console) | Serial/console fallback speaking the exact same `CLASS_INSTALLER = 22` socket as `atrium-install` (mirrors `vestibulum`'s GUI/CLI split) for headless servers, broken GOP, or early bring-up. |
| **`atrium-oobe`** | Trusted first-boot surface + `ostiarius` / `arcad` / `portcullisd` | **Installed OS, first boot only** | Runs under the target's real boot chain and PCRs (`4/(7)/9`): 15 s trusted GPU trial confirmation sheet, Arca TPM enrollment (`machine.tpm`, NV rollback counter, user `V_CREATE` with mandatory 6×5 base-32 `RecoveryKeyCard`), optional Secure Boot key enrollment guidance, `portcullisd::home::ensure_person` (Personal + optional Work persona), and handoff to `vestibulum`. |

### 1.3 Why Install-Time and First-Boot OOBE Are Split

`conditord` installs the base OS, kernel, kmods, `/etc/atrium/hardware.toml`, timezone/hostname/keymap defaults, and optional pre-staged user metadata, then leaves an `oobe_pending` marker on the target. Cryptographic enrollment (`machine.tpm` sealed to target `PCR 4/(7)/9`, TPM NV rollback counter, and `arcad` `create_with_recovery` user store creation) **must** execute on the first boot of the installed target rather than from the live USB, because:

1. Live-media PCRs (4, 7, 9) belong to the live USB loader and manifest, not the installed system.
2. `arcad` is the sole opener of `/dev/tpm0` (devfs ruleset 32, [tpm-boot.md](tpm-boot.md) §4.1), and sealing/creating stores on the installed target guarantees the live environment never handles user secret stores or leaves artifacts in RAM overlays.
3. OEM / pre-install images can ship directly to `atrium-oobe` so the recipient sets their own passcode, records their own recovery key, and provisions their own personas on first power-on.

---

## 2. Live Boot & Safe Graphics

### 2.1 Bootloader Menu

Live media boots via `loader_lua.efi` (UEFI arm64/amd64, built with `LOADER_TESSERA_SUPPORT=yes`) or `gptboot` (Legacy BIOS amd64) with a 5-second countdown menu offering three entries:

1. **Install Atrium** (the default, safe graphics):
   - Uses the firmware linear framebuffer via `atrium_bootfb.ko` (`MODINFOMD_EFI_FB` UEFI GOP → `MODINFOMD_VBE_FB` BIOS VESA `vt_vbefb` on amd64, or `vt_simplefb` FDT on arm64) and `frescod` `BootFb` scanout with Tier-2 AOT CPU compute rendering.
   - Native GPU kmods (`atrium_gpu_amd*`, `atrium_virtio_gpu`) are **excluded** so broken option ROMs, unsupported GPUs, or early-silicon quirks never block graphical installation.
   - Honors `efi_max_resolution` / `vbe_max_resolution` (optional safe cap `1280x720` or `1024x768` for misbehaving high-res GOP modes).
2. **Install in text mode:**
   - Sets `conditor.mode=tui`: nothing that draws is started, and the text consoles, on the screen and on a serial line, are `atrium-install-tui`.
3. **Install, verbose start:**
   - Enables `boot_verbose="YES"` and conservative ACPI diagnostics for troubleshooting quirky laptops.

### 2.2 `atrium_bootfb` & `frescod` `BootFb` Tier-2 CPU Scanout

On FreeBSD 16.0-CURRENT, neither `vt_efifb` nor `vt_vbefb` calls `fbd_register()`, so no `/dev/fb0` exists, and exposing `/dev/ttyv0` to a jailed `frescod` would violate console isolation. Legacy `vesa.ko` targets `sc(4)` (`syscons`), which `amd64/conf/ATRIUM` strips (`nodevice sc`). Conditor therefore uses Atrium's existing boot framebuffer driver:

- **`atrium_bootfb.ko` (`/dev/atrium-bootfb0`):**
  - Probes `MODINFOMD_EFI_FB` first, falling back to `MODINFOMD_VBE_FB` (`struct vbe_fb` on amd64 BIOS) and `vt_simplefb` (arm64 FDT simple-framebuffer).
  - Keeps `ATRIUM_BOOTFB_IOC_GET_INFO` 100% ABI-compatible with `atrium-splash`, while exposing pixel format metadata (16/24/32 bpp and RGB channel masks/shifts) for non-32bpp VBE modes.
  - Validates firmware geometry strictly (non-zero width/height/stride/bpp, overflow-checked `fb_size`) before mapping WC memory via `d_mmap`.
- **`frescod` `BootFb` Scanout (`FRESCOD_SCANOUT=bootfb` or auto-fallback):**
  - Activates when `FRESCOD_SCANOUT=bootfb` is set or automatically when `/dev/atrium-display0` is absent (while preserving `FRESCOD_HEADLESS_PNG` unchanged).
  - Runs `Backend::Compute` (Tier-2 AOT SPIR-V→CPU via `fresco-compute/src/tier2.rs`, multi-threaded with `FRESCO_RASTER_THREADS = cpus - 1`) with `vm = None`.
  - Blits only the exact damage rect `c.damage` (full frame on first present) through `atrium-bootfb-rs`'s bounds-clamped pixel converter (32bpp BGRA/RGBA/XRGB/BGRX, 24bpp BGR/RGB, 16bpp RGB565) into the WC framebuffer, paced at 30–60 Hz on `RedrawSignal`.
  - **HiDPI without EDID:** Neither `efi_fb` nor `vbe_fb` forwards raw EDID to the kernel; `frescod` synthesizes a single output sized `(fb.width, fb.height)` using `fresco_protocol::auto_scale(None, w, h)` (`height / 1080.0` in 1/8 steps `[1.0..4.0]`, overridable via `FRESCOD_SCALE`), and Pergola lays out in logical `pt`.

### 2.3 Preloaded Live Media Kmods, Input & Shader Caches

- **Preloaded kmods on live media:**
  - Display: `atrium_bootfb`
  - HID & laptop buses: `hidraw` (not built into `GENERIC`/`std.dev`), `iichid`, `ig4`, `iicbus` (alongside built-in `xhci`/`ehci`/`ohci`/`uhci`/`usbhid`/`hid`/`hidbus`/`atkbd`/`psm`)
  - Audio (optional, non-fatal): `snd_uaudio` (alongside built-in `snd_hda`)
  - USB Ethernet dongles: `if_ure`, `if_cdce`, `if_axge` (alongside built-in `em`/`igc`/`ix`/`ixl`/`ice`/`iavf`/`aq`/`rge`/`re`/`bge`/`vtnet`)
  - Storage / runtime / security: `tessera_fs`, `nullfs`, `unionfs`, `tmpfs`, `fdescfs`, `fusefs`, `atrium_zram`, `tpm`
- **HID input (`tactusd`):**
  - Runs jailed as `_tactus` (devfs ruleset 26), reading `/dev/hidraw*` (USB & I2C keyboards, mice, tablets, Precision Touchpads, and `Class::Touch` `0x000d_0004` touchscreens decoded to `Input::Absolute` + Tip Switch) and PS/2 (`/dev/atkbd0`, `/dev/bpsm0`), excluding FIDO keys (`0xF1D0`).
  - Live USB hotplug via `atrium-devevents` (`devd`) with 2 s polling fallback ensures a keyboard or mouse plugged in mid-install works immediately.
- **Precompiled Tier-2 shader caches:**
  - Live media ships precompiled `FRESCO_COMPUTE_CACHE` blobs for both `x86_64-unknown-freebsd` (`iced-x86`) and `aarch64-unknown-freebsd` (`pptk-codegen-arm64`), eliminating JIT warmup on first paint.

### 2.4 Minimal Live Session & Optional "Try Atrium Live" Mode

- Live media mounts read-only with a `tmpfs`/`md(4)` writable overlay.
- Following [fast-boot.md](fast-boot.md) §4, `jaild`, `dispensatord`, `tactusd`, `frescod`, `conditord`, and jailed `atrium-install` start immediately without waiting for `NETWORKING`, `defaultroute`, or `ntpd`.
- **Default mode:** Fullscreen `atrium-install` directly on `frescod`, querying dynamic viewport dimensions from `frescod` (never hardcoding `1280×720`).
- **Optional "Try Atrium Live" RAM Forum mode:** Triggered from Step 1's footer action, launches an ephemeral in-RAM Forum desktop (`forum-wm`, `forum-bar`, `forum-dock`, `curia`, `atrium-term`) and transitions `atrium-install` to a floating `1024×700` window with a pinned "Install Atrium" dock tile so users can test hardware or inspect logs before installing.
- **Resilience:** `frescod` client-replay ([fresco-recovery.md](fresco-recovery.md) §3) restores the wizard after a compositor restart; `conditord` holds install state and logs independently so a UI crash never interrupts or corrupts in-flight disk operations.

### 2.5 The stick's own system (as built 2026-12-30)

`scripts/build-live-installer.sh --freebsd-base` makes a stick that a PC starts by itself. Its root is the system it
installs: the signed FreeBSD of §5.7 with Atrium's parts of §5.6 and §5.8 unpacked over it, and `conditor/live/`
on top. So the stick has no second copy of FreeBSD to keep up to date, and a kernel that starts the stick is the one
that is installed.

- **Read-only.** The root is UFS, mounted read-only (`/dev/gpt/atrium-live`), with memory file systems for `/tmp`,
  `/var` and `/atrium/sockets`; the stick may be write-protected. What the installed system does at its first start
  is done at build time instead: the accounts, `_installer` (65067) among them, are compiled into the password
  database, and `scripts/makefs-root-spec.py` gives every file to root whoever builds it.
- **What runs.** Tactus, frescod with a jailed renderer per client, and `atrium-install` in a jail of its own
  (`conditor/live/45-atrium-install.toml`), which has the two sockets, no device and no disk; `conditord` as root outside.
  jaild, the volumes, portcullisd and dispensatord are there because frescod and Tactus need them, as on an installed
  system. No login, no network service, no sshd. `conditor/live/rc.conf` is the whole list.
- **`atrium-install --installer-only`** leaves out "Try Atrium Live" and the other ways out of the installer, which
  this stick has nothing behind. The power button restarts the machine.
- **Text consoles** (`conditor/live/atrium-live-console`) run the text installer in place of a login: at once in text
  mode or on a machine without a screen to draw on, otherwise after Enter.
- **The mouse pointer.** On the firmware's screen nobody else draws one, so frescod does
  (`frescod/src/bootfb_scanout/pointer.rs`), once a pointing device has moved. The installed system has it too.
- **No boot picture.** FreeBSD's logo files are left out of the image. They are the FreeBSD Foundation's mark, and
  while the kernel shows one the first key press paints the empty text console over what frescod drew.

It is built on Linux or a Mac with `scripts/freebsd-base.sh tools` (makefs, mkimg, pwd_mkdb from our FreeBSD source).
The image is signed for our own loader only: a PC needs Secure Boot off (§6, tpm-boot.md).

`scripts/usb-installer-vm-check.sh STICK` uses it as a person would, from a write-protected USB stick larger than the
image, seeing only the screen and the disk: by mouse onto an NVMe disk, and in text mode by keyboard onto another;
each disk then starts alone, takes a passcode and signs in to the desktop. Its 23 checks pass on the emulated
CPU (2026-12-30; not run under KVM, nor on a PC). The window was also looked at on 1920x1080 and, at twice the size, 1920x2160.

---

## 3. Privilege Separation & Aqueduct `CLASS_INSTALLER = 22` Wire Protocol

### 3.1 Socket, Credentials & Execution Rules

- **Aqueduct class:** `CLASS_INSTALLER = 22` in `aqueduct/src/classes.rs` (`class_name(22) == "installer"`). Wire types live in the `conditor-proto` crate using bounded `postcard` serialization.
- **Socket & authentication:** `conditord` listens on `/atrium/sockets/installer/conditord.sock` (`0660 root:_installer`, directory `0755 root:wheel`). On every accepted connection, `conditord` verifies peer credentials with `getpeereid(3)` and drops any peer whose effective uid is neither `_installer` nor `root`.
- **Jail isolation:** `atrium-install` and `atrium-install-tui` run inside a `jaild` jail as `_installer` with `atrium-baseline` devfs, **zero block devices**, no network stack, and only `/atrium/sockets/fresco`, `/atrium/sockets/installer`, and optional read-only `/atrium/sockets/device-list` (`CLASS_DEVICES = 17`) and `/atrium/sockets/netconf` (`CLASS_NETCONF = 18`) mounted in.
- **Live-media-only guard:** `conditord` refuses to start unless the live-media marker (`/etc/atrium/live-media.marker` on a read-only root or live boot env) is present, and the installer never installs `conditord` or enables it in target `/etc/rc.conf`.
- **Zero shell interpolation:** `conditord` never invokes `/bin/sh` or `sh -c`. All probes use direct BSD syscalls/ioctls (`PCIOCGETCONF`, `devinfo(3)`, `sysctl`, `DIOCG*`, `USB_GET_DEVICEINFO`, `HIDIOC*`, `SNDCTL_AUDIOINFO`). Subprocesses (`gpart`, `newfs_msdos`, `newfs`, `mkfs-tessera`, `tessera-fsck`, `kldxref`, `opifex`, `efibootmgr`) are invoked strictly via `Command::new("/abs/path").arg(...)` with allowlist-validated tokens.
- **Hostile-client bounds:** Maximum Aqueduct payload for `CLASS_INSTALLER` is `256 KiB` (`MAX_INSTALLER_FRAME_BYTES = 262_144`). Every string, list, and buffer is length-checked before allocation or decoding. Zero `.unwrap()`, `.expect()`, unchecked slicing, or narrowing `as` casts on client bytes; malformed frames return an explicit `Error` and drop the peer.
- **Secret handling:** Any passcode or recovery key material stays in zeroizing memory buffers (`zeroize`), is never placed in `argv`, environment variables, logs, or world-readable temp files, and is zeroed immediately after use.

### 3.2 `CLASS_INSTALLER = 22` RPC Operations

| Op | Name | Direction | Bounds / Semantics |
|---|---|---|---|
| `1` | `ProbeHardware` | Request → `HardwareReport` | Triggers/returns BSD-native hardware inventory (firmware mode, Secure Boot/`SetupMode`, TPM tier `T`/`M`/`N`, bootfb mode, PCI GPUs + matched native kmod, HID count, NICs, audio, battery). Read-only, idempotent. |
| `2` | `ListDisks` | Request → `DiskList { generation: u64, disks: Vec<DiskInfo> }` | Max 64 disks, max 128 partitions/disk. Each `DiskInfo` carries an immutable **`DiskIdentity`** plus detected OS/partition signatures (BitLocker, NTFS, MSR, WinRE, ESP, ext4/btrfs/XFS, LUKS, LVM, ZFS, UFS). |
| `3` | `ValidatePlan` | `InstallPlan` → `PlanValidation` | Pure validation (writes nothing). Verifies live-media block, active-mount block, 1 MiB / 4 KiB alignment, ESP ≥ 512 MiB (new) / ≥ 32 MiB free (shared), shrink bounds, username/hostname/timezone/keymap allowlists. Returns `{ resolved_ops, warnings, destructive_targets, plan_hash: [u8; 32], confirm_challenge }`. |
| `4` | `ArmInstall` | `ArmRequest` → `ArmResult` | Requires `{ plan_hash, target_identities: Vec<DiskIdentity>, typed_disk_ack: String }`. Re-reads live GEOM XML to prove `DiskIdentity` (`dev_node`, `serial`, `wwn_or_eui64`, `total_bytes`, `generation`) has not changed and verifies `typed_disk_ack == confirm_challenge` (exact match, e.g. `"ERASE nda0"`). Mints a single-use, 60 s `CommitToken([u8; 32])` bound to `(plan_hash, target_identities, generation)`. Any subsequent `ValidatePlan`, `ArmInstall`, or GEOM generation bump invalidates prior tokens. |
| `5` | `ExecuteInstall` | `ExecuteRequest` → stream of `InstallEvent` | Takes `{ plan_hash, commit_token, staged_config }`. Atomically consumes `commit_token`, re-verifies `DiskIdentity` and zero active mounts, runs the 6-stage crash-safe writer (§5.5), and streams bounded `InstallEvent::{ StageProgress, LogLine, Completed, Failed }` messages. |
| `6` | `CancelInstall` | Request → `CancelResult` | Safe abort before Stage 2 destructive writes (or clean rollback/unmount after Stage 3/4 failure). Refuses mid-write corruption if inside a non-interruptible disk format/ESP rename step, returning `CancelResult::Deferred` / `CannotCancelInStage`. |
| `7` | `Reboot` | `RebootMode` → `Ack` | `RebootMode::{ Normal, SafeGraphics, FirmwareSetup, PowerOff }`. Refuses while an install is actively executing unless forced after failure; cleanly unmounts staging paths before invoking `reboot(2)`. |

#### Immutable `DiskIdentity` Structure

```rust
pub struct DiskIdentity {
    pub dev_node: String,           // validated ^[a-z]+[0-9]+$ (e.g. "nda0")
    pub bus_path: String,           // devinfo %location / GEOM path, <= 128 B
    pub model: String,              // <= 128 B sanitized ASCII
    pub serial: String,             // DIOCGIDENT, <= 128 B sanitized ASCII
    pub wwn_or_eui64: Option<String>, // <= 64 B hex
    pub logical_sector_size: u32,   // 512 or 4096
    pub physical_sector_size: u32,  // 512 or 4096
    pub total_bytes: u64,
    pub is_live_media: bool,        // true => hard-blocked by conditord
    pub has_active_mounts: bool,    // true => refused unless unmounted
    pub generation: u64,            // monotonic conditord GEOM snapshot gen
}
```

If a USB disk is unplugged or renumbered between `ListDisks` and `ArmInstall`/`ExecuteInstall`, `generation` and `serial`/`wwn_or_eui64` mismatch and `conditord` fails closed (`Error::DiskTopologyChanged`).

---

## 4. Hardware Probing & Safe-Boot GPU Rollback

### 4.1 BSD-Native Probing

`conditord` gathers hardware facts exclusively through FreeBSD kernel interfaces and Atrium's permissive Rust crates:

| Subsystem | BSD-Native Probe | Classification / Notes |
|---|---|---|
| **PCI / GPU** | `/dev/pci` `PCIOCGETCONF` (`sys/sys/pciio.h`) + read-only `atrium-gpu-probe` (`atrium-gpu-amd/rs/discovery.rs`) | Matches AMD `PCIC_DISPLAY` via IP Discovery table (no hardcoded PCI IDs; RDNA4 verified → `atrium_gpu_amd` trial-eligible; RDNA3/older flagged conservatively). VirtIO GPU (`1af4:1050`) → `atrium_virtio_gpu`. Intel/NVIDIA → `bootfb` (no native driver yet). |
| **Device Tree** | `devinfo(3)` / `atrium-devevents::devctl::devinfo_events` | Bus topology, `%location` for `DiskIdentity`, I2C/ACPI controllers (`ig4`, `iicbus`, `iichid`). |
| **USB & HID** | `ugen` `USB_GET_DEVICEINFO` + `/dev/hidraw*` (`HIDIOCGRDESC`, `HIDIOCGRAWINFO`, `HIDIOCGRAWNAME`) | Counts keyboards, mice, touchpads, touchscreens; excludes FIDO (`0xF1D0`). |
| **Audio** | OSS `SNDCTL_AUDIOINFO` + `dev.pcm.*` sysctls | Detects `snd_hda`, `snd_uaudio`; non-fatal if absent. |
| **Storage** | `kern.geom.confxml` + `DIOCGMEDIASIZE` / `DIOCGSECTORSIZE` / `DIOCGIDENT` / `DIOCGSTRIPESIZE` | Enumerates `nda*`/`nvd*`/`ada*`/`da*`/`mmcsd*`/`vtbd*`, excludes `mmcsd*boot*`/`rpmb`, resolves live-media GEOM parent chain, inspects partition headers read-only. |
| **Firmware & Power** | `machdep.bootmethod` (`UEFI`/`BIOS`), `hw.model`, `hw.physmem`, `hw.acpi.battery.*`, EFI `SecureBoot`/`SetupMode` vars | Determines UEFI vs BIOS install path, RAM/zram sizing, laptop battery/backlight (`backlight`/`acpi_video`) hints. |
| **TPM 2.0** | `atrium-tpm probe` | Interface (CRB/TIS/SPI), manufacturer, firmware version, known-bad check ([tpm-boot.md](tpm-boot.md) §4.6), PCR banks, measured/SB state → Tier `T`, `M`, or `N`. |
| **Network** | `atrium-netconf` (`CLASS_NETCONF = 18`) | Reports Ethernet and Aura Wi-Fi state. Until hardware Wi-Fi drivers (`aura_mt79`, `aura_intel`, `aura_rtw89`) land ([wifi.md](wifi.md)), displays *"No supported Wi-Fi adapter detected — use Ethernet or continue offline"*. |

### 4.2 Target Hardware Profile (`/etc/atrium/hardware.toml`)

`conditord` writes `/etc/atrium/hardware.toml` (`0644 root:wheel`) into the installed root using strict validated tokens:

```toml
schema = 1

[firmware]
boot_method = "uefi"          # "uefi" | "bios-gpt" | "bios-mbr"
tpm_tier_detected = "M"       # "T" | "M" | "N"

[display]
safe_driver = "atrium_bootfb"
native_driver = "atrium_gpu_amd" # "atrium_gpu_amd" | "atrium_virtio_gpu" | "none"
gpu_pci_loc = "pci0:3:0:0"
trial_eligible = true

[input]
kmods = ["hidraw", "iichid", "ig4", "iicbus"]

[audio]
kmods = ["snd_uaudio"]

[power]
kmods = ["backlight", "acpi_video"]
battery_present = false
```

### 4.3 Safe-Boot GPU Rollback (Measured-Boot Compliant)

Per [tpm-boot.md](tpm-boot.md) §5.3, Atrium's signed `BootManifest` (`atrium-boot-manifest/1`) explicitly refuses unsigned `nextboot_enable`, `nextboot_conf`, `module_blacklist`, and `*_load` overrides in `loader.conf`. Therefore, Conditor **never** mutates `loader.conf` or `nextboot.conf` to toggle GPU drivers.

Instead, `atrium_bootfb.ko` is always preloaded in the signed `BootManifest`, and native GPU promotion runs in **rc-stage** (`etc/rc.d/atrium_gpu_trial`) behind a durable state latch `/var/db/atrium/gpu-trial.state` (`0600 root:wheel`):

```mermaid
stateDiagram-v2
    [*] --> BootFbOnly : No supported native GPU
    [*] --> Armed : conditord matches native GPU (writes state=armed)
    Armed --> Pending : First boot rc writes state=pending + fsync, then kldload atrium_gpu_*
    Pending --> Confirmed : Display commit succeeds and user clicks Keep within 15 s
    Pending --> Reverted : Panic / hang / reset, user clicks Revert, or 15 s timeout
    Reverted --> BootFbOnly : Next boot skips native GPU kmod, boots atrium_bootfb + notice
    Confirmed --> Confirmed : Normal boots load native GPU kmod
```

1. **Before `kldload`:** If `/var/db/atrium/gpu-trial.state` reads `state = "armed"`, `atrium_gpu_trial` atomically rewrites it to `state = "pending"` (`write` temp → `fsync` → `rename` → `fsync` parent dir) **before** calling `kldload atrium_gpu_*` (the kmod itself is part of the signed release tree).
2. **Crash / black-screen recovery:** If the native GPU driver panics, hangs, or produces a black screen causing a power-cycle, the next boot observes `state = "pending"` at rc-stage, immediately transitions to `state = "reverted"`, skips loading `atrium_gpu_*`, and boots cleanly into `atrium_bootfb` + Tier-2 CPU `frescod` with a Safe Graphics notice banner.
3. **15-second trusted confirmation sheet:** When `frescod` completes a real `Display::commit` in `state = "pending"`, `atrium-oobe` / `ostiarius` renders a **trusted confirmation sheet** following [atrium-visual-language.md](../design/atrium-visual-language.md) §14.4 & §15 (`opifex-sheet` grammar, drawn by the trusted service, compositor-marked by `frescod` outside app surfaces, and non-themeable) over `vestibulum`:
   - Primary action: **Keep Accelerated Graphics** → atomically writes `state = "confirmed"` (`fsync`).
   - Secondary action: **Revert to Safe Graphics** (or 15-second `ProgressBar` countdown reaching zero) → writes `state = "reverted"` (`fsync`) and cleanly drops back / reboots into `atrium_bootfb`.
4. **Re-trying later:** Users can re-arm a trial from Curia's Devices page after a driver update, reusing the exact same `armed → pending → confirmed/reverted` latch.

---

## 5. Disk, Partitioning, Dual-Boot & Tessera Layout

### 5.1 Supported Devices, Alignment & Live-USB Hard Block

- **Supported disks:** `nda*`/`nvd*` (NVMe), `ada*` (SATA), `da*` (USB/SCSI), `mmcsd*` (eMMC — strictly excluding `mmcsd*boot*` and `mmcsd*rpmb*`), `vtbd*` (VirtIO).
- **Alignment & 4Kn:** All partitions are 1 MiB aligned (`gpart -a 1m`). Tessera operates on 4 KiB sectors natively, and `stand/efi/libefi/efipart.c` scales 512 B offsets to native `Media->BlockSize` on 4Kn drives.
- **Unique GPT labels:** Installed roots mount exclusively by per-install GPT label (`/dev/gpt/atrium-<8-hex-id>`), never by raw device paths (`disk0p2:`, `/dev/ada0p2`).
- **Live-USB GEOM parent hard-block:** `conditord` parses `mount -p` and `kern.geom.confxml` to walk from the live root provider up to its physical disk consumer(s) and marks them `is_live_media = true`. Any disk with `is_live_media == true`, any active mounted partition, active swap, or imported ZFS pool is hard-refused in `ValidatePlan`, `ArmInstall`, and `ExecuteInstall`.

### 5.2 Partition Topologies by Firmware Mode

| Firmware Mode | Partition Table | Partitions & Boot Chain |
|---|---|---|
| **UEFI + GPT** *(arm64 & amd64, 64-bit UEFI — primary)* | GPT (`-a 1m`) | 1. **ESP** (`efi`, `C12A7328-...`): **≥ 512 MiB** FAT32 on new installs (exceeds 4Kn 65,525-cluster ~260 MiB minimum with headroom). Reused untouched when dual-booting.<br>2. **Tessera Root** (`freebsd-ufs` GUID `516e7cb6-6ecf-11d6-8ff8-00022d09712b`, GPT label `atrium-<id>`): formatted via `mkfs-tessera` (BLAKE3, 4 KiB sectors).<br>**Boot:** `\EFI\atrium\loader.efi` (`LOADER_TESSERA_SUPPORT=yes`) + `efibootmgr` entry referencing target partition/device path (`uefi_rootdev`). **Never** clobbers `\EFI\Microsoft\Boot\*` or an existing FreeBSD `/efi/freebsd/loader.env`. Writes fallback `\EFI\BOOT\BOOT{X64,AA64}.EFI` **only** on a fresh Atrium-created ESP (or if absent). |
| **Legacy BIOS + GPT** *(amd64)* | GPT + `pmbr` (optional `gpart set -a active` quirk toggle) | 1. **`512 KiB` `freebsd-boot`** (`gptboot`).<br>2. **`512 MiB` UFS `/boot`** (`freebsd-ufs`, label `atrium-boot-<id>`): required because stock `gptboot` reads UFS only and `stand/i386/loader` lacks `tessera_fsops`. Holds kernel, `tessera_fs.ko`, and `vfs.root.mountfrom="tessera:/dev/gpt/atrium-<id>"`.<br>3. **Tessera Root** (`freebsd-ufs` GUID, label `atrium-<id>`). |
| **Legacy BIOS + MBR** *(amd64, rare / disks ≤ 2 TiB)* | MBR (max 4 primary partitions; FreeBSD requires a primary slice) | Active `0xa5` FreeBSD slice with `bsdlabel`:<br>- `a`: **`512 MiB` UFS `/boot`** (`boot1`/`boot2`, kernel + `tessera_fs.ko`).<br>- `d`: **Tessera Root** (`vfs.root.mountfrom="tessera:/dev/diskid/..."` or slice label). |

*(32-bit IA32 UEFI is explicitly out of scope unless a dedicated tablet target is added later.)*

### 5.3 Swap & Crash Dump Policy

Per [atrium-zram-v2.md](atrium-zram-v2.md) §4.5:

- **`atrium_zram.ko` (`/dev/zram0`) is the sole `swapon` device.** FreeBSD swap has no priorities and stripes evenly across all swap devices; Conditor **never** writes a plain disk `swap` entry to `/etc/fstab`.
- An optional `freebsd-swap` cold-page backing partition may be created only when wired via `atrium_zram_backing` under **GELI one-time encryption (`<partition>.eli`, fresh random key per boot, never plain)**, because written-back pages are plaintext (`atrium-zram/etc/atrium-zram`). If GELI attachment fails at boot, `atrium_zram` falls back cleanly to RAM-only operation without a backing store.
- Target `/etc/rc.conf` always sets `atrium_zram_enable="YES"` and `dumpdev="NO"` so unencrypted RAM and key material are never written to crash dumps.

### 5.4 Dual-Boot Detection & Coexistence

- **Windows:** Read-only signature scan detects BitLocker (`-FVE-FS-` on NTFS), Microsoft Reserved Partition (`E3C9E316-0B5C-4DB8-817D-F92DF00215AE`), WinRE (`DE94BBA4-06D1-4D40-A16A-BFD50179D6AC`), existing ESP (`C12A7328-...`), and hibernated/dirty NTFS (Fast Startup). Before any NTFS shrink or dual-boot placement, Conditor requires a clean NTFS volume, warns the user to disable Fast Startup and confirm their BitLocker recovery key is saved, reuses the existing ESP without formatting, and leaves TPM ownership/lockout untouched.
- **Linux & FreeBSD:** Detects Linux filesystems (`0FC63DAF-...`: ext4, btrfs, XFS, LUKS `LUKS\xba\xbe`), LVM (`E6D6D379-...`), FreeBSD ZFS (`516E7CBA-...`), and UFS (`516E7CB6-...`). Preserves existing partitions and `BootOrder` (offering either default-Atrium or preserve-order + optional `BootNext` one-shot test).

### 5.5 Crash-Safe Installation Write Order

`ExecuteInstall` executes strictly in six stages so an abort or power loss prior to Stage 5 leaves any existing OS bootable:

1. **Pre-flight verify:** Re-verify `DiskIdentity` (`serial`, `wwn_or_eui64`, `total_bytes`, `generation`); refuse if any partition is mounted or any zpool/swap is active on the target.
2. **Partition & format:** Apply partition table (`gpart`) and run `mkfs-tessera` on the Tessera root (plus `newfs` on BIOS UFS `/boot`, and `newfs_msdos -F 32` **only** if creating a brand-new ESP). Existing ESP and UEFI NVRAM remain untouched.
3. **Unpack & configure target root:**
   - Mount target Tessera root (and `/boot` on BIOS) under a root-only (`0700`) staging mountpoint.
   - Unpack base userland, Atrium Laminar kernel, matched fork kmods (`tessera_fs`, `nullfs`, `unionfs`, `tmpfs`, `fdescfs`, `fusefs`, `atrium_zram`, `tpm`, `atrium_bootfb`, plus matched hardware kmods), and SPIR-V bundles (`bundles/atrium-{core,text}`).
   - Install `/usr/local/etc/atrium/{devfs.rules,pf.conf}` and `/etc/atrium/{jaild.policy.toml,volumes.policy.toml,services.d/,session.d/,opifex/root.toml,hardware.toml}` — explicitly omitting `plain_app_data = true` from `volumes.policy.toml`.
   - Provision required system accounts (as built: `_volumes-vk`, §5.6; the others come with their services: `_atrium`, `_volumes-vk` 65053, `_dispensator-vk` 65043, `_fresco-render` 65011, `_ostiarius`, etc.), write `/etc/fstab` (unique GPT label, no plain disk swap), write `/etc/rc.conf` (`atrium_zram_enable="YES"`, `atrium_gpu_trial_enable="YES"`, `dumpdev="NO"`, `oobe_pending="YES"`, optional `atrium_zram_backing` for GELI one-time `.eli` backing only, and `conditord` absent/never enabled), write staged OOBE preferences (timezone, hostname, keymap, optional Work persona & Scratch flags), and arm `/var/db/atrium/gpu-trial.state` if eligible.
   - Explicitly set target `/` permissions to **`0755`** (avoiding Portcullis rejecting policy ancestors under `0775`, [x86_64-port.md](x86_64-port.md)).
   - Run `kldxref <target>/boot/kernel` and `opifex refresh-base` ([opifex.md](opifex.md) decision 12).
4. **Sync, unmount & offline `tessera-fsck`:** `sync`, cleanly `umount` target root (and `/boot`), and execute offline **`tessera-fsck`** against the target partition. Any error aborts the install cleanly without modifying the ESP or NVRAM.
5. **Atomic ESP stage (UEFI) or bootcode install (BIOS):**
   - UEFI: Mount ESP at a root-only (`0700`) mountpoint, create `\EFI\atrium\`, write `\EFI\atrium\loader.efi.tmp`, `fsync` file and directory, atomically `rename` to `\EFI\atrium\loader.efi`. Only if the ESP is newly created by Conditor (or `\EFI\BOOT\BOOT{X64,AA64}.EFI` is absent), atomically stage the fallback copy. Unmount ESP. On error, unlink any `.tmp` files.
   - BIOS: Write `pmbr` + `gptboot` (GPT) or `boot0`/`boot1`/`boot2` (MBR).
6. **NVRAM registration (UEFI):** Register `\EFI\atrium\loader.efi` via `efibootmgr` last (preserving existing entries; optional `BootNext` on dual-boot). Emit `InstallEvent::Completed`.

---

### 5.6 The app platform in the base payload (as built 2026-12-28)

Until 2026-12-28 the payload held no service that can install or start an app, and the installer gates
didn't notice: they add what they need by hand. `build-live-installer.sh` (`stage_app_platform`) now
puts these in `base-os.tar`, all of them or none:

| What | Where on the target |
| --- | --- |
| `atrium-jaild`, `atrium-volumes`(`-cli`), `atrium-portcullisd-daemon`, `portcullisd`, `portcullis`, `opifex`, `opifexd`, `atrium-dispensatord` | `/usr/local/bin`, `opifex-check` in `/usr/local/libexec` |
| their start scripts (`atrium-opifexd` is new) | `/usr/local/etc/rc.d` |
| `jaild.policy.toml` with `allow_rctl = true`; `volumes.policy.toml` without `plain_app_data` (the build stops if it is there) | `/etc/atrium` |
| `pf.conf` | `/usr/local/etc/atrium` |
| `hospes_trap.ko`, and `hospes_trap.ko.sig` when it lies beside the module | `/boot/kernel` |
| with `--trust-dir`: the catalog's `root.toml` and `publishers/*.pem` | `/etc/atrium` |

A full image build stops when one of them is missing. `--stage-only` and `--dry-run` go on without the
platform, say so, and write `app_platform=none` in `STAGING_SUMMARY.txt`. Modules without a signature
are named there too. Every file in the payload belongs to root, whoever ran the build.

`conditord` looks at the unpacked base and turns on what is there (`base_parts`): the services,
pf, `hospes_trap` added to `kld_list`, and `kern.racct.enable="1"` in `loader.conf` (memory limits need it).
A base with only some of the start scripts stops the install before the ESP is touched. The accounts and
folders come at boot (§5.8). When jaild is there it loads the devfs rulesets,
so `devfs_load_rulesets` is `NO`.

The trap module is loaded by rc, not by the boot loader: there the kernel checks its signature under
`kern.kld.require_sig=1`. On a Secure Boot machine the signed boot manifest has to allow the
`kern.racct.enable` tunable.

**Every module needs a signature, FreeBSD's own too.** With `kern.kld.require_sig=1` the kernel also
refuses an unsigned `nullfs`, `unionfs` or `pf`, and `devmatch`'s drivers. The system then boots and
looks healthy, but no app starts and pf has no rules. Whoever makes the base payload signs its whole
`/boot/kernel` with `scripts/sign-kmods.sh --key KEY DIR` (about 770 modules). `conditord` refuses to
install a base with the platform and `require_sig=1` when `nullfs`, `unionfs`, `pf` or `hospes_trap`
is a file there without its `.sig` (`check_module_signatures`); it can't check that a signature is
good, the kernel does. It reads only `loader.conf`: where something else demands signatures (a kenv, the
Secure Boot manifest) an unsigned base installs and then starts no app.

`scripts/installer-apps-vm-check.sh` installs such an image on an empty disk, starts that disk alone
and runs Windows apps on it (peregrinus.md §10.20).

Still missing (the desktop itself is there since §5.8 and §5.9):

- The live medium's own FreeBSD: the payload carries one (§5.7), the medium that runs the installer
  does not yet, so the check runs the installer in a test guest.
- A correct clock: nothing sets it (High before an install that fetches anything).
- A refusal by atrium-volumes itself of `plain_app_data = true` on an installed system. Only the image
  build refuses it; root can still set it later.
- An arm64 run: that image has only been built as a dry run.
- A real catalog root, and signatures by the real boot key.

### 5.7 FreeBSD in the base payload (as built 2026-12-28)

`scripts/freebsd-base.sh` makes the FreeBSD an installed Atrium carries, from our own fork:
`build` compiles the userland with `etc/src.conf.atrium-base` on a Linux host, and
`pack --key KEY --out FILE --ko tessera_fs.ko --ko atrium_ksig.ko` puts the userland, the Atrium kernel and
its modules in one archive. `build-live-installer.sh --freebsd-base FILE` puts that in the image as
`00-freebsd.tar`, first in `MANIFEST.sha256`, so Atrium's own files win over FreeBSD's.
FreeBSD's prebuilt packages were not used: their base utilities need CDDL libraries (libctf, libnvpair).

- **Licences.** `pack` reads every source file the compiler read (from the build's `.depend` files), and the
  yacc and lex grammars its generated sources came from, 53,895 files in all, each to its end. It stops at
  one that names a copyleft licence unless its header offers a permissive one by name, or
  `scripts/freebsd-base-pack.py` names it with
  a reason. Left out for that: ZFS, DTrace, `opensolaris` (CDDL), `linux_ntsync` (a GPL-2.0 header), `atp`
  and `bcm5974` (Apple trackpads) and `snd_emu10k1`/`snd_emu10kx` (their tables come from GPL files), and
  `snd_driver`, which loads all sound drivers at once. ntp stays out too: its programs link three
  LGPL-only files (`contrib/ntp/sntp/libopts`), so **nothing sets the clock from the network yet**, and
  certificate dates (Schannel, Navigator) are judged by the machine's own clock; that is `atrium-time`'s job
  (service-management.md), owed before an install that uses the network ships. A module of ours given with `--ko` is not read.
  Files copied in without compiling (data, scripts, firmware) are not read by it; looked through by hand on
  2026-12-28: none is copyleft-only, and Intel's Wi-Fi firmware may be passed on unmodified. The image does not
  carry a collected list of licence texts yet, which a release needs.
  `scripts/freebsd-base-pack-test.sh` shows on made-up files that the check stops where it should.
- **Signatures.** Every module is signed with KEY, second names (`if_igb.ko -> if_em.ko`) too, since the
  kernel looks for the signature of the name it was asked for. The public half goes into `loader.conf` with
  `kern.kld.require_sig="1"`. Until there is a real boot key this is a development key.
- **What may run as root.** `su`, `passwd` and `login` (while there is a console login), `ping`,
  `traceroute`, and `shutdown` for the empty group `operator`. `pack` stops at any other setuid or setgid
  program. Left out: at, ppp, dma, crontab, authpf, chpass, lock, quota, wall, write, ssh-keysign,
  ulog-helper, mksnap_ffs, btsockstat. cron runs `/etc/crontab` only, and nothing on the system sends mail.
- **Root has no password to log in with.** FreeBSD's own `master.passwd` has an empty one, which lets anyone
  at the console in as root; `pack` sets it to `*`, and conditord refuses any base with an empty password on an
  account that can log in.
- Size: 323 MB unpacked (140 MB of it kernel and modules), 740 signed modules.
- Owners and modes come from the install's own record (`METALOG`), so nobody needs to be root to pack.
  File flags are dropped, so `libc`, `ld-elf.so.1` and the kernel are not `schg` as on stock FreeBSD: only
  the read-only `/boot` and module signatures guard them, not a file flag. A file with no recorded owner stops it.

`wall` is there without its group right, because `shutdown` needs it: it writes its message into a pipe to `wall`, and
without one it sometimes dies of the broken pipe before it tells init (9 of 100 on a busy machine), so that Restart and
Turn Off did nothing. Images built before 2026-12-30 10:00 UTC have the fault.

### 5.8 The login screen and the network in the base payload (as built 2026-12-28)

`build-live-installer.sh` (`stage_login_screen`) adds, all of it or none, what an installed system needs to come
up to Vestibulum with a network address: the service starter (`atrium-portcullisd-bootstrap`), `atrium-tactusd`,
`atrium-frescod`, `atrium-arcad`, `atrium-ostiarius` with their manifests in `/etc/atrium/services.d`,
Vestibulum itself, `atrium-net` with `atrium-netconf`, the console keyboard's hand-over, and the system
policy (`etc/policy.toml`). `conditord` turns their start scripts on, `local_unbound`, and `hidraw`.

**One list of accounts and folders.** Each service's setup used to live in a script of its own that was run by
hand on a development machine. The image has one place, `platform/`: `etc/accounts` (name, uid), and
`etc/atrium-platform.mtree` (folders with owner and mode, in `mtree(8)`'s own format). The start script
`atrium-platform` applies both at every boot, before jaild, because `/var/run` starts empty and an update may
bring a new service. An account that exists under another uid is reported and left alone: its services then
refuse, since they know each other by number. It also gives unbound what `atrium-net` needs of it (the two
settings files, a copy of the certificates, a folder unbound itself can write), because the payload's files all
belong to root, and a `resolv.conf` that names it (`local-unbound-setup` leaves an empty one when there was none). That file is fixed,
so a search domain the network offers is not used. unbound reads what strangers send, so it counts as taken over:
`/var/unbound` is root's and sticky, `conf.d` is root's, and root refuses to write there through a link.
jaild makes each jail's root and folders itself, but never a file: `etc/jail-files` lists the empty files that a
manifest mounts a single file over.

**Order.** Ostiarius starts early, with Fresco, and shows Vestibulum through portcullisd, which starts after the
network. It waits for portcullisd as it does for Fresco.

**Signed bundles in the image.** Fresco draws each client's window in a jail of its own, from the signed bundle
`org.atrium.fresco.renderer`. `scripts/fresco-renderer-image-bundle.sh` makes it on the build host, with the
fonts and the drawing kernels (compiled by `fresco-compute`'s `seed_kernels` example: x86-64-v3 code, the
same on every machine). `--bundle DIR` puts it in the image, and `atrium-platform` installs it with
`opifex install` when its signature file changed. `opifex` checks the signature against
`/etc/atrium/publishers`, so an image without `--trust-dir` draws no windows.

**The bare desktop.** The image also has the window manager, the bar, the dock and the notification shelf with their session
manifests, and nothing else to open: Shankar (2026-12-28) left Files, Settings, Terminal and the other apps
out. Signing in opens those four, and the dock starts what is installed later. Ostiarius asks for a fifth
component, printing's bar item, which the image doesn't have: that is one line in its log. There is no sign-out
in the bar yet (only the control socket's `logout`), and the clock is not set by anything (HANDOFF).

**Sound, notifications, the clipboard and links.** The services behind them are in the image, each in a jail
under its own account: `atrium-lyrad` and `atrium-choragusd` ([lyra-v1.md](lyra-v1.md) §3), `atrium-praecod` and
the shelf that shows its notifications, one per person ([tabula.md](tabula.md) §5.1), `atrium-tabulad`
([tabula.md](tabula.md) §3) and `atrium-monstratord` ([opening-links.md](opening-links.md) §6).
`atrium-platform` keeps `sound(4)` from mixing or converting. Two things are missing on purpose. No app in the image
takes links, so one opens only once an app that takes its kind is installed. The install sheet, which an
`atrium-app:` link to a missing app would open, is not there: its folder is empty and the link is refused.

`scripts/installer-apps-vm-check.sh` checks it from an empty disk.

### 5.9 The screen of an installed system (as built 2026-12-30)

Without a driver for the graphics card, frescod draws on the screen as the firmware set it up (§2.2). The base
payload carries `atrium_bootfb.ko` (`scripts/bootfb-kmod.sh`), and the builder refuses a login screen without it.
`conditord` lists it in `kld_list` rather than in the boot loader's file, so the kernel checks its signature, and
refuses an unsigned one before the disk is made to boot. FreeBSD's own `vtgpu` is turned off: it would take the
firmware's screen away in a virtual machine and give Atrium none.

**The text console is on the same screen.** `vt(4)` paints on that memory whenever something writes to its front
window, and USB and I2C keyboards type into that window as well as into Tactus. Before this step the front window
was `ttyv0`, with a login on it: what a person typed on the desktop, their passcode too, was also typed there as a
login name. Now `atrium-platform` puts `ttyv8` in front before the desktop draws: it has no login and nothing
writes on it. `atrium-tactus-console` holds it while Tactus is up, drops what is typed there, and has the console
give bare key codes, which also turns its shortcuts off (Alt-F1, Ctrl-Alt-Del). When Tactus is down the shortcuts
work again, and Alt-F1 leads to a text login. A kernel panic still shows, because the kernel puts its own window
in front. `daemon -r` starts `atrium-tactus-console` again when it dies; were it to stay away, keys typed on `ttyv8`
would be lost and Alt-F1 dead until a restart, after which Alt-F1 works from the start. An image from before this step
may hold a passcode in `/var/log/auth.log`: `login` writes the name there after repeated failures. A stronger way, not
built: take USB keyboards off `kbdmux` while Tactus is up, as is done for `atkbd0`. `kbdcontrol -A hkbd0` does it and
the event device Tactus reads still delivers (tried 2026-12-30); a keyboard plugged in later joins `kbdmux` by itself and would have to
be taken off again. `moused` is not started for USB mice: the console would draw a second pointer.

A service whose manifest mounts a folder of `/var/run/atrium` does not start unless
`platform/etc/atrium-platform.mtree` makes that folder, even if the service that uses it is not in the image:
frescod stopped starting on installed systems when it gained `gpu-broker-compositor`, and only this check showed it.

Checked by `scripts/installer-apps-vm-check.sh`, whose pictures come from the machine's screen, outside the guest
(`vaahana x86-sys --framebuffer`): 72 of 72 in the cloud and under KVM on girivs-ubuntu, 2026-12-30.

## 6. First-Boot Encryption, TPM Enrollment & Account OOBE

### 6.1 Encryption Architecture

Per [tessera-encryption.md](tessera-encryption.md) §§1, 11 and [tpm-boot.md](tpm-boot.md) §§3–4:

- **Internal Tessera FDE (`/` and `/var`):** Full disk encryption for Tessera is specified in [tessera-fde.md](tessera-fde.md) ([tpm-boot.md](tpm-boot.md) P7). When enabled (default on TPM Tiers `T`/`M`; opt-in passphrase on Tier `N`), Conditor creates a hardened 512 MiB `UfsBoot` (`/boot`, plain `newfs` without Soft Updates, mounted `ro,noatime`, `entropy_boot_file="NO"`), formats `/` and `/var` sealed from sector zero, writes `/boot/fde.hdr` + `/boot/fde.hwm` (with `.bak`), and requires confirmation of a 6×5 Crockford base-32 FDE recovery key. Non-FDE installs keep `/` unsealed so legacy/non-FDE flows continue unchanged.
- **All user data is encrypted at rest by default** in per-person, per-persona **Tessera key groups** (XAES-256-GCM default; XChaCha20-Poly1305 fallback without AES hardware) covering both home folders (`/home/<user>/{Documents,Downloads,...}`) and app overlays (`~/.atrium/...`), enforced by `atrium-volumes` + `arcad` + `/dev/tesserakeys`. While logged out, even `root` cannot read user files or filenames.

### 6.2 First-Boot OOBE Sequence (`atrium-oobe` + `ostiarius` + `arcad` + `portcullisd`)

On first boot of the installed OS (`oobe_pending="YES"`):

1. **GPU Trial Confirmation (§4.3):** If `atrium_gpu_trial` transitioned `armed → pending` and `frescod` committed a frame, present the 15 s trusted confirmation sheet (`Keep Accelerated Graphics` vs `Revert to Safe Graphics`).
2. **TPM & Machine Store Sealing (`arcad`):**
   - `arcad` (sole opener of `/dev/tpm0`, devfs ruleset 32) probes TPM 2.0 and determines the machine's actual target tier: **Tier T** (TPM 2.0 + Atrium Secure Boot), **Tier M** (TPM 2.0 measured), or **Tier N** (no TPM or known-bad firmware per [tpm-boot.md](tpm-boot.md) §4.6).
   - On **Tier T/M**, `arcad` seals `machine.tpm` under `PolicyAuthorize` to the release's signed boot policy (`ATRMBPL2`, target `PCR 4/(7)/9`) and defines the owner-hierarchy NV rollback counter (never taking TPM ownership or altering DA lockout).
   - On **Tier N**, `arcad` retains `machine.key` and `atrium-oobe` displays an honest `warning_fg` notice explaining that the machine lacks TPM protection and recommending adding a FIDO2 security key in Curia.
3. **Account Creation & Mandatory Recovery Key (`ostiarius` → `arcad` `create_with_recovery`):**
   - Finalizes the primary Unix account (`pw useradd` / `pwd_mkdb`, strict `^[a-z][a-z0-9_-]{0,31}$`, `/home/<user>` mode `0700`, no passwordless `root`, no host `sshd` per [homes.md](homes.md) §6).
   - Generates a fresh 16-byte (128-bit) random secret `secret_16B` formatted as a **6×5 Crockford base-32 `RecoveryKeyCard`** with a 22-bit SHA-256 checksum (`XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`, reusing `arca/arcad/src/recovery.rs` and [tessera-encryption.md](tessera-encryption.md) §7.4). Because `arcad`'s `V_CREATE` (`create_with_recovery`) and `V_RECOVER` take a 32-byte recovery key directly as an AEAD/X25519 key (`arca/arcad/src/client.rs`, `arca-store/src/store.rs`), `ostiarius` / `atrium-oobe` deterministically expands `secret_16B` into `recovery[32]` via domain-separated `HKDF-SHA256(salt = "", ikm = secret_16B, info = "atrium/vestibulum/recovery-key/v1")` for both `V_CREATE` and `V_RECOVER`.
   - `ostiarius` computes `a = Argon2id(passcode, salt)` and calls `arcad`'s `create_with_recovery` (`V_CREATE`) with `recovery[32]`. On Tier T/M, `arcad` seals the user secret `s` with `authValue = HKDF(a, "atrium tpm auth")` (authValue-only — **no PCRs** on user keys so OS/firmware updates never lock out a user's passcode) and wraps a backup of the master key under `recovery[32]`.
   - `atrium-oobe` displays the passcode entry and **`RecoveryKeyCard`** inside trusted, compositor-marked, non-themeable surfaces ([atrium-visual-language.md](../design/atrium-visual-language.md) §14.4 & §15), offering Copy, Save to USB (via jailed Capsa), and Print actions. On Tier T/M machines, explicit confirmation (acknowledgement / group-verify gate) is **mandatory** before proceeding ([tpm-boot.md](tpm-boot.md) §4.2, §10 #6).
4. **Optional Secure Boot Key Enrollment (Tier M → Tier T):**
   - If the machine is in `SetupMode == 1`, `atrium-oobe` offers guided Atrium Secure Boot key enrollment (or clean deferral to Curia's Devices page) backed by `atrium-tpm` (`MicrosoftCaPolicy::Pinned2011And2023`), **preserving Microsoft Corporation UEFI CA 2011, Microsoft UEFI CA 2023, and Windows CAs in `db`** ([tpm-boot.md](tpm-boot.md) §6.3) so discrete GPU option ROMs (such as R9700) and Windows dual-boot stay working. Enrolling requires typing `"ENROLL ATRIUM SECURE BOOT"`.
5. **Primary & Optional Work Persona Provisioning (`portcullisd::home::ensure_person`):**
   - `ostiarius` unlocks the newly enrolled store and invokes `portcullisd::home::ensure_person`: creates `files-<person>`, initializes **Personal**'s encrypted Tessera key group domains and `~/.atrium`.
   - If requested during setup, provisions a **Work** persona (custom name + 8-colour `fresco_protocol::persona` token, cross-persona crossing **OFF** in both directions by default per [personas.md](personas.md) §6) and/or enables the **Scratch** developer workspace ([homes.md](homes.md) §5).
6. **Handoff to `vestibulum`:** Clears `oobe_pending`, permanently disables `atrium-oobe`, and transitions cleanly to `vestibulum` (or directly into the newly unlocked Forum desktop session).

**As built on an installed system (2026-12-28).** Steps 3 and 6 run with nothing started by hand:

- `atrium-oobe`'s start script runs after `atrium-platform` and before jaild. It makes the account, without a
  system password (`pw useradd -w no`), and leaves the marker `oobe-pending.toml` in `/var/db/atrium/oobe`,
  which is Ostiarius's.
- **Ostiarius opens the screen.** While the marker is there, it runs `atrium-oobe --first-boot` before it shows
  Vestibulum. The screen runs in Ostiarius's own jail and under its uid: that uid is the one arcad lets make a
  store, so a jail of its own would hold the same authority. It removes the marker when the store is made. If it
  ends in any other way, it is opened again. If the machine stopped after the store was made and before the
  marker was gone, the next start removes the marker and asks nothing.
- **The passcode chosen there is the one Vestibulum accepts.** A person with an Arca store signs in with the
  store's passcode ([arca.md](arca.md) §4.2.1). PAM is asked only about an account without a store: portcullisd,
  which runs it, checks that on disk, also while arcad is down. That lets nobody into an installed system, whose
  accounts have no system password, and the PAM service `atrium-login` refuses an empty one.
- **Ostiarius's jail** may lock memory (the passcode's key is held there on its way to Arca) and sees the app
  registry, which tells it which uid is Vestibulum. Without either nobody can sign in.
- Vestibulum ends only when somebody signed in. Esc and a close request do nothing: nothing would open it again.
  The same goes for a crash of it, which is still open (HANDOFF).
- Copy, Save and Print on the recovery card say that they can't work before the first sign-in, and to write the
  key down: that screen has no right to the clipboard, and no drive or printer service runs yet.

`scripts/installer-apps-vm-check.sh` does all of it on a new disk, typing on an emulated USB keyboard. Signing in
opens the store and makes the person's encrypted folders, and the Windows programs of that check run as that person,
each with its own volume inside them: the image carries `mkfs-tessera` for that, and without it such an app is
refused. The desktop itself is not in the image yet.

---

## 7. Graphical Wizard UX (`1024×768` & `1280×720`)

### 7.1 Atrium Visual Grammar & Performance Budgets

`atrium-install` and `atrium-oobe` adhere strictly to [docs/design/atrium-visual-language.md](../design/atrium-visual-language.md) §§1–10, §14, and §17:

- **Palette & typography:** Cool slate neutrals (`bg_canvas`, `bg_surface`, `bg_elevated`), deep-teal `AppMark` (`brand_bg`, `brand_fg`, `brand_border`), IBM Plex Sans & IBM Plex Mono only, verified `pergola::widgets::phosphor::*` codepoints only, 1 px borders, zero drop shadows.
- **CTA restraint:** **At most `1` solid `accent_fill` CTA per window** (always bottom-right in the action footer; zero `accent_fill` in `HeaderBar`, `StatusBar`, or active `StepRail` rows).
- **Rendering budgets:** **`< 600` persistent chrome scene ops** and **`<= 7` font atlas pages** (`ICONS` 14/16/20, `SANS` 11/13/15, `MONO` 13 = 7 pages — no `10 pt` chrome Sans and no extra `MONO` sizes).
- **Trusted surfaces & appearance (§14.4 & §15):** The 15 s GPU trial confirmation sheet and `atrium-oobe`'s passcode and `RecoveryKeyCard` surfaces are trusted system surfaces drawn by their owning service, marked by `frescod` outside app surfaces, and **non-themeable**. Appearance (Light/Dark) is a single system-wide `frescod` setting.
- **Keyboard parity:** Full Tab / Shift-Tab / Arrow / Space / Enter / Esc navigation on every step ([atrium-visual-language.md](../design/atrium-visual-language.md) §14.3).

### 7.2 Responsive Viewport Layout (`1024×768` & `1280×720`)

```text
+-----------------------------------------------------------------------------+
| HeaderBar (38 px): [AppMark DOWNLOAD_SIMPLE] Install Atrium   [Theme*][Net][Log][Power] |
+---------------------+-------------------------------------------------------+
| StepRail            | Stage (ScrollView, max 760 px centered, 24 px pad)    |
| (200 px @ 1280,     |                                                       |
|  176 px @ 1024)     |   [Step Title & concise summary]                      |
|                     |   [Step content — fits cleanly in 602 px @ 720p]      |
|  1. Welcome         |                                                       |
|  2. Hardware        |                                                       |
|  3. Disks           |                                                       |
|  4. Security        |                                                       |
|  5. Account         |                                                       |
|  6. Review/Install  |                                                       |
|  7. Complete        |                                                       |
+---------------------+-------------------------------------------------------+
| Action Footer (52 px, bg_elevated): [Back / Try Atrium Live]   [Hint] [CTA] |
+-----------------------------------------------------------------------------+
| StatusBar (28 px): Safe Graphics · UEFI GOP 1280×720 · Offline ready | US · Tier M |
+-----------------------------------------------------------------------------+
```

- At `1280×720` (worst-case vertical budget): `38 px` HeaderBar + `602 px` Body + `52 px` Action Footer + `28 px` StatusBar = `720 px`. At `1024×768`, `StepRail` narrows to `176 px` and the Body expands to `650 px`.
- `* [Theme]` drives `frescod`'s system-wide Light/Dark appearance setting **only in fullscreen live-installer mode** (where `forum-bar` is absent); it is hidden when demoted to a floating window inside "Try Atrium Live" Forum mode, where `forum-bar` owns the system appearance toggle ([atrium-visual-language.md](../design/atrium-visual-language.md) §15).

### 7.3 The 7-Step Atrium Signature Flow

1. **Welcome, Language & Keyboard:** Language and keyboard layout pickers + **Live Key & Pointer Check card** (`TextField` for testing symbols/accents, live Shift/Caps indicators, clickable pointer/scroll check tile so users verify input before choosing passcodes). Footer left offers **"Try Atrium Live"**.
2. **Hardware & Display Probe:** Compact 7-row `HardwareCheckRow` grid (all 7 visible without scrolling at `720p`): Firmware/UEFI/Secure Boot + TPM Tier, Display & GPU (active BootFb + matched target `atrium_gpu_*`), HID Input (live hotplug count), Storage Disks, Network (Ethernet / inline `atrium-netconf` Aura Wi-Fi picker + explicit *"100% offline install supported"* note), Audio (`Lyra`/`snd_*`), and Power/Battery. Rev. 2 contrast pills (`success_fg`/`warning_fg`/`danger_fg`) always paired with Phosphor icons + expandable `MONO` detail drawer.
3. **Disk & Visual Partitioning:** Target disk selector displaying `Model · Bus · Capacity · MONO Serial · Device` (live USB visibly locked/disabled). `Segmented` 3 modes: **Guided Erase** (GPT+ESP+Tessera, or BIOS layout), **Dual-Boot Shrink** (free space or non-destructive resize with drag-handle synced to `Stepper`, preserving existing ESP/Windows CAs), and **Custom GPT+MBR** (`VirtualList` partition editor with live alignment/ESP validation). Stacked Before/After **`PartitionBar`** + `danger_fg` warning banner naming exact model, serial, and detected OSes.
4. **Encryption, TPM & Recovery Policy:** Explains default-ON **Tessera Per-Persona Encryption** (XAES-256-GCM), target TPM 2.0 tier (`T`/`M`/`N`) auto-sealing behavior (honest `warning_fg` note on Tier N), and previews the first-boot **`RecoveryKeyCard`** policy (confirming that target-PCR sealing and mandatory 6×5 base-32 recovery key creation run on first boot of the installed OS so live-USB PCRs are never sealed).
5. **Account, Personas & Timezone:** Full name, strict-validated username (`^[a-z][a-z0-9_-]{0,31}$`), hostname, timezone + 12h/24h toggle, **Personal** persona (always provisioned), optional **"Create a Work persona on first boot"** (name + 8-colour picker, cross-persona crossing off by default), and optional **"Enable Scratch developer workspace"**. *(Live installer stages non-secret account/persona choices; passcode entry and `V_CREATE` with `RecoveryKeyCard` execute at first-boot `atrium-oobe` under target PCRs — or inline if configuring a non-TPM/unattended test profile.)*
6. **Review & Install:**
   - *Review phase:* 2×2 summary cards (each with quiet `Edit` jump link) + mini `PartitionBar` + **Destructive Confirmation Gate** (`danger_fg` bordered card listing every affected disk/partition by model and serial; requires typed `"ERASE <dev>"` ack before `ArmInstall` unlocks `Button::destructive("Erase & Install Atrium")`).
   - *Install phase:* `StepRail` locks; determinate `ProgressBar` + 6-stage checklist (§5.5) + expandable live log drawer (`terminal_bg`/`terminal_text`/`font::MONO`, bounded ring buffer) with **"Save Diagnostics Log"** on failure so the user never hits a dead end.
7. **Complete & Reboot:** `SEAL_CHECK` in `success_fg`, remove-install-media reminder, `Restart Now` primary CTA + `Continue in Live Session`, plus clear note that first boot will complete TPM/account setup (and 15 s accelerated-graphics check if a native GPU was matched).

### 7.4 Reusable Chrome & Widgets

- **Reused verbatim:** `atrium-chrome::{AppMark, HeaderBar, StatusBar, CommandPalette}`, `pergola::widgets::{Button, TextField, Checkbox, RadioGroup, Toggle, Segmented, Dropdown, Slider, Stepper, ProgressBar, GroupBox, Section, Dialog, ScrollView, VirtualList, Chip, ListRow, Divider, Dot, Glyph, Label}`, verified `pergola::widgets::phosphor::*` icons (`DOWNLOAD_SIMPLE`, `CHECK_CIRCLE`, `WARNING`, `WARNING_OCTAGON`, `SHIELD_CHECK`, `LOCK_KEY`, `HARD_DRIVE`, `MONITOR`, `CPU`, `USB`, `WIFI_HIGH`, `SPEAKER_HIGH`, `USERS`, `TERMINAL_WINDOW`, `SEAL_CHECK`, `EYE`/`EYE_SLASH`, `COPY`, `PRINTER`).
- **4 new token-pure widgets** (placed in `atrium-chrome` / `pergola::widgets` for cross-app reuse):
  1. **`StepRail`:** Vertical `176–200 px` wizard rail (`Pending`, `Active` with 2 px `accent_mark` bar + `bg_elevated`, `Completed` with `CHECK_CIRCLE` in `success_fg`, `Warning`, `Locked`), keyboard navigable.
  2. **`HardwareCheckRow`:** `36 px` probe row (category icon, title, `MONO` summary, Rev. 2 status pill with icon, expandable `MONO` detail drawer); reusable by Curia's Devices/Diagnostics pages.
  3. **`PartitionBar`:** Interactive `28 px` proportional disk bar with `16 px` minimum sliver clamp (keeps 512 MiB ESP visible/clickable), Before/After stacked mode, optional drag-resize handle synced to `Stepper`, semantic fills (Tessera `brand_bg`/`brand_border`, ESP `info_fg` tint, Existing `bg_surface`, Free `bg_canvas`, Erase `danger_fg` tint); reusable by Scrinium disk tools.
  4. **`RecoveryKeyCard`:** Elevated `LOCK_KEY` card displaying the 6×5 Crockford base-32 grid in `font::MONO` `13 pt` Semibold (staying strictly within the 7-page atlas budget via generous cell padding/tracking rather than adding a `MONO 15 pt` page) with reveal/mask toggle, checksum badge, Copy / Save-to-USB / Print actions, and built-in confirmation/group-verify gate; directly reusable by `vestibulum`, `arcad` flows, `curia`, and `scrinium` sealed sticks.

---

## 8. Vaahana Automated Test Matrix & Wave Plan

### 8.1 Vaahana Verification Architecture & Known Boundaries

All automated VM installer gates run under **Vaahana** (no QEMU) using disposable `cp -c` sparse clones under `/private/tmp/vaahana-mac-heavy.lock`, cleaned up via `scripts/disposable-vm-cleanup.py`:

- **Autonomous cold-boot verification:** Both `vaahana run` (arm64 HVF, `PSCI SYSTEM_OFF`) and `vaahana x86-sys` (amd64 UEFI, ACPI S5 `shutdown -p now`) exit cleanly on poweroff. Harnesses always power off, detach the installer media, and relaunch Vaahana with **only** the installed target disk (`--disk target.raw` or `--nvme target.raw`) to prove autonomous boot.
- **Scripted GUI input & visual evidence:** USB HID injection via `--xhci --usb hid:kbd --usb hid:tablet --control ctl.sock` (`sendkey`, `mouse-move abs`, `mouse-button`) plus `FRESCOD_INPUT_SOCK`; automated screenshots via `FRESCOD_HEADLESS_PNG` or `--gpu WxH --gpu-dump FILE.ppm`.
- **Vaahana boundaries accounted for by design:**
  1. *No NVRAM persistence today:* EDK2 variables live in RAM on both arches, so automated cold-boot tests boot `\EFI\BOOT\BOOT{AA64,X64}.EFI` on fresh ESPs and inspect on-disk ESP files + `efibootmgr` exit/state before poweroff (full NVRAM `BootOrder` survival across reboot waits on optional `--nvram FILE` pflash support).
  2. *No Legacy BIOS / VGA / VESA (`vt_vbe`):* Vaahana is UEFI-only. Legacy BIOS+GPT and BIOS+MBR partition/bootcode layouts (`pmbr`, `gptboot`, `boot0`/`boot1`/`boot2`, UFS `/boot` + `loader.conf`) are verified by byte-level unit/guest tests under Vaahana; actual BIOS+VESA boot smoke is verified on bare metal.
  3. *vTPM 2.0:* Works today on amd64 (`vaahana x86-sys --firmware vaahana-uefi-x86-tpm2.fd --pci --tpm-state dir/` via host `swtpm` → `/dev/tpm0`, PCR 0–9). arm64 runs passphrase-only (Tier N) until `--tpm-state` is added to `vaahana-virt`.

### 8.2 Automated Test Matrix

| # | Scenario | Arch & Vaahana Invocation | Pass Criteria | Current Status |
|---|---|---|---|---|
| **1** | **arm64 UEFI Clean Install (GUI & TUI + autonomous boot)** | `vaahana run --kernel vaahana-uefi.fd --pci --smp 4 --mem 4G --disk target.raw --usb storage:installer.raw,ro --usb hid:kbd --usb hid:tablet --control ctl.sock` (or `--disk installer.raw,ro --disk target.raw`), poweroff → relaunch `--disk target.raw` | Live USB hard-blocked; offline install passes `tessera-fsck`; target boots autonomously into OOBE → `vestibulum`; screenshots captured. | **Ready** (per-disk `,ro` in Wave 1D) |
| **2** | **amd64 UEFI Clean Install (`virtio-blk` + `--nvme`)** | `vaahana x86-sys --firmware vaahana-uefi-x86.fd --pci --smp 4 --mem 4G --disk installer.raw,ro --disk target.raw --net --net-restrict --xhci --usb hid:kbd --usb hid:tablet --control ctl.sock` → ACPI S5 → relaunch `--disk target.raw` (and `--nvme target.raw`) | 100% offline (`--net-restrict`) install succeeds on both `vtbd0` and `nda0`; target boots autonomously with `0755` `/` and `dumpdev="NO"`. | **Ready** |
| **3** | **amd64 Legacy BIOS (GPT & MBR) Layout Verification** | Guest/host unit tests under Vaahana + bare-metal BIOS/VESA smoke | Verifies `pmbr`, 512 KiB `freebsd-boot`, 512 MiB UFS `/boot`, `vfs.root.mountfrom`, MBR active `0xa5` slice, and 2 TiB / 4-primary guards. | **Byte-verified in Vaahana; boot smoke on bare metal** |
| **4** | **Dual-Boot Preservation (Windows + Linux fixture)** | `vaahana x86-sys` / `vaahana run` with pre-built `dualboot_fixture.raw` (existing ESP with `\EFI\Microsoft\Boot\bootmgfw.efi`, BitLocker/NTFS, MSR, WinRE, ext4/LUKS + free space) | Detects all OS/BitLocker signatures; reuses ESP without formatting; fixture partitions & Microsoft ESP files match pre-install SHA-256 bit-for-bit; `\EFI\atrium\loader.efi` staged atomically. | **Ready** (ESP/disk preservation; NVRAM order waits on `--nvram`) |
| **5** | **Encrypted Tessera + TPM2 Sealed Boot & Recovery** | `vaahana x86-sys --firmware vaahana-uefi-x86-tpm2.fd --pci --tpm-state dir/ --disk installer.raw,ro --disk target.raw` → first-boot OOBE → reboot same `--tpm-state` → reboot fresh `--tpm-state` | OOBE seals `machine.tpm` to target PCRs & enforces `RecoveryKeyCard`; same `--tpm-state` unlocks normally; fresh `--tpm-state` (simulated TPM loss) recovers cleanly via 6×5 base-32 code. | **Ready on amd64** (once `vaahana-uefi-x86-tpm2.fd` built); Tier N on arm64 |
| **6** | **Safe-Mode GPU Rollback & Generation Rollback** | Installed target disk (arm64/amd64): inject failed/unconfirmed `gpu-trial.state = pending` + broken Tessera generation rollback via serial loader menu | Next boot detects `pending`, skips native GPU kmod, boots cleanly to `atrium_bootfb` + Tier-2 CPU `frescod` with notice; loader generation rollback boots prior generation with user data intact. | **Ready** |

### 8.3 Wave Delivery Plan (Waves 1–4)

| Wave | Scope | Deliverables & Exit Gate |
|---|---|---|
| **Wave 1** *(Foundations & Safe Graphics)* | Spec, naming, IPC class, universal boot framebuffer, touchscreen HID, Vaahana prereqs | **1A:** `docs/spec/conditor.md`, `docs/NAMING.md`, `aqueduct` `CLASS_INSTALLER = 22`.<br>**1B:** `atrium_bootfb.c` (`EFI_FB`→`VBE_FB`/`vt_simplefb`, 16/24/32 bpp) + `atrium-bootfb-rs` safe blit + `frescod` `BootFb` scanout.<br>**1C:** `tactus` `Class::Touch` (`0x000d_0004`) decoding.<br>**1D:** Vaahana `run --disk PATH,ro` parity + `vaahana-uefi-x86-tpm2.fd` check. |
| **Wave 2** *(Engine, Protocol & TUI)* | `conditor-proto`, `conditord`, `atrium-install-tui`, rc GPU trial latch | Host unit + fuzz tests for `conditor-proto` & GEOM/disk validation; live-USB hard-block & crash-safe 6-stage writer; `etc/rc.d/atrium_gpu_trial`; Vaahana arm64 + amd64 unattended/TUI clean-install gate (`scripts/conditor-tui-vm-gate.sh`). |
| **Wave 3** *(Widgets, GUI Wizard & Live Media)* | 4 reusable chrome widgets, jailed `atrium-install`, live media image builder | `StepRail`, `HardwareCheckRow`, `PartitionBar`, `RecoveryKeyCard` (token-pure, `< 600` ops, `<= 7` atlas pages, `<= 1` `accent_fill` CTA); 7-step `atrium-install` (`1024×768` & `1280×720`, Light/Dark, "Try Atrium Live"); `scripts/build-conditor-live.sh` with preloaded kmods + Tier-2 shader caches; Vaahana scripted GUI install gate (`scripts/conditor-gui-vm-gate.sh`). |
| **Wave 4** *(First-Boot OOBE, Dual-Boot, TPM2 & Bare Metal)* | `atrium-oobe`, `ostiarius`/`arcad` recovery-key wiring, dual-boot & rollback hardening | `atrium-oobe` + `ostiarius` `create_with_recovery` + mandatory 6×5 `RecoveryKeyCard` + 15 s trusted GPU confirmation sheet + MS UEFI CA 2011/2023 Secure Boot guidance; Vaahana dual-boot preservation gate, amd64 `swtpm` TPM2 sealed/recovery gate, GPU rollback fault-injection gate; bare-metal UEFI & BIOS/VESA smoke (including R9700). |

---

## 9. As-Built & Verification Log

### 9.1 Shipped Crates & Components (Waves 1–12)

- **IPC & HID foundations:** `aqueduct` `CLASS_INSTALLER = 22` (`aqueduct/src/classes.rs`), `tactus` `Class::Touch` (`0x000d_0004` touchscreen decoding to `Input::Absolute` + Tip Switch).
- **Universal boot framebuffer & Tier-2 CPU scanout:** `atrium-kmod/bootfb/atrium_bootfb.{h,c}` (EFI GOP → VBE → FDT `simplefb`, 16/24/32 bpp; cross-built against FreeBSD 16 `arm64` kernel source with 0 warnings and verified via live `kldload`/`kldunload`) + `atrium-bootfb-rs` + `frescod/src/bootfb_scanout/`.
- **Reusable wizard chrome:** `atrium-chrome/src/wizard.rs` (`StepRail`, `HardwareCheckRow`, `PartitionBar`, `RecoveryKeyCard`, plus 5 verified Phosphor icons).
- **Ostiarius recovery & GPU rollback primitives:** `portcullis/ostiarius/src/{recovery,gpu_trial}.rs` (16-byte Crockford base-32 → 32-byte `HKDF-SHA256` derivation + atomic `gpu-trial.state` latch).
- **Installer engine & clients:** `conditor/{conditor-proto,conditord,atrium-install,atrium-install-tui}`.
- **First-boot OOBE, rc latches & Settings re-arm:** `atrium-oobe/` (`--gpu-boot-decide`, `--gpu-trial`, `--gpu-trial-arm`, `--provision-account`, `--first-boot`, `--first-boot-cli`, `--recover-cli`, `etc/rc.d/{atrium-gpu-trial,atrium-oobe}`) + Curia Devices page Graphics Driver re-arm (`curia/src/gpu_trial.rs`).
- **Live media & Vaahana VM gates:** `scripts/build-live-installer.sh` (incl. `--from-stage` FreeBSD GPT assembly, clean `loader.env`, `console="comconsole,efi"`, `tmpfs` overlays for `/var/tmp` / `/var/log` / `/atrium/sockets/installer`, `conditord-live` `daemon -f`, read-only `rc.conf` settings `root_rw_mount="NO"` / `varmfs="NO"` / `var_run_autosave="NO"` / `entropy_file="NO"`, Darwin `--no-xattrs`, `atrium.devfs.rules` + `atrium-tpm`/`arcad`/`arca-probe` staging, and `hint.vtgpu.0.disabled="1"` in live `boot/loader.conf`), `scripts/installer-vm-check.sh`, `scripts/installer-amd64-vm-check.sh`, `scripts/installer-coldboot-vm-check.sh`, `scripts/installer-tier-n-ui-vm-check.sh`, `scripts/installer-oobe-tui-vm-check.sh`, `scripts/installer-live-curia-vm-check.sh`, `scripts/installer-full-gui-e2e-vm-check.sh`, `scripts/installer-oobe-provision-vm-check.sh`, `scripts/installer-bootfb-hw-vm-check.sh`, and `scripts/installer-live-tiert-vm-check.sh`.

### 9.2 Verified Vaahana VM Gates

| Gate Script | Target / Harness | Result | Coverage |
|---|---|---|---|
| `scripts/installer-vm-check.sh` | FreeBSD 16 `arm64` HVF | **24/24 PASS** | Live-root hard-block, Guided Erase + offline `tessera-fsck` + atomic ESP staging, Dual-Boot Windows ESP/NTFS bit-for-bit preservation, `gpu-trial.state` crash-rollback, and 6/6 visually inspected `1280×720` PNGs in `scratch/conditor-vm-gate/`. |
| `scripts/installer-amd64-vm-check.sh` | FreeBSD 16 `amd64` `vaahana x86-sys` | **21/21 PASS** | `--net-restrict` offline NVMe (`nda0`) install, real `swtpm` `/dev/tpm0` `Tier M` + `arcad` vault sealing & 6×5 Crockford recovery, and Legacy BIOS+GPT & BIOS+MBR on-disk layout/bootcode/fsck verification. |
| `scripts/installer-coldboot-vm-check.sh` | FreeBSD 16 `arm64` HVF | **20/20 PASS** | Live `atrium-install` ↔ real `conditord` IPC screenshots + Steps 4/6/7, `713 MiB` bootable base OS installed onto `atrium-<8hex>` Tessera root, and two autonomous cold-boots with ONLY `target.raw` attached proving Tessera `/` mount and real `/etc/rc.d/atrium-gpu-trial` (`armed → pending` → unconfirmed reboot → `reverted` + `FRESCOD_SCANOUT=bootfb`). |
| `scripts/installer-tier-n-ui-vm-check.sh` | FreeBSD 16 `arm64` HVF | **13/13 PASS** | Tier N (no-TPM) live OOBE/`arcad` sealing (`machine.key` `0600`, `user.tpm=absent`, `ARCAHDR3`, 6×5 Crockford recovery, anti-downgrade fail-closed `Refused(7)`), live Tier N OOBE Step 1 (`oobe-tier-n-step1.png`), and interactive `FRESCOD_INPUT_SOCK` Light→Dark toggle + Step 1→2→3 navigation (`4/4` `1280×720` PNGs in `scratch/conditor-tier-n-ui-gate/`). |
| `scripts/installer-oobe-tui-vm-check.sh` | FreeBSD 16 `arm64` HVF | **10/10 PASS** | Live `atrium-install-tui` `--probe`/`--list-disks`/`--status`/`--unattended` live-disk refusal against real `conditord`; interactive `FRESCOD_INPUT_SOCK` `atrium-oobe --gpu-trial` Keep (`exit 0`, `confirmed`) & Revert (`exit 2`, `reverted`) + `--gpu-trial-arm` re-arm (`armed`) & invalid token refusal; interactive Tier N `atrium-oobe --first-boot` HID typing + Step 1→2 `RecoveryKeyCard` (`oobe-step2-recovery-card.png`) + `gpu-trial-sheet.png` + real `arcad` vault seal & unlock. |
| `scripts/installer-live-curia-vm-check.sh` | FreeBSD 16 `arm64` HVF | **10/10 PASS** | Real FreeBSD `makefs -t msdos` + `makefs -t ffs -o version=2` + `mkimg -s gpt` assembly via `scripts/build-live-installer.sh --from-stage` (`768.0 MiB` GPT `.raw`, `fsck_msdosfs=0`, `fsck_ffs=0`, `MANIFEST.sha256` `sha256 -q` verified); live `curia` Devices GUI GPU trial re-arm (`curia-devices-reverted.png` → `Retry Accelerated Graphics…` → `curia-devices-confirm.png` → `Arm GPU trial` → `/usr/local/bin/atrium-oobe --gpu-trial-arm` → `state = "armed"` mode `0600` + `curia-devices-armed.png`). |
| `scripts/installer-full-gui-e2e-vm-check.sh` | FreeBSD 16 `arm64` HVF | **12/12 PASS** | Full 7-step interactive GUI E2E install (`atrium-install` ↔ live `conditord` via `FRESCOD_INPUT_SOCK`): Welcome → Hardware → Disks (`vtbd2` clicked) → Account → Review (Shift-typed `ERASE vtbd2`, `Armed OK`) → click `Erase & Install Atrium` → live `conditord` `Completed 100%` → Step 7 Complete (`4/4` PNGs in `scratch/conditor-full-gui-e2e-gate/`), plus 1 MiB GPT/ESP `fsck_msdosfs=0`, `tessera-fsck=0`, `mount -t tessera -o ro` (`/etc/atrium/hardware.toml`, `/var/db/atrium/oobe-pending.toml` `0600`, `/var/db/atrium/gpu-trial.state` `0600`, `/etc/rc.conf`), and live root `vtbd0` untouched. |
| `scripts/installer-oobe-provision-vm-check.sh` | FreeBSD 16 `arm64` HVF | **10/10 PASS** | Root-stage `atrium-oobe --provision-account` & `etc/rc.d/atrium-oobe` parity: rejects reserved `root` (exit 2) & symlinked `oobe-pending.toml`, creates locked `*` user (`pw -w no`, `0700` home), `files-<user>` + `2770` folders, optional Work persona (`files-<user>-work`, `policy.toml` `colour = "orange"`, zero crossings) & Scratch workspace (`workspace.toml` `0600`), atomic `0600 _ostiarius` handoff + idempotent rerun, and unprivileged `_ostiarius` (uid `50093`) `--first-boot-cli` seal & unlink + `arca-probe` unlock. |
| `scripts/installer-bootfb-hw-vm-check.sh` | FreeBSD 16 `arm64` HVF (`--pci --gpu 1280x720 --xhci --usb hid:kbd --usb hid:tablet --hda none --nvme`) | **10/10 PASS** | Real FreeBSD 16 `arm64` `atrium_bootfb.ko` kmod & hardware-rich probe gate: Boot #1 proves fail-closed `ENXIO` on `PixelBltOnly` VirtIO-GPU UEFI GOP and compiles `/boot/dtb/overlays/atrium-simplefb.dtbo` + `/reserved-memory` (`no-map` at `0x80000000`); Boot #2 `kldload` attaches `SimpleFb` `1280×720` `32bpp` (`Bgra8`, `/dev/atrium-bootfb0` mode `0660`), `conditord` probes `SimpleFb` + PCIe `1af4:1050` `AtriumVirtioGpu` (`trial_eligible=true`) + Intel HDA (`pcm0`) + PCIe NVMe `nda0` (`6 GiB`, eligible) + `xhci0` USB HID (`2` `/dev/hidraw*`), `tactusd` enumerates `2` HID devices cleanly, `frescod` `FRESCOD_SCANOUT=bootfb` renders live `atrium-install --step 2` directly into `/dev/atrium-bootfb0` verified by `0x80000000` physical memory readback (`bootfb-real-scanout.png`, `2774` colors) + `--gpu-dump` (`vaahana-bootfb-scanout.png`), and `kldunload` removes `atrium_bootfb` cleanly (`CDEV_GONE=1`). |
| `scripts/installer-live-tiert-vm-check.sh` | FreeBSD 16 `amd64` `vaahana x86-sys` + OVMF-SB + `swtpm` | **16/16 PASS** | Standalone read-only GPT live installer -> offline Conditor guided UEFI install onto blank `--nvme nda0` (Tessera `/` + `merge_loader_conf` + `devfs_load_rulesets="YES"`) -> detach/delete live media -> autonomous cold-boot (`alice` OOBE via `rc.d/atrium-oobe`, `files-alice`, `policy.toml`, P5B `manifest_verified=1` + `pcr9_measured=1`) -> `arcad` TPM devfs ruleset `32` `atrium-oobe --first-boot-cli` `ARCAHDR3` vault seal & `arca-probe` unlock -> live `/dev/efi` `db->KEK->PK` Setup Mode enrolment (`_FVH` persisted) -> OVMF-SB Tier T cold boot (`tier: T`, `kenv sb=1 sm=0 man=1 pcr9=1`, live `PCR4/7/9` match, `kern.kld.require_sig=1`, `rogue_unsigned.ko` refused, clean ACPI shutdown & zero leftover disks). |

### 9.3 Tier N (No-TPM) Behavior Summary

- Hardware without a usable TPM 2.0 (`TpmTier::N`) installs cleanly with zero artificial blockers.
- `atrium-install` and `atrium-oobe` display honest `warning_fg` Tier N notices (never claiming PCR sealing; the `atrium-oobe` footer explicitly reports `passcode + recovery key` instead of `sealed to target PCRs`).
- `arcad` retains `machine.key` and wraps user vaults with Argon2id + the mandatory 6×5 Crockford base-32 recovery key, recommending adding a FIDO2 security key in Curia.
- **Anti-downgrade fail-closed:** If TPM-enrolled state (`machine.tpm`) already exists on disk and `/dev/tpm0` is absent or unavailable, `arcad` refuses to silently downgrade to Tier N.

### 9.4 Remaining Bare-Metal-Only Checks

- Physical R9700 UEFI + TPM 2.0 + `atrium_gpu_amd` 15 s trusted GPU trial smoke.
- Physical Legacy BIOS / VESA `vt_vbefb` boot smoke.
