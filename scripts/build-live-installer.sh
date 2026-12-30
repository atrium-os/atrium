#!/bin/sh
# build-live-installer.sh: build a bootable GPT Atrium OS live installer disk
# image (arm64 default, ARCH=amd64 supported) for USB sticks and Vaahana
# `--usb storage:IMG,ro` / `--disk IMG,ro` testing (docs/spec/conditor.md §2).
#
# Layout (1 MiB aligned GPT):
#   p1: >= 512 MiB FAT32 ESP (\EFI\BOOT\BOOT{AA64,X64}.EFI + \EFI\atrium\loader.efi)
#   p2: Live root partition (GPT label `atrium-live`), Safe Graphics default
#       (`atrium_bootfb` + `FRESCOD_SCANOUT=bootfb`, native `atrium_gpu_*` excluded),
#       5 s loader menu (Safe Graphics / Serial Text Fallback / Verbose Safe ACPI),
#       preloaded HID/audio/USB-NIC kmods, Conditor + OOBE + Fresco + Tactus
#       binaries, Phosphor + IBM Plex fonts, `/etc/atrium/live-media` markers,
#       and SHA-256-verified base OS install payload (`MANIFEST.sha256`).
#
# Usage:
#   sh scripts/build-live-installer.sh [OPTIONS]
#
# Options:
#   --arch <arm64|amd64>    Target architecture (default: $ARCH or arm64)
#   -o, --output <PATH>     Output GPT disk image path
#   --stage-dir <DIR>       Stage filesystem tree into DIR (preserved on exit)
#   --stage-only            Stage & validate tree without building .raw image
#   --from-stage <DIR>      Validate pre-staged DIR and assemble GPT disk image
#   --dry-run               Stage into a temp dir, run all validations, clean up
#   --esp-mib <N>           FAT32 ESP size in MiB (default: 512, minimum: 512)
#   --no-gpu-shaders        Build without bundles/atrium-core's compiled shaders: the image
#                           draws on the processor only
#   --root-mib <N>          Live root partition size in MiB (default: 1024, or what the
#                           stick's own system needs)
#   --root-fs <ufs|tessera> Live root filesystem type (default: ufs for makefs -t ffs)
#   --root-image <PATH>     Prebuilt root filesystem image (required with --root-fs tessera)
#   --loader <PATH>         Override path to loader_lua.efi / loader.efi
#   --payload-tar <PATH>    Use prebuilt base OS tarball for /atrium/install-payload
#   --freebsd-base <TAR>    FreeBSD for the installed system (scripts/freebsd-base.sh pack): userland,
#                           kernel and signed modules. Without it the payload has none, and the
#                           stick has no system of its own either and starts nowhere
#   --bundle <DIR>          A signed bundle the installed system installs at its first boot; may be
#                           given again. Without org.atrium.fresco.renderer
#                           (scripts/fresco-renderer-image-bundle.sh) it gets no login screen.
#   --trust-dir <DIR>       Package trust for the installed system: DIR/root.toml (the catalog's
#                           root) and DIR/publishers/*.pem. Without it no catalog is trusted
#   --fabrica-bins <DIR>    Stage Fabrica-built userspace binaries from DIR (env: FABRICA_BINS)
#   --build-fabrica         Build recipes/sets/live-installer.toml via Fabrica and stage from it
#   -h, --help              Show this help text
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

ARCH_EXPLICIT=0
if [ -n "${ARCH:-}" ]; then
    ARCH_EXPLICIT=1
fi
ARCH="${ARCH:-arm64}"
OUTPUT=""
STAGE_DIR=""
STAGE_DIR_SET=0
STAGE_ONLY=0
DRY_RUN=0
FROM_STAGE=""
FROM_STAGE_SET=0
ESP_MIB=512
ESP_MIB_EXPLICIT=0
ROOT_MIB=1024
ROOT_MIB_EXPLICIT=0
ROOT_FS="ufs"
ROOT_FS_EXPLICIT=0
ROOT_IMAGE=""
LOADER_PATH="${LOADER_PATH:-}"
PAYLOAD_TAR="${PAYLOAD_TAR:-}"
PAYLOAD_TAR_SET=0
TRUST_DIR=""
FREEBSD_BASE=""
BUNDLES=""
FABRICA_BINS="${FABRICA_BINS:-}"
FABRICA_BINS_FLAG_SET=0
BUILD_FABRICA=0
NO_GPU_SHADERS=0

usage() {
    awk 'NR >= 2 && !/^#/ { exit } NR >= 2 { print }' "$0"
}

die() {
    printf 'build-live-installer: error: %s\n' "$*" >&2
    exit 1
}

is_uint() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

normalize_arch() {
    case "$1" in
        arm64|aarch64) printf 'arm64\n' ;;
        amd64|x86_64) printf 'amd64\n' ;;
        *) return 1 ;;
    esac
}

sha256_file() {
    _path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$_path" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$_path" | awk '{print $1}'
    elif command -v sha256 >/dev/null 2>&1; then
        sha256 -q "$_path"
    else
        die "no SHA-256 tool found (need sha256sum, shasum, or sha256)"
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch)
            [ "$#" -ge 2 ] || die "--arch requires a value"
            ARCH="$2"
            ARCH_EXPLICIT=1
            shift
            ;;
        -o|--output)
            [ "$#" -ge 2 ] || die "$1 requires a path"
            OUTPUT="$2"
            shift
            ;;
        --stage-dir)
            [ "$#" -ge 2 ] || die "--stage-dir requires a directory path"
            STAGE_DIR="$2"
            STAGE_DIR_SET=1
            shift
            ;;
        --stage-only)
            STAGE_ONLY=1
            ;;
        --from-stage)
            [ "$#" -ge 2 ] || die "--from-stage requires a directory path"
            [ -n "$2" ] || die "--from-stage requires a non-empty directory path"
            FROM_STAGE="$2"
            FROM_STAGE_SET=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            ;;
        --esp-mib)
            [ "$#" -ge 2 ] || die "--esp-mib requires an integer >= 512"
            ESP_MIB="$2"
            ESP_MIB_EXPLICIT=1
            shift
            ;;
        --root-mib)
            [ "$#" -ge 2 ] || die "--root-mib requires an integer >= 256"
            ROOT_MIB="$2"
            ROOT_MIB_EXPLICIT=1
            shift
            ;;
        --root-fs)
            [ "$#" -ge 2 ] || die "--root-fs requires 'ufs' or 'tessera'"
            ROOT_FS="$2"
            ROOT_FS_EXPLICIT=1
            shift
            ;;
        --root-image)
            [ "$#" -ge 2 ] || die "--root-image requires a file path"
            ROOT_IMAGE="$2"
            shift
            ;;
        --loader)
            [ "$#" -ge 2 ] || die "--loader requires a file path"
            LOADER_PATH="$2"
            shift
            ;;
        --payload-tar)
            [ "$#" -ge 2 ] || die "--payload-tar requires a file path"
            PAYLOAD_TAR="$2"
            PAYLOAD_TAR_SET=1
            shift
            ;;
        --freebsd-base)
            [ "$#" -ge 2 ] || die "--freebsd-base requires a file path"
            [ -f "$2" ] || die "--freebsd-base: no such file: $2"
            FREEBSD_BASE="$2"
            shift
            ;;
        --bundle)
            [ $# -ge 2 ] || die "--bundle requires a packed, signed bundle directory"
            [ -f "$2/atrium.toml.sig" ] || die "--bundle: not a signed bundle: $2"
            BUNDLES="$BUNDLES
$2"
            shift
            ;;
        --trust-dir)
            [ "$#" -ge 2 ] || die "--trust-dir requires a directory path"
            [ -f "$2/root.toml" ] || die "--trust-dir: no $2/root.toml"
            TRUST_DIR="$2"
            shift
            ;;
        --fabrica-bins)
            [ "$#" -ge 2 ] || die "--fabrica-bins requires a directory path"
            [ -n "$2" ] || die "--fabrica-bins requires a non-empty directory path"
            FABRICA_BINS="$2"
            FABRICA_BINS_FLAG_SET=1
            shift
            ;;
        --no-gpu-shaders)
            NO_GPU_SHADERS=1
            ;;
        --build-fabrica)
            BUILD_FABRICA=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1"
            ;;
    esac
    shift
done

ARCH="$(normalize_arch "$ARCH")" \
    || die "unsupported ARCH '$ARCH' (expected arm64 or amd64)"

case "$ROOT_FS" in
    ufs|tessera) ;;
    *) die "--root-fs must be 'ufs' or 'tessera', got '$ROOT_FS'" ;;
esac

SUMMARY_ARCH=""
SUMMARY_ROOT_FS=""
SUMMARY_ESP_MIB=""
SUMMARY_ROOT_MIB=""
SUMMARY_EFI_FALLBACK=""
SUMMARY_PAYLOAD=""
SUMMARY_PAYLOAD_SHA256=""

if [ "$FROM_STAGE_SET" -eq 1 ]; then
    [ "$DRY_RUN" -eq 0 ] || die "--from-stage cannot be combined with --dry-run"
    [ "$STAGE_ONLY" -eq 0 ] || die "--from-stage cannot be combined with --stage-only"
    [ "$STAGE_DIR_SET" -eq 0 ] && [ -z "$STAGE_DIR" ] \
        || die "--from-stage cannot be combined with --stage-dir"
    [ "$PAYLOAD_TAR_SET" -eq 0 ] && [ -z "$PAYLOAD_TAR" ] \
        || die "--from-stage cannot be combined with --payload-tar"
    [ -z "$FREEBSD_BASE" ] \
        || die "--from-stage cannot be combined with --freebsd-base"
    [ -z "$BUNDLES" ] || die "--from-stage cannot be combined with --bundle"
    [ "$BUILD_FABRICA" -eq 0 ] \
        || die "--from-stage cannot be combined with --build-fabrica"
    [ "$FABRICA_BINS_FLAG_SET" -eq 0 ] \
        || die "--from-stage cannot be combined with --fabrica-bins"

    [ -d "$FROM_STAGE" ] || die "--from-stage directory not found: $FROM_STAGE"
    STAGE="$FROM_STAGE"
    ESP_STAGE="$STAGE/esp"
    ROOT_STAGE="$STAGE/root"
    PAYLOAD_STAGE="$ROOT_STAGE/atrium/install-payload"
    SUMMARY_FILE="$STAGE/STAGING_SUMMARY.txt"

    [ -d "$ESP_STAGE" ] || die "--from-stage missing staged ESP directory: $ESP_STAGE"
    [ -d "$ROOT_STAGE" ] || die "--from-stage missing staged root directory: $ROOT_STAGE"
    [ -f "$SUMMARY_FILE" ] || die "--from-stage missing STAGING_SUMMARY.txt: $SUMMARY_FILE"
    [ -d "$PAYLOAD_STAGE" ] || die "--from-stage missing staged payload directory: $PAYLOAD_STAGE"
    [ -f "$PAYLOAD_STAGE/MANIFEST.sha256" ] \
        || die "--from-stage missing MANIFEST.sha256: $PAYLOAD_STAGE/MANIFEST.sha256"

    while IFS= read -r _sline || [ -n "$_sline" ]; do
        case "$_sline" in
            ''|'#'*) continue ;;
            *=*)
                _skey="${_sline%%=*}"
                _sval="${_sline#*=}"
                case "$_skey" in
                    arch) SUMMARY_ARCH="$_sval" ;;
                    root_fs) SUMMARY_ROOT_FS="$_sval" ;;
                    esp_mib) SUMMARY_ESP_MIB="$_sval" ;;
                    root_mib) SUMMARY_ROOT_MIB="$_sval" ;;
                    efi_fallback) SUMMARY_EFI_FALLBACK="$_sval" ;;
                    payload) SUMMARY_PAYLOAD="$_sval" ;;
                    payload_sha256) SUMMARY_PAYLOAD_SHA256="$_sval" ;;
                esac
                ;;
        esac
    done < "$SUMMARY_FILE"

    if [ -n "$SUMMARY_ARCH" ]; then
        SUMMARY_ARCH_NORM="$(normalize_arch "$SUMMARY_ARCH")" \
            || die "STAGING_SUMMARY.txt has unsupported arch='$SUMMARY_ARCH'"
        if [ "$ARCH_EXPLICIT" -eq 1 ]; then
            [ "$ARCH" = "$SUMMARY_ARCH_NORM" ] \
                || die "arch mismatch: requested '$ARCH' but STAGING_SUMMARY.txt has arch='$SUMMARY_ARCH_NORM'"
        else
            ARCH="$SUMMARY_ARCH_NORM"
        fi
    fi

    if [ -n "$SUMMARY_ROOT_FS" ]; then
        case "$SUMMARY_ROOT_FS" in
            ufs|tessera) ;;
            *) die "STAGING_SUMMARY.txt has unsupported root_fs='$SUMMARY_ROOT_FS'" ;;
        esac
        if [ "$ROOT_FS_EXPLICIT" -eq 1 ]; then
            [ "$ROOT_FS" = "$SUMMARY_ROOT_FS" ] \
                || die "root_fs mismatch: --root-fs='$ROOT_FS' but STAGING_SUMMARY.txt has root_fs='$SUMMARY_ROOT_FS'"
        else
            ROOT_FS="$SUMMARY_ROOT_FS"
        fi
    fi

    if [ "$ESP_MIB_EXPLICIT" -eq 0 ] && [ -n "$SUMMARY_ESP_MIB" ]; then
        is_uint "$SUMMARY_ESP_MIB" \
            || die "STAGING_SUMMARY.txt has invalid esp_mib='$SUMMARY_ESP_MIB'"
        ESP_MIB="$SUMMARY_ESP_MIB"
    fi
    if [ "$ROOT_MIB_EXPLICIT" -eq 0 ] && [ -n "$SUMMARY_ROOT_MIB" ]; then
        is_uint "$SUMMARY_ROOT_MIB" \
            || die "STAGING_SUMMARY.txt has invalid root_mib='$SUMMARY_ROOT_MIB'"
        ROOT_MIB="$SUMMARY_ROOT_MIB"
    fi
fi

case "$ARCH" in
    arm64)
        RUST_TARGET="aarch64-unknown-freebsd"
        EFI_FALLBACK="BOOTAA64.EFI"
        SYSROOT_DEFAULT="$ROOT/sysroot"
        AMD64_BUS_KMODS=0
        ;;
    amd64)
        RUST_TARGET="x86_64-unknown-freebsd"
        EFI_FALLBACK="BOOTX64.EFI"
        SYSROOT_DEFAULT="$ROOT/sysroot-amd64"
        AMD64_BUS_KMODS=1
        ;;
esac

if [ "$FROM_STAGE_SET" -eq 1 ] && [ -n "$SUMMARY_EFI_FALLBACK" ]; then
    [ "$SUMMARY_EFI_FALLBACK" = "$EFI_FALLBACK" ] \
        || die "STAGING_SUMMARY.txt efi_fallback='$SUMMARY_EFI_FALLBACK' mismatches expected '$EFI_FALLBACK' for arch='$ARCH'"
fi

is_uint "$ESP_MIB" || die "--esp-mib must be an integer, got '$ESP_MIB'"
[ "$ESP_MIB" -ge 512 ] || die "--esp-mib must be >= 512 MiB per docs/spec/conditor.md §5.2 (got $ESP_MIB)"
is_uint "$ROOT_MIB" || die "--root-mib must be an integer, got '$ROOT_MIB'"
[ "$ROOT_MIB" -ge 256 ] || die "--root-mib must be >= 256 MiB (got $ROOT_MIB)"

if [ -z "$OUTPUT" ]; then
    OUTPUT="$ROOT/scratch/atrium-live-installer-${ARCH}.raw"
fi

# Manage staging / image-work directory lifetime: only delete temp dirs we created ourselves.
OWNED_TMP_DIR=""
cleanup() {
    if [ -n "$OWNED_TMP_DIR" ] && [ -d "$OWNED_TMP_DIR" ]; then
        rm -rf "$OWNED_TMP_DIR"
    fi
}
trap cleanup EXIT INT TERM

if [ "$FROM_STAGE_SET" -eq 1 ]; then
    OWNED_TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/atrium-live-imgwork.XXXXXX")"
    IMG_WORK="$OWNED_TMP_DIR"
else
    if [ "$BUILD_FABRICA" -eq 1 ] && [ -n "$FABRICA_BINS" ]; then
        die "--build-fabrica cannot be combined with --fabrica-bins / FABRICA_BINS"
    fi
    if [ -n "$FABRICA_BINS" ] && { [ -L "$FABRICA_BINS" ] || [ ! -d "$FABRICA_BINS" ]; }; then
        die "--fabrica-bins must be an existing real directory (symlinks refused): $FABRICA_BINS"
    fi
    if [ -n "$STAGE_DIR" ]; then
        mkdir -p "$STAGE_DIR"
        STAGE="$STAGE_DIR"
    else
        OWNED_TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/atrium-live-stage.XXXXXX")"
        STAGE="$OWNED_TMP_DIR"
    fi

    ESP_STAGE="$STAGE/esp"
    ROOT_STAGE="$STAGE/root"
    PAYLOAD_STAGE="$ROOT_STAGE/atrium/install-payload"
    IMG_WORK="$STAGE/work"

    rm -rf "$ESP_STAGE" "$ROOT_STAGE" "$IMG_WORK"
    mkdir -p \
        "$ESP_STAGE/EFI/BOOT" \
        "$ESP_STAGE/EFI/atrium" \
        "$ESP_STAGE/EFI/freebsd" \
        "$ROOT_STAGE/boot/kernel" \
        "$ROOT_STAGE/boot/lua" \
        "$ROOT_STAGE/etc/atrium" \
        "$ROOT_STAGE/etc/rc.d" \
        "$ROOT_STAGE/usr/local/bin" \
        "$ROOT_STAGE/usr/local/share/atrium/bundles" \
        "$ROOT_STAGE/usr/share/fonts/atrium/phosphor" \
        "$ROOT_STAGE/usr/share/fonts/atrium/ibm-plex" \
        "$ROOT_STAGE/usr/local/share/fonts/phosphor" \
        "$ROOT_STAGE/atrium/sockets/installer" \
        "$ROOT_STAGE/var/db/atrium" \
        "$ROOT_STAGE/var/run" \
        "$ROOT_STAGE/tmp" \
        "$ROOT_STAGE/dev" \
        "$PAYLOAD_STAGE" \
        "$IMG_WORK"

    chmod 0755 "$ROOT_STAGE" "$ROOT_STAGE/atrium/sockets/installer"
    chmod 1777 "$ROOT_STAGE/tmp"

# ── 1. Resolve & stage UEFI bootloader (\EFI\BOOT\BOOT{AA64,X64}.EFI + \EFI\atrium\loader.efi) ──
if [ -z "$LOADER_PATH" ]; then
    if [ "$ARCH" = "arm64" ]; then
        set -- \
            "/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi" \
            "$HOME/atrium-vm/klp-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi" \
            "$SYSROOT_DEFAULT/boot/loader_lua.efi" \
            "$SYSROOT_DEFAULT/boot/loader.efi" \
            "/boot/loader_lua.efi" \
            "/boot/loader.efi"
    else
        set -- \
            "/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi" \
            "$HOME/atrium-vm/klp-obj-amd64/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi" \
            "$SYSROOT_DEFAULT/boot/loader_lua.efi" \
            "$SYSROOT_DEFAULT/boot/loader.efi" \
            "/boot/loader_lua.efi" \
            "/boot/loader.efi"
    fi
    for cand in "$@"; do
        if [ -f "$cand" ]; then
            LOADER_PATH="$cand"
            break
        fi
    done
fi

LOADER_STUB=0
if [ -n "$LOADER_PATH" ] && [ -f "$LOADER_PATH" ]; then
    cp "$LOADER_PATH" "$ESP_STAGE/EFI/atrium/loader.efi"
    cp "$LOADER_PATH" "$ESP_STAGE/EFI/BOOT/$EFI_FALLBACK"
    cp "$LOADER_PATH" "$ROOT_STAGE/boot/loader.efi"
    chmod 0644 "$ESP_STAGE/EFI/atrium/loader.efi" "$ESP_STAGE/EFI/BOOT/$EFI_FALLBACK" "$ROOT_STAGE/boot/loader.efi"
elif [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ]; then
    LOADER_STUB=1
    printf 'ATRIUM_LIVE_LOADER_DRYRUN_STUB_%s\n' "$ARCH" > "$ESP_STAGE/EFI/atrium/loader.efi"
    cp "$ESP_STAGE/EFI/atrium/loader.efi" "$ESP_STAGE/EFI/BOOT/$EFI_FALLBACK"
    cp "$ESP_STAGE/EFI/atrium/loader.efi" "$ROOT_STAGE/boot/loader.efi"
    chmod 0644 "$ESP_STAGE/EFI/atrium/loader.efi" "$ESP_STAGE/EFI/BOOT/$EFI_FALLBACK" "$ROOT_STAGE/boot/loader.efi"
else
    die "UEFI loader_lua.efi / loader.efi not found (pass --loader PATH or use --dry-run)"
fi

cat > "$ESP_STAGE/EFI/freebsd/loader.env" <<'EOF'
# Live installer ESP leaves rootdev/currdev unset so loader_lua.efi walks the
# boot device's GPT partitions automatically regardless of USB/NVMe/VirtIO bus.
EOF
chmod 0644 "$ESP_STAGE/EFI/freebsd/loader.env"

# ── 2. Generate live loader.conf (Safe Graphics default, 5 s menu, zero atrium_gpu_*) ──
cat > "$ROOT_STAGE/boot/loader.conf" <<EOF
# Atrium OS Live Installer loader.conf (docs/spec/conditor.md §2)
# Boots Safe Graphics by default with a 5-second bootloader menu.
# Native GPU drivers (atrium_gpu_*) are intentionally excluded on live media.
kernel="kernel"
module_path="/boot/kernel"
console="comconsole,efi"
autoboot_delay="5"
boot_multicons="YES"
loader_brand="none"
loader_logo="none"
loader_menu_title="Atrium OS Live Installer"
vfs.root.mountfrom="${ROOT_FS}:/dev/gpt/atrium-live"
kern.sched.name="Laminar"
conditor.mode="gui"

# Safe Graphics firmware linear framebuffer (EFI GOP / VBE / simplefb)
atrium_bootfb_load="YES"

# Disable FreeBSD GENERIC's in-tree vtgpu0 so it neither hangs on VirtIO-GPU
# VMs nor hijacks PCIe 1af4:1050 ahead of Atrium Safe Graphics / trial probe.
hint.vtgpu.0.disabled="1"

# Core filesystems, zram swap, and TPM 2.0 probe support
tessera_fs_load="YES"
nullfs_load="YES"
unionfs_load="YES"
tmpfs_load="YES"
fdescfs_load="YES"
fusefs_load="YES"
atrium_zram_load="YES"
tpm_load="YES"

# HID & laptop input buses
hidraw_load="YES"
iichid_load="YES"
EOF

if [ "$AMD64_BUS_KMODS" -eq 1 ]; then
    cat >> "$ROOT_STAGE/boot/loader.conf" <<'EOF'
ig4_load="YES"
iicbus_load="YES"
EOF
fi

cat >> "$ROOT_STAGE/boot/loader.conf" <<'EOF'

# Audio (non-fatal if absent)
snd_uaudio_load="YES"

# USB Ethernet NIC dongles
if_ure_load="YES"
if_cdce_load="YES"
if_axge_load="YES"
EOF
chmod 0644 "$ROOT_STAGE/boot/loader.conf"

# Mirror loader.conf onto the ESP so standalone ESP inspection & loader overrides see it.
mkdir -p "$ESP_STAGE/EFI/atrium"
cp "$ROOT_STAGE/boot/loader.conf" "$ESP_STAGE/EFI/atrium/loader.conf"
chmod 0644 "$ESP_STAGE/EFI/atrium/loader.conf"

# ── 3. Generate 5-second Lua boot menu (Safe Graphics / Serial Text Fallback / Verbose Safe ACPI) ──
cat > "$ROOT_STAGE/boot/lua/conditor-menu.lua" <<'EOF'
-- Atrium OS Live Installer bootloader menu (docs/spec/conditor.md §2.1)
-- Default countdown: 5 seconds -> Safe Graphics (atrium_bootfb).
local core = require("core")
local menu = require("menu")

local conditor_entries = {
    {
        entry_type = core.MENU_ENTRY,
        name = "Install Atrium",
        func = function()
            loader.setenv("conditor.mode", "gui")
            loader.setenv("atrium_bootfb_load", "YES")
            core.boot()
        end,
    },
    {
        entry_type = core.MENU_ENTRY,
        name = "Install in text mode",
        func = function()
            loader.setenv("console", "comconsole,efi")
            loader.setenv("conditor.mode", "tui")
            core.boot()
        end,
    },
    {
        entry_type = core.MENU_ENTRY,
        name = "Install, verbose start",
        func = function()
            loader.setenv("boot_verbose", "YES")
            loader.setenv("debug.acpi.disabled", "thermal")
            loader.setenv("conditor.mode", "gui")
            core.boot()
        end,
    },
}

-- menu.run() draws menu.default, which the menu module set to its own welcome.
menu.welcome = {
    entries = conditor_entries,
}
menu.default = menu.welcome
EOF
chmod 0644 "$ROOT_STAGE/boot/lua/conditor-menu.lua"

# ── 4. Stage live markers, live session env, fstab, rc.conf, and rc.d scripts ──
cat > "$ROOT_STAGE/etc/atrium/live-media" <<EOF
# Atrium OS read-only live installer marker (docs/spec/conditor.md §3.1)
mode=live-installer
arch=${ARCH}
EOF
cp "$ROOT_STAGE/etc/atrium/live-media" "$ROOT_STAGE/etc/atrium/live-media.marker"
chmod 0644 "$ROOT_STAGE/etc/atrium/live-media" "$ROOT_STAGE/etc/atrium/live-media.marker"

cat > "$ROOT_STAGE/etc/atrium/live-session.env" <<'EOF'
FRESCOD_SCANOUT=bootfb
FRESCOD_SPLIT=0
CONDITOR_SOCKET=/atrium/sockets/installer/conditord.sock
CONDITOR_LIVE_MARKER=/etc/atrium/live-media.marker
EOF
chmod 0644 "$ROOT_STAGE/etc/atrium/live-session.env"

cat > "$ROOT_STAGE/etc/fstab" <<EOF
# Atrium OS Live Installer /etc/fstab (read-only live root + tmpfs overlays; no disk swap)
/dev/gpt/atrium-live	/				${ROOT_FS}	ro		0	0
tmpfs			/tmp				tmpfs		rw,mode=1777	0	0
tmpfs			/var/run			tmpfs		rw		0	0
tmpfs			/var/tmp			tmpfs		rw,mode=1777	0	0
tmpfs			/var/log			tmpfs		rw		0	0
tmpfs			/atrium/sockets/installer	tmpfs		rw,mode=0755	0	0
EOF
chmod 0644 "$ROOT_STAGE/etc/fstab"

cat > "$ROOT_STAGE/etc/rc.conf" <<'EOF'
# Atrium OS Live Installer /etc/rc.conf (100% offline-capable, read-only root, Safe Graphics)
hostname="atrium-live"
root_rw_mount="NO"
varmfs="NO"
var_run_autosave="NO"
entropy_file="NO"
entropy_boot_file="NO"
background_fsck="NO"
dumpdev="NO"
atrium_zram_enable="YES"
conditord_enable="YES"
tactusd_enable="YES"
frescod_enable="YES"
frescod_env="FRESCOD_SCANOUT=bootfb"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
update_motd="NO"
EOF
chmod 0644 "$ROOT_STAGE/etc/rc.conf"

cat > "$ROOT_STAGE/etc/rc.d/conditord-live" <<'EOF'
#!/bin/sh
# PROVIDE: conditord_live
# REQUIRE: FILESYSTEMS
# BEFORE: frescod
# KEYWORD: nojail

. /etc/rc.subr

name="conditord_live"
rcvar="conditord_enable"
pidfile="/var/run/conditord.pid"
procname="/usr/local/bin/conditord"
command="/usr/sbin/daemon"
command_args="-f -p ${pidfile} /usr/local/bin/conditord --socket /atrium/sockets/installer/conditord.sock --live-marker /etc/atrium/live-media.marker"
start_precmd="conditord_live_prestart"

conditord_live_prestart()
{
    if [ ! -f /etc/atrium/live-media.marker ]; then
        warn "conditord refused: /etc/atrium/live-media.marker absent"
        return 1
    fi
    pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer
    pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin
    install -d -m 0755 -o root -g wheel /atrium/sockets/installer
}

load_rc_config "$name"
run_rc_command "$1"
EOF
chmod 0755 "$ROOT_STAGE/etc/rc.d/conditord-live"

# Stage atrium-oobe/etc/rc.d/atrium-gpu-trial when present.
GPU_TRIAL_RC_SRC="$ROOT/atrium-oobe/etc/rc.d/atrium-gpu-trial"
GPU_TRIAL_RC_STAGED=0
if [ -f "$GPU_TRIAL_RC_SRC" ]; then
    cp "$GPU_TRIAL_RC_SRC" "$ROOT_STAGE/etc/rc.d/atrium-gpu-trial"
    chmod 0755 "$ROOT_STAGE/etc/rc.d/atrium-gpu-trial"
    GPU_TRIAL_RC_STAGED=1
elif [ "$DRY_RUN" -eq 0 ] && [ "$STAGE_ONLY" -eq 0 ]; then
    die "missing required rc.d script: $GPU_TRIAL_RC_SRC"
fi

# Stage atrium-oobe/etc/rc.d/atrium-oobe when present.
OOBE_RC_SRC="$ROOT/atrium-oobe/etc/rc.d/atrium-oobe"
OOBE_RC_STAGED=0
if [ -f "$OOBE_RC_SRC" ]; then
    cp "$OOBE_RC_SRC" "$ROOT_STAGE/etc/rc.d/atrium-oobe"
    chmod 0755 "$ROOT_STAGE/etc/rc.d/atrium-oobe"
    OOBE_RC_STAGED=1
elif [ "$DRY_RUN" -eq 0 ] && [ "$STAGE_ONLY" -eq 0 ]; then
    die "missing required rc.d script: $OOBE_RC_SRC"
fi

# Stage bootless-update rc.d scripts when present.
ROOT_RW_RC_SRC="$ROOT/etc/rc.d/atrium-root-rw"
ROOT_RW_RC_STAGED=0
if [ -f "$ROOT_RW_RC_SRC" ]; then
    cp "$ROOT_RW_RC_SRC" "$ROOT_STAGE/etc/rc.d/atrium-root-rw"
    chmod 0755 "$ROOT_STAGE/etc/rc.d/atrium-root-rw"
    ROOT_RW_RC_STAGED=1
fi

AB_COMMIT_RC_SRC="$ROOT/etc/rc.d/atrium-ab-commit"
AB_COMMIT_RC_STAGED=0
if [ -f "$AB_COMMIT_RC_SRC" ]; then
    cp "$AB_COMMIT_RC_SRC" "$ROOT_STAGE/etc/rc.d/atrium-ab-commit"
    chmod 0755 "$ROOT_STAGE/etc/rc.d/atrium-ab-commit"
    AB_COMMIT_RC_STAGED=1
fi

LIVEUPD_RC_SRC="$ROOT/etc/rc.d/atrium-liveupd"
LIVEUPD_RC_STAGED=0
if [ -f "$LIVEUPD_RC_SRC" ]; then
    cp "$LIVEUPD_RC_SRC" "$ROOT_STAGE/etc/rc.d/atrium-liveupd"
    chmod 0755 "$ROOT_STAGE/etc/rc.d/atrium-liveupd"
    LIVEUPD_RC_STAGED=1
fi

# ── 5. Stage fonts (Phosphor icon font + IBM Plex Sans/Mono) ──
PHOSPHOR_SRC="$ROOT/fonts/phosphor/Phosphor.ttf"
[ -f "$PHOSPHOR_SRC" ] || die "missing required icon font: $PHOSPHOR_SRC"
cp "$PHOSPHOR_SRC" "$ROOT_STAGE/usr/share/fonts/atrium/phosphor/Phosphor.ttf"
cp "$PHOSPHOR_SRC" "$ROOT_STAGE/usr/local/share/fonts/phosphor/Phosphor.ttf"
chmod 0644 \
    "$ROOT_STAGE/usr/share/fonts/atrium/phosphor/Phosphor.ttf" \
    "$ROOT_STAGE/usr/local/share/fonts/phosphor/Phosphor.ttf"

if [ -d "$ROOT/fonts/ibm-plex" ]; then
    for font_file in "$ROOT/fonts/ibm-plex"/*.ttf; do
        [ -f "$font_file" ] || continue
        cp "$font_file" "$ROOT_STAGE/usr/share/fonts/atrium/ibm-plex/"
        chmod 0644 "$ROOT_STAGE/usr/share/fonts/atrium/ibm-plex/$(basename "$font_file")"
    done
fi

# ── 5b. Stage mandatory frescod SPIR-V shader bundles (atrium-core & atrium-text) ──
CORE_SPV_COUNT=0
TEXT_SPV_COUNT=0
for bundle_name in atrium-core atrium-text; do
    bundle_src="$ROOT/bundles/$bundle_name"
    nspv=0
    if [ -d "$bundle_src" ]; then
        nspv="$(find "$bundle_src" -name '*.spv' | wc -l | tr -d ' ')"
    fi
    if [ "$bundle_name" = "atrium-core" ]; then
        CORE_SPV_COUNT="$nspv"
    else
        TEXT_SPV_COUNT="$nspv"
    fi
    if [ "$nspv" -gt 0 ]; then
        cp -R "$bundle_src" "$ROOT_STAGE/usr/local/share/atrium/bundles/$bundle_name"
    elif [ "$bundle_name" = "atrium-core" ] && [ "$DRY_RUN" -eq 0 ] && [ "$STAGE_ONLY" -eq 0 ] && [ "$NO_GPU_SHADERS" -eq 0 ]; then
        die "bundles/atrium-core has 0 compiled .spv shaders (build with bundles/atrium-core/build.sh); frescod needs them to draw on a GPU (--no-gpu-shaders: an image that draws on the processor only)"
    fi
done

# ── 6. Stage cross-built userspace binaries (Fabrica-first, legacy fallback) ──
FABRICA_BINS_SOURCE="auto"
if [ "$BUILD_FABRICA" -eq 1 ]; then
    [ -f "$ROOT/scripts/lib/fabrica-build.sh" ] \
        || die "--build-fabrica requires $ROOT/scripts/lib/fabrica-build.sh"
    . "$ROOT/scripts/lib/fabrica-build.sh"
    _live_sysroot="$(fabrica_resolve_sysroot "$ARCH" "$ROOT")" \
        || die "--build-fabrica could not resolve FreeBSD $ARCH sysroot (set SYSROOT)"
    if [ -n "${TESSERA_CORE_LIB:-}" ]; then
        [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
            || die "TESSERA_CORE_LIB='$TESSERA_CORE_LIB' is missing libtessera_core.a"
        _live_tcore="$TESSERA_CORE_LIB"
    else
        _live_tcore="$IMG_WORK/tessera-core"
        fabrica_build_tessera_core "$ROOT" "$RUST_TARGET" "$_live_sysroot" "$_live_tcore" \
            || die "--build-fabrica failed to cross-build libtessera_core.a"
    fi
    fabrica_build_set "$ROOT" "$ROOT/recipes/sets/live-installer.toml" \
        "$RUST_TARGET" "$_live_sysroot" \
        "$IMG_WORK/fabrica-out" "$IMG_WORK/fabrica-bins" "" "$_live_tcore" \
        || die "--build-fabrica failed for recipes/sets/live-installer.toml"
    FABRICA_BINS="$IMG_WORK/fabrica-bins"
    FABRICA_BINS_SOURCE="build-fabrica"
elif [ -n "$FABRICA_BINS" ]; then
    FABRICA_BINS_SOURCE="fabrica-bins:$FABRICA_BINS"
fi

STAGED_BINS=0
STAGED_FABRICA_BINS=0
STAGED_LEGACY_BINS=0
MISSING_BINS=""
BOOTSTRAP_FABRICA_BINS="${ATRIUM_FABRICA_BUILD:-$ROOT/.bootstrap-state/fabrica}/fabrica-bins"
if [ "$ARCH" = "arm64" ]; then
    EXPECTED_ELF_ARCH="ARM aarch64"
else
    EXPECTED_ELF_ARCH="x86-64"
fi

verify_staged_elf_arch() {
    _vpath="$1"
    _vsrc_label="$2"
    if command -v file >/dev/null 2>&1; then
        _vinfo="$(file "$_vpath" 2>/dev/null || true)"
        case "$_vinfo" in
            *"ELF 64-bit"*"$EXPECTED_ELF_ARCH"*) ;;
            *)
                die "cross-arch or non-ELF binary rejected from $_vsrc_label: $_vpath (expected ELF 64-bit $EXPECTED_ELF_ARCH for --arch $ARCH; got: $_vinfo)"
                ;;
        esac
    fi
}

# Where stage_bin and stage_kmod put files: the live root, or the installed
# system's tree while the app platform is staged (section 7).
BIN_DEST="$ROOT_STAGE/usr/local/bin"
KMOD_DEST="$ROOT_STAGE/boot/kernel"

stage_bin() {
    _name="$1"
    _legacy_src="$2"
    _req="$3"
    _chosen=""
    _from_fabrica=0
    _src_label=""

    if [ -n "$FABRICA_BINS" ]; then
        if [ -f "$FABRICA_BINS/$_name" ] && [ ! -L "$FABRICA_BINS/$_name" ]; then
            _chosen="$FABRICA_BINS/$_name"
            _from_fabrica=1
            _src_label="fabrica-bins"
        fi
    else
        if [ -f "$ROOT/build/fabrica-bins-$ARCH/$_name" ] && [ ! -L "$ROOT/build/fabrica-bins-$ARCH/$_name" ]; then
            _chosen="$ROOT/build/fabrica-bins-$ARCH/$_name"
            _from_fabrica=1
            _src_label="build/fabrica-bins-$ARCH"
        elif [ "$ARCH" = "arm64" ] && [ -f "$ROOT/build/fabrica-bins/$_name" ] && [ ! -L "$ROOT/build/fabrica-bins/$_name" ]; then
            _chosen="$ROOT/build/fabrica-bins/$_name"
            _from_fabrica=1
            _src_label="build/fabrica-bins"
        elif [ "$ARCH" = "arm64" ] && [ -f "$BOOTSTRAP_FABRICA_BINS/$_name" ] && [ ! -L "$BOOTSTRAP_FABRICA_BINS/$_name" ]; then
            _chosen="$BOOTSTRAP_FABRICA_BINS/$_name"
            _from_fabrica=1
            _src_label="bootstrap fabrica-bins"
        elif [ "$BUILD_FABRICA" -eq 0 ] && [ -f "$_legacy_src" ]; then
            _chosen="$_legacy_src"
            _from_fabrica=0
            _src_label="legacy target"
        fi
    fi

    if [ -n "$_chosen" ]; then
        if [ "$_from_fabrica" -eq 1 ]; then
            verify_staged_elf_arch "$_chosen" "$_src_label"
        fi
        cp "$_chosen" "$BIN_DEST/$_name"
        chmod 0755 "$BIN_DEST/$_name"
        STAGED_BINS=$((STAGED_BINS + 1))
        if [ "$_from_fabrica" -eq 1 ]; then
            STAGED_FABRICA_BINS=$((STAGED_FABRICA_BINS + 1))
        else
            STAGED_LEGACY_BINS=$((STAGED_LEGACY_BINS + 1))
        fi
    else
        MISSING_BINS="${MISSING_BINS} ${_name}"
        if [ "$BUILD_FABRICA" -eq 1 ]; then
            die "--build-fabrica did not produce binary for $RUST_TARGET: $_name"
        elif [ -n "$FABRICA_BINS" ] && [ "$_req" = "1" ]; then
            die "missing required binary for $RUST_TARGET in --fabrica-bins ($FABRICA_BINS): $_name"
        elif [ "$_req" = "1" ] && [ "$DRY_RUN" -eq 0 ] && [ "$STAGE_ONLY" -eq 0 ]; then
            die "missing cross-built binary for $RUST_TARGET: $_name (checked Fabrica bins and $_legacy_src)"
        fi
    fi
}

stage_bin "conditord"          "$ROOT/conditor/target/$RUST_TARGET/release/conditord"          1
stage_bin "atrium-install"     "$ROOT/conditor/target/$RUST_TARGET/release/atrium-install"     1
stage_bin "atrium-install-tui" "$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui" 1
stage_bin "atrium-oobe"        "$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"     1
stage_bin "frescod"            "$ROOT/frescod/target/$RUST_TARGET/release/frescod"             1
stage_bin "tactusd"            "$ROOT/tactus/target/$RUST_TARGET/release/tactusd"              1
stage_bin "mkfs-tessera"       "$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera" 0
stage_bin "tessera-fsck"       "$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck" 0
stage_bin "atrium-liveupd"     "$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd" 0
stage_bin "klpctl"             "$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl"             0
stage_bin "atrium-tpm"         "$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm"    0
stage_bin "arcad"              "$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"              0
stage_bin "arca-probe"         "$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe"         0

# Stage tessera_fs.ko, atrium_ksig.ko and atrium_bootfb.ko into /boot/kernel when built on the host.
stage_kmod() {
    _ko="$1"
    shift
    for _cand in "$@"; do
        if [ -f "$_cand" ]; then
            cp "$_cand" "$KMOD_DEST/$_ko"
            chmod 0555 "$KMOD_DEST/$_ko"
            # The signature the kernel asks for under kern.kld.require_sig=1
            # (bootless-updates.md §S5.1), made with `atrium-klp sign --kind kmod`.
            if [ -f "$_cand.sig" ]; then
                cp "$_cand.sig" "$KMOD_DEST/$_ko.sig"
                chmod 0444 "$KMOD_DEST/$_ko.sig"
            fi
            return 0
        fi
    done
    return 0
}
if [ "$ARCH" = "arm64" ]; then
    KLP_OBJ_DIR="$HOME/atrium-vm/klp-obj"
    KLP_MACH_ARCH="arm64.aarch64"
else
    KLP_OBJ_DIR="$HOME/atrium-vm/klp-obj-amd64"
    KLP_MACH_ARCH="amd64.amd64"
fi
stage_kmod "tessera_fs.ko" \
    "$KLP_OBJ_DIR/Users/girivs/src/bsd/freebsd-src/usr/src/${KLP_MACH_ARCH}/sys/ATRIUM-NODEBUG/modules$ROOT/atrium-tessera/kmod/tessera_fs.ko" \
    "$ROOT/atrium-tessera/kmod/out/${ARCH}-ATRIUM-NODEBUG/tessera_fs.ko" \
    "$ROOT/atrium-tessera/kmod/tessera_fs.ko"
stage_kmod "atrium_ksig.ko" \
    "$KLP_OBJ_DIR/Users/girivs/src/bsd/freebsd-src/usr/src/${KLP_MACH_ARCH}/sys/ATRIUM-NODEBUG/modules$ROOT/atrium-ksig/kmod/atrium_ksig.ko" \
    "$ROOT/atrium-ksig/kmod/atrium_ksig.ko"
stage_kmod "atrium_bootfb.ko" \
    "${BOOTFB_KO:-$ROOT/atrium-kmod/bootfb/out/${ARCH}-ATRIUM-NODEBUG/atrium_bootfb.ko}"

# The app platform of the installed system (conditor.md §5.5 step 3): what makes
# it able to install and run an app. All of it or none: a system with some of
# these services would boot and then refuse every launch.
PLATFORM_BINS="atrium-jaild atrium-volumes atrium-volumes-cli atrium-portcullisd-daemon portcullisd portcullis opifex opifexd opifex-check"
APP_PLATFORM="none"
LOGIN_SCREEN="none"
KMODS_UNSIGNED=""
# The programs of the login screen, the desktop behind it (Forum: windows, bar,
# dock, notifications), sound, clipboard, links and the network, as "installed path, cargo target directory, program".
LOGIN_BINS="usr/local/bin/atrium-portcullisd-bootstrap portcullis atrium-portcullisd-bootstrap
usr/local/bin/atrium-ostiarius portcullis ostiarius
usr/local/bin/atrium-frescod frescod frescod
usr/local/bin/atrium-tactusd tactus tactusd
usr/local/sbin/atrium-tactus-console tactus tactus-console
usr/local/bin/atrium-arcad arca/arcad arcad
usr/local/bin/atrium-lyrad lyra lyrad
usr/local/bin/atrium-choragusd choragus choragusd
usr/local/bin/atrium-monstratord monstrator monstratord
usr/local/bin/atrium-tabulad tabula tabulad
usr/local/bin/atrium-praecod praeco praecod
usr/local/bin/atrium-net atrium-net atrium-net
usr/local/bin/atrium-netconf atrium-net atrium-netconf
usr/local/bin/atrium-netctl atrium-net atrium-netctl
usr/local/libexec/atrium-lease atrium-net atrium-lease
usr/local/libexec/atrium-probe atrium-net atrium-probe
usr/local/libexec/atrium-mdns atrium-net atrium-mdns
usr/local/share/atrium/apps/org.atrium.vestibulum/bin/vestibulum vestibulum vestibulum
usr/local/share/atrium/apps/org.atrium.forum-wm/bin/forum-wm forum-wm forum-wm
usr/local/share/atrium/apps/org.atrium.forum-bar/bin/forum-bar forum-bar forum-bar
usr/local/share/atrium/apps/org.atrium.forum-dock/bin/forum-dock forum-dock forum-dock
usr/local/share/atrium/apps/org.atrium.forum-shelf/bin/forum-shelf forum-shelf forum-shelf"

# Vestibulum, and what starts, draws and signs in for it (conditor.md §5.8).
stage_login_screen() {
    _missing=""
    while read -r _dest _crate _prog; do
        [ -f "$ROOT/$_crate/target/$RUST_TARGET/release/$_prog" ] || _missing="$_missing $_prog"
    done <<EOF
$LOGIN_BINS
EOF
    _renderer=""
    _ifs="$IFS"; IFS='
'
    for _b in $BUNDLES; do
        [ "$(basename "$_b")" != org.atrium.fresco.renderer ] || _renderer="$_b"
    done
    IFS="$_ifs"
    # frescod draws an app's window only through this bundle.
    [ -n "$_renderer" ] || _missing="$_missing org.atrium.fresco.renderer(--bundle)"
    # The screen as the firmware set it up: all there is without a graphics driver.
    [ -f "$PAYLOAD_TREE/boot/kernel/atrium_bootfb.ko" ] || _missing="$_missing atrium_bootfb.ko(scripts/bootfb-kmod.sh)"
    if [ -n "$_missing" ]; then
        printf 'build-live-installer: warning: the installed system gets NO login screen; missing:%s\n' "$_missing" >&2
        [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ] || die "missing parts of the login screen for $ARCH"
        return 0
    fi
    while read -r _dest _crate _prog; do
        mkdir -p "$PAYLOAD_TREE/$(dirname "$_dest")"
        cp "$ROOT/$_crate/target/$RUST_TARGET/release/$_prog" "$PAYLOAD_TREE/$_dest"
        chmod 0755 "$PAYLOAD_TREE/$_dest"
    done <<EOF
$LOGIN_BINS
EOF
    _la="$PAYLOAD_TREE/usr/local/share/atrium"
    for _c in vestibulum forum-wm forum-bar forum-dock forum-shelf; do
        cp "$ROOT/$_c/atrium.toml" "$_la/apps/org.atrium.$_c/atrium.toml"
    done
    # frescod's own copy of the kernels its renderer bundle carries.
    cp -R "$_renderer/usr/local/share/fresco-kernels" "$_la/fresco-kernels"
    mkdir -p "$PAYLOAD_TREE/etc/atrium/session.d" "$PAYLOAD_TREE/usr/local/etc/pam.d" \
        "$_la/platform/unbound"
    for _f in lyra/etc/services.d/35-atrium-lyrad.toml choragus/etc/services.d/36-atrium-choragusd.toml \
              monstrator/etc/services.d/38-atrium-monstratord.toml \
              tabula/etc/services.d/43-atrium-tabulad.toml praeco/etc/services.d/44-atrium-praecod.toml \
              tactus/etc/services.d/38-atrium-tactusd.toml frescod/etc/services.d/40-atrium-frescod.toml \
              arca/arcad/etc/services.d/42-atrium-arcad.toml \
              portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml; do
        cp "$ROOT/$_f" "$PAYLOAD_TREE/etc/atrium/services.d/"
    done
    for _c in vestibulum forum-wm forum-bar forum-dock forum-shelf; do
        cp "$ROOT/portcullis/ostiarius/etc/session.d/org.atrium.$_c.toml" "$PAYLOAD_TREE/etc/atrium/session.d/"
    done
    cp "$ROOT/portcullis/ostiarius/etc/pam.d/atrium-login" "$PAYLOAD_TREE/usr/local/etc/pam.d/"
    cp "$ROOT/tactus/etc/devices.d/30-tactus.toml" "$ROOT/lyra/etc/devices.d/35-lyra.toml" "$PAYLOAD_TREE/usr/local/etc/atrium/devices.d/"
    cp "$ROOT/etc/policy.toml" "$PAYLOAD_TREE/etc/atrium/policy.toml"
    cp "$ROOT/atrium-net/etc/unbound-atrium-tls.conf" "$_la/platform/unbound/atrium-tls.conf"
    cp "$ROOT/atrium-net/etc/unbound-atrium-local.conf" "$_la/platform/unbound/atrium-local.conf"
    for _prc in portcullis/portcullisd/etc/atrium-portcullisd-bootstrap atrium-net/etc/atrium-net \
                atrium-net/etc/atrium-netconf tactus/etc/rc.d/atrium_tactus_console; do
        cp "$ROOT/$_prc" "$PAYLOAD_TREE/usr/local/etc/rc.d/$(basename "$_prc")"
        chmod 0755 "$PAYLOAD_TREE/usr/local/etc/rc.d/$(basename "$_prc")"
    done
    LOGIN_SCREEN="staged"
}

stage_app_platform() {
    BIN_DEST="$PAYLOAD_TREE/usr/local/bin"
    KMOD_DEST="$PAYLOAD_TREE/boot/kernel"
    _missing_before="$MISSING_BINS"
    for _pbin in $PLATFORM_BINS; do
        stage_bin "$_pbin" "$ROOT/portcullis/target/$RUST_TARGET/release/$_pbin" 1
    done
    stage_bin "atrium-dispensatord" "$ROOT/dispensator/target/$RUST_TARGET/release/atrium-dispensatord" 1
    # Makes each app its own volume: a person's app folder is encrypted, and
    # there an app without its own volume is refused.
    stage_bin "mkfs-tessera" "$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera" 1
    # The system call trap: without it the Windows and Hospes launchers refuse
    # to start anything (peregrinus.md §10.11).
    stage_kmod "hospes_trap.ko" \
        "${HOSPES_TRAP_KO:-$ROOT/hospes/kmod/out/${ARCH}-ATRIUM-NODEBUG/hospes_trap.ko}"
    BIN_DEST="$ROOT_STAGE/usr/local/bin"
    KMOD_DEST="$ROOT_STAGE/boot/kernel"

    if [ ! -f "$PAYLOAD_TREE/boot/kernel/hospes_trap.ko" ]; then
        MISSING_BINS="${MISSING_BINS} hospes_trap.ko"
        [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ] \
            || die "missing hospes_trap.ko for $ARCH (TARGET=$ARCH sh scripts/hospes-kmod.sh, or HOSPES_TRAP_KO)"
    fi
    if [ "$MISSING_BINS" != "$_missing_before" ]; then
        printf 'build-live-installer: warning: the installed system gets NO app platform; missing:%s\n' \
            "${MISSING_BINS#"$_missing_before"}" >&2
        for _pbin in $PLATFORM_BINS atrium-dispensatord mkfs-tessera; do
            rm -f "$PAYLOAD_TREE/usr/local/bin/$_pbin"
        done
        rm -f "$PAYLOAD_TREE/boot/kernel/hospes_trap.ko" "$PAYLOAD_TREE/boot/kernel/hospes_trap.ko.sig"
        return 0
    fi

    mkdir -p "$PAYLOAD_TREE/usr/local/etc/rc.d" "$PAYLOAD_TREE/usr/local/libexec" \
        "$PAYLOAD_TREE/usr/local/etc/atrium/devices.d" "$PAYLOAD_TREE/etc/atrium/services.d" \
        "$PAYLOAD_TREE/etc/atrium/publishers" "$PAYLOAD_TREE/etc/atrium/opifex"
    mv "$PAYLOAD_TREE/usr/local/bin/opifex-check" "$PAYLOAD_TREE/usr/local/libexec/opifex-check"
    for _prc in portcullis/jaild/etc/atrium-jaild \
                portcullis/atrium-volumes/etc/atrium-volumes \
                portcullis/portcullisd/etc/atrium-portcullisd-daemon \
                portcullis/portcullisd/install/portcullisd \
                portcullis/opifex/etc/atrium-opifexd \
                dispensator/etc/atrium-dispensatord \
                platform/etc/rc.d/atrium-platform; do
        cp "$ROOT/$_prc" "$PAYLOAD_TREE/usr/local/etc/rc.d/$(basename "$_prc")"
        chmod 0755 "$PAYLOAD_TREE/usr/local/etc/rc.d/$(basename "$_prc")"
    done
    # The services' accounts and folders, and the signed bundles the image
    # brings: applied at every boot (platform/README.md).
    _pl="$PAYLOAD_TREE/usr/local/share/atrium/platform"
    mkdir -p "$_pl/bundles"
    cp "$ROOT/platform/etc/accounts" "$ROOT/platform/etc/jail-files" "$ROOT/platform/etc/atrium-platform.mtree" "$_pl/"
    printf '%s\n' "$BUNDLES" | while IFS= read -r _b; do
        [ -z "$_b" ] || cp -R "$_b" "$_pl/bundles/"
    done
    stage_login_screen
    cp "$ROOT/etc/atrium.pf" "$PAYLOAD_TREE/usr/local/etc/atrium/pf.conf"
    # jaild enforces memory limits here: an app that may start other programs
    # is refused without one (jail-sysfil.md §5.4).
    ALLOW_RCTL=true sh "$ROOT/scripts/jaild-policy-merge.sh" "$ROOT/etc/jaild.policy.toml" - \
        > "$PAYLOAD_TREE/etc/atrium/jaild.policy.toml" 2>/dev/null \
        || die "could not write jaild.policy.toml"
    cp "$ROOT/etc/volumes.policy.toml" "$PAYLOAD_TREE/etc/atrium/volumes.policy.toml"
    # Any mention outside a comment, however it is written, except a plain false.
    if grep -v '^[[:space:]]*#' "$PAYLOAD_TREE/etc/atrium/volumes.policy.toml" | grep plain_app_data \
        | grep -Evq '^plain_app_data = false$'; then
        die "etc/volumes.policy.toml sets plain_app_data: an installed system must not"
    fi
    if [ -n "$TRUST_DIR" ]; then
        cp "$TRUST_DIR/root.toml" "$PAYLOAD_TREE/etc/atrium/opifex/root.toml"
        for _pem in "$TRUST_DIR"/publishers/*.pem; do
            [ -f "$_pem" ] || continue
            cp "$_pem" "$PAYLOAD_TREE/etc/atrium/publishers/"
        done
    fi
    find "$PAYLOAD_TREE/etc/atrium" "$PAYLOAD_TREE/usr/local/etc/atrium" "$_pl/unbound" -type f \
        -exec chmod 0644 {} + 2>/dev/null || :
    find "$_pl/accounts" "$_pl/jail-files" "$_pl/atrium-platform.mtree" "$_pl/../fresco-kernels" "$PAYLOAD_TREE/usr/local/etc/pam.d" \
        -type f -exec chmod 0644 {} + 2>/dev/null || :
    for _pko in "$PAYLOAD_TREE"/boot/kernel/*.ko; do
        [ -f "$_pko.sig" ] || KMODS_UNSIGNED="$KMODS_UNSIGNED $(basename "$_pko")"
    done
    [ -z "$KMODS_UNSIGNED" ] || printf 'build-live-installer: warning: modules without a signature (refused under kern.kld.require_sig=1):%s\n' \
        "$KMODS_UNSIGNED" >&2
    APP_PLATFORM="staged"
}

# ── 7. Stage verifiable base OS payload + MANIFEST.sha256 ──
# Target payload strictly excludes conditord and /etc/atrium/live-media* markers!
if [ -n "$PAYLOAD_TAR" ]; then
    [ -f "$PAYLOAD_TAR" ] || die "--payload-tar not found: $PAYLOAD_TAR"
    PAYLOAD_NAME="$(basename "$PAYLOAD_TAR")"
    case "$PAYLOAD_NAME" in
        *.tar|*.txz|*.tgz|*.tar.zst) ;;
        *) die "--payload-tar must end in .tar, .txz, .tgz, or .tar.zst: $PAYLOAD_NAME" ;;
    esac
    cp "$PAYLOAD_TAR" "$PAYLOAD_STAGE/$PAYLOAD_NAME"
    chmod 0644 "$PAYLOAD_STAGE/$PAYLOAD_NAME"
else
    PAYLOAD_NAME="base-os.tar"
    PAYLOAD_TREE="$IMG_WORK/payload-tree"
    mkdir -p \
        "$PAYLOAD_TREE/boot/kernel" \
        "$PAYLOAD_TREE/etc/atrium" \
        "$PAYLOAD_TREE/etc/rc.d" \
        "$PAYLOAD_TREE/usr/local/bin" \
        "$PAYLOAD_TREE/usr/local/etc/atrium" \
        "$PAYLOAD_TREE/usr/local/share/atrium/bundles" \
        "$PAYLOAD_TREE/usr/share/fonts/atrium/phosphor" \
        "$PAYLOAD_TREE/usr/share/fonts/atrium/ibm-plex" \
        "$PAYLOAD_TREE/var/db/atrium" \
        "$PAYLOAD_TREE/tmp" \
        "$PAYLOAD_TREE/dev"
    chmod 0755 "$PAYLOAD_TREE"
    chmod 1777 "$PAYLOAD_TREE/tmp"

    printf 'atrium-base-payload\narch=%s\n' "$ARCH" > "$PAYLOAD_TREE/etc/atrium/release"
    chmod 0644 "$PAYLOAD_TREE/etc/atrium/release"
    if [ -f "$ROOT/etc/atrium.devfs.rules" ]; then
        cp "$ROOT/etc/atrium.devfs.rules" "$PAYLOAD_TREE/usr/local/etc/atrium/devfs.rules"
        chmod 0644 "$PAYLOAD_TREE/usr/local/etc/atrium/devfs.rules"
    fi
    cp "$ROOT_STAGE/usr/share/fonts/atrium/phosphor/Phosphor.ttf" \
        "$PAYLOAD_TREE/usr/share/fonts/atrium/phosphor/Phosphor.ttf"
    for font_file in "$ROOT_STAGE/usr/share/fonts/atrium/ibm-plex"/*.ttf; do
        [ -f "$font_file" ] || continue
        cp "$font_file" "$PAYLOAD_TREE/usr/share/fonts/atrium/ibm-plex/"
    done
    for bundle_name in atrium-core atrium-text; do
        if [ -d "$ROOT_STAGE/usr/local/share/atrium/bundles/$bundle_name" ]; then
            cp -R "$ROOT_STAGE/usr/local/share/atrium/bundles/$bundle_name" \
                "$PAYLOAD_TREE/usr/local/share/atrium/bundles/$bundle_name"
        fi
    done
    if [ "$GPU_TRIAL_RC_STAGED" -eq 1 ]; then
        cp "$ROOT_STAGE/etc/rc.d/atrium-gpu-trial" "$PAYLOAD_TREE/etc/rc.d/atrium-gpu-trial"
        chmod 0755 "$PAYLOAD_TREE/etc/rc.d/atrium-gpu-trial"
    fi
    if [ "$OOBE_RC_STAGED" -eq 1 ]; then
        cp "$ROOT_STAGE/etc/rc.d/atrium-oobe" "$PAYLOAD_TREE/etc/rc.d/atrium-oobe"
        chmod 0755 "$PAYLOAD_TREE/etc/rc.d/atrium-oobe"
    fi
    if [ "$ROOT_RW_RC_STAGED" -eq 1 ]; then
        cp "$ROOT_STAGE/etc/rc.d/atrium-root-rw" "$PAYLOAD_TREE/etc/rc.d/atrium-root-rw"
        chmod 0755 "$PAYLOAD_TREE/etc/rc.d/atrium-root-rw"
    fi
    if [ "$AB_COMMIT_RC_STAGED" -eq 1 ]; then
        cp "$ROOT_STAGE/etc/rc.d/atrium-ab-commit" "$PAYLOAD_TREE/etc/rc.d/atrium-ab-commit"
        chmod 0755 "$PAYLOAD_TREE/etc/rc.d/atrium-ab-commit"
    fi
    if [ "$LIVEUPD_RC_STAGED" -eq 1 ]; then
        cp "$ROOT_STAGE/etc/rc.d/atrium-liveupd" "$PAYLOAD_TREE/etc/rc.d/atrium-liveupd"
        chmod 0755 "$PAYLOAD_TREE/etc/rc.d/atrium-liveupd"
    fi
    for target_kmod in tessera_fs.ko atrium_ksig.ko atrium_bootfb.ko; do
        if [ -f "$ROOT_STAGE/boot/kernel/$target_kmod" ]; then
            cp "$ROOT_STAGE/boot/kernel/$target_kmod" "$PAYLOAD_TREE/boot/kernel/$target_kmod"
            chmod 0555 "$PAYLOAD_TREE/boot/kernel/$target_kmod"
        fi
        if [ -f "$ROOT_STAGE/boot/kernel/$target_kmod.sig" ]; then
            cp "$ROOT_STAGE/boot/kernel/$target_kmod.sig" "$PAYLOAD_TREE/boot/kernel/$target_kmod.sig"
            chmod 0444 "$PAYLOAD_TREE/boot/kernel/$target_kmod.sig"
        fi
    done
    for target_bin in atrium-oobe frescod tactusd atrium-liveupd klpctl atrium-tpm arcad arca-probe; do
        if [ -f "$ROOT_STAGE/usr/local/bin/$target_bin" ]; then
            cp "$ROOT_STAGE/usr/local/bin/$target_bin" "$PAYLOAD_TREE/usr/local/bin/$target_bin"
            chmod 0755 "$PAYLOAD_TREE/usr/local/bin/$target_bin"
        fi
    done

    stage_app_platform

    # Root's files, whoever builds the image: the services refuse a policy
    # that another uid owns, and the installer unpacks owners as they are here.
    case "$(tar --version 2>/dev/null)" in
        *GNU*) _own="--owner=root:0 --group=wheel:0" ;;
        *)     _own="--uid 0 --gid 0 --uname root --gname wheel" ;;
    esac
    [ "$(uname -s)" != "Darwin" ] || _own="$_own --no-xattrs --no-mac-metadata"
    # shellcheck disable=SC2086
    COPYFILE_DISABLE=1 tar $_own -cf "$PAYLOAD_STAGE/$PAYLOAD_NAME" -C "$PAYLOAD_TREE" .
    chmod 0644 "$PAYLOAD_STAGE/$PAYLOAD_NAME"
fi

PAYLOAD_SHA="$(sha256_file "$PAYLOAD_STAGE/$PAYLOAD_NAME")"
: > "$PAYLOAD_STAGE/MANIFEST.sha256"
if [ -n "$FREEBSD_BASE" ]; then
    # First in the list: the installer unpacks in this order, so Atrium's own
    # files win over FreeBSD's.
    tar -tf "$FREEBSD_BASE" > "$IMG_WORK/base-toc.txt" || die "--freebsd-base: unreadable: $FREEBSD_BASE"
    for _need in boot/kernel/kernel boot/loader.conf etc/master.passwd sbin/init bin/sh; do
        grep -Eq "^(\./)?$_need\$" "$IMG_WORK/base-toc.txt" || die "--freebsd-base: no $_need in $FREEBSD_BASE"
    done
    cp "$FREEBSD_BASE" "$PAYLOAD_STAGE/00-freebsd.tar"
    chmod 0644 "$PAYLOAD_STAGE/00-freebsd.tar"
    printf '%s  00-freebsd.tar\n' "$(sha256_file "$PAYLOAD_STAGE/00-freebsd.tar")" >> "$PAYLOAD_STAGE/MANIFEST.sha256"
fi
printf '%s  %s\n' "$PAYLOAD_SHA" "$PAYLOAD_NAME" >> "$PAYLOAD_STAGE/MANIFEST.sha256"
chmod 0644 "$PAYLOAD_STAGE/MANIFEST.sha256"

# ── 7b. The stick's own system (docs/spec/conditor.md §2.5) ──
# The installed system's files, with the installer where the login would be:
# the same signed kernel, jail broker, input service and compositor.
LIVE_SYSTEM="none"
stage_live_system() {
    if [ -z "$FREEBSD_BASE" ] || [ "$LOGIN_SCREEN" != staged ]; then
        [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ] \
            || die "the stick needs --freebsd-base and the login screen's parts to start by itself"
        return 0
    fi
    _mkdb="${PWD_MKDB:-$(command -v pwd_mkdb || :)}"
    if [ -z "$_mkdb" ]; then
        printf 'build-live-installer: warning: no pwd_mkdb (scripts/freebsd-base.sh tools, then PWD_MKDB): the stick gets NO system of its own\n' >&2
        [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ] || die "pwd_mkdb is needed"
        return 0
    fi
    _lv="$ROOT/conditor/live"
    _t="$IMG_WORK/live-tree"
    mkdir -p "$_t"
    tar -xf "$FREEBSD_BASE" -C "$_t" || die "--freebsd-base: could not unpack"
    # A link to an absolute path would be followed on the host: the stick has the file itself.
    rm -f "$_t/etc/termcap"
    cp "$_t/usr/share/misc/termcap" "$_t/etc/termcap" || die "--freebsd-base: no termcap"
    cp -R "$PAYLOAD_TREE/." "$_t/"
    # Of the services only input and display; no login, no network.
    mkdir -p "$_t/usr/local/lib"
    rm -rf "$_t/usr/local/share/atrium/apps" \
        "$_t/etc/atrium/session.d" "$_t/etc/atrium/opifex"
    for _f in "$_t"/etc/atrium/services.d/*.toml; do
        case "$_f" in *-atrium-tactusd.toml|*-atrium-frescod.toml) ;; *) rm -f "$_f" ;; esac
    done
    # The signed modules of the installed system win over the ones staged for the stick.
    for _f in "$ROOT_STAGE"/boot/kernel/*; do
        [ -e "$_f" ] || continue
        [ ! -e "$_t/boot/kernel/$(basename "$_f")" ] || rm -f "$_f"
    done
    cp -R "$ROOT_STAGE/." "$_t/"
    rm -rf "$ROOT_STAGE"
    mv "$_t" "$ROOT_STAGE"

    cp "$_lv/45-atrium-install.toml" "$ROOT_STAGE/etc/atrium/services.d/"
    # What only the stick allows: the installer's account and socket.
    _pol="$ROOT_STAGE/etc/atrium/jaild.policy.toml"
    sed -e 's|^    "/atrium/sockets/fresco", .*|&\n    "/atrium/sockets/installer",|' \
        -e 's|^    65010,   # _frescod.*|&\n    65067,   # _installer|' "$_pol" > "$IMG_WORK/live-policy"
    # The account twice: in the list of users and in the list of groups.
    for _need in '1 "/atrium/sockets/installer",' '2 65067,'; do
        [ "$(grep -c "^    ${_need#* }" "$IMG_WORK/live-policy")" -eq "${_need%% *}" ] || die "etc/jaild.policy.toml: no place for ${_need#* }"
    done
    cat "$IMG_WORK/live-policy" > "$_pol"

    cp "$_lv/rc.conf" "$ROOT_STAGE/etc/rc.conf"
    cp "$_lv/local.lua" "$ROOT_STAGE/boot/lua/local.lua"
    mkdir -p "$ROOT_STAGE/usr/local/libexec"
    cp "$_lv/atrium-live-console" "$ROOT_STAGE/usr/local/libexec/"
    chmod 0755 "$ROOT_STAGE/usr/local/libexec/atrium-live-console"
    cat >> "$ROOT_STAGE/etc/gettytab" <<'EOF'

# The installer's stick: no login, atrium-live-console in its place.
atrium-live:\
	:al=root:lo=/usr/local/libexec/atrium-live-console:ht:np:sp#115200:
EOF
    cat > "$ROOT_STAGE/etc/ttys" <<'EOF'
console	none					unknown	off secure
ttyv0	"/usr/libexec/getty atrium-live"	xterm	onifexists secure
ttyu0	"/usr/libexec/getty atrium-live"	vt100	onifconsole secure
EOF
    cat > "$ROOT_STAGE/etc/fstab" <<EOF
# The installer's stick: a read-only root, everything written is in memory.
/dev/gpt/atrium-live	/			${ROOT_FS}	ro		0	0
tmpfs			/tmp			tmpfs	rw,mode=1777	0	0
tmpfs			/var			tmpfs	rw,mode=0755	0	0
tmpfs			/atrium/sockets		tmpfs	rw,mode=0755	0	0
EOF
    # The accounts are made here: the root is read-only when it runs.
    printf '_installer 65067 Atrium installer\n' | cat "$ROOT/platform/etc/accounts" - |
    while read -r _n _uid _what; do
        case "$_n" in ''|'#'*) continue ;; esac
        printf '%s:*:%s:%s::0:0:%s:/nonexistent:/usr/sbin/nologin\n' "$_n" "$_uid" "$_uid" "$_what" >> "$ROOT_STAGE/etc/master.passwd"
        printf '%s:*:%s:\n' "$_n" "$_uid" >> "$ROOT_STAGE/etc/group"
    done
    "$_mkdb" -p -d "$ROOT_STAGE/etc" "$ROOT_STAGE/etc/master.passwd" || die "pwd_mkdb"

    # Modules signed as on the installed system; a module that is not there is not asked for.
    _lc="$ROOT_STAGE/boot/loader.conf"
    awk -v dir="$ROOT_STAGE/boot/kernel/" '
        /^[a-z0-9_]+_load="YES"$/ { m = $0; sub(/_load=.*/, "", m); if ((getline l < (dir m ".ko")) < 0) next; close(dir m ".ko") }
        { print }' "$_lc" > "$IMG_WORK/live-loader.conf"
    { cat "$IMG_WORK/live-loader.conf"
      printf '\n# A USB stick can take a while to answer.\nvfs.mountroot.timeout="30"\n# For the memory limit on each jailed renderer.\nkern.racct.enable="1"\natrium_ksig_load="YES"\n'
      tar -xOf "$FREEBSD_BASE" ./boot/loader.conf 2>/dev/null || tar -xOf "$FREEBSD_BASE" boot/loader.conf; } > "$_lc"
    cp "$_lc" "$ESP_STAGE/EFI/atrium/loader.conf"

    # Nobody signs in on the stick, so nothing there needs to become root.
    find "$ROOT_STAGE" -type f \( -perm -4000 -o -perm -2000 \) -exec chmod ug-s {} +
    find "$ROOT_STAGE/var" "$ROOT_STAGE/tmp" -mindepth 1 -delete
    LIVE_SYSTEM="staged"
}
stage_live_system
PAYLOAD_STAGE="$ROOT_STAGE/atrium/install-payload"

fi # end staging steps 1..7 (skipped in --from-stage mode)

# ── 8. Self-validate staged live installer invariants ──
# (Runs in --dry-run, --stage-dir, --from-stage, and full image builds.)
[ -f "$ESP_STAGE/EFI/BOOT/$EFI_FALLBACK" ] || die "validation failed: missing ESP fallback $EFI_FALLBACK"
[ -f "$ESP_STAGE/EFI/atrium/loader.efi" ] || die "validation failed: missing ESP EFI/atrium/loader.efi"
[ -f "$ROOT_STAGE/etc/atrium/live-media" ] || die "validation failed: missing /etc/atrium/live-media"
[ -f "$ROOT_STAGE/etc/atrium/live-media.marker" ] || die "validation failed: missing /etc/atrium/live-media.marker"
grep -q "^arch=${ARCH}$" "$ROOT_STAGE/etc/atrium/live-media" \
    || die "validation failed: /etc/atrium/live-media arch mismatch (expected arch=${ARCH})"
[ -f "$ROOT_STAGE/usr/share/fonts/atrium/phosphor/Phosphor.ttf" ] || die "validation failed: missing Phosphor.ttf"
[ -f "$ROOT_STAGE/etc/atrium/live-session.env" ] || die "validation failed: missing /etc/atrium/live-session.env"
grep -q '^FRESCOD_SCANOUT=bootfb$' "$ROOT_STAGE/etc/atrium/live-session.env" \
    || die "validation failed: FRESCOD_SCANOUT=bootfb missing from live-session.env"
[ -f "$ROOT_STAGE/boot/loader.conf" ] || die "validation failed: missing /boot/loader.conf"
grep -q '^autoboot_delay="5"$' "$ROOT_STAGE/boot/loader.conf" \
    || die "validation failed: autoboot_delay=5 missing from loader.conf"
grep -q "^vfs\\.root\\.mountfrom=\"${ROOT_FS}:/dev/gpt/atrium-live\"$" "$ROOT_STAGE/boot/loader.conf" \
    || die "validation failed: vfs.root.mountfrom mismatch with --root-fs=$ROOT_FS"
[ -f "$ROOT_STAGE/etc/fstab" ] || die "validation failed: missing /etc/fstab"
grep -Eq "^/dev/gpt/atrium-live[[:space:]]+/[[:space:]]+${ROOT_FS}[[:space:]]+ro" "$ROOT_STAGE/etc/fstab" \
    || die "validation failed: /etc/fstab root fs mismatch with --root-fs=$ROOT_FS"

for req_kmod in atrium_bootfb hidraw iichid snd_uaudio if_ure if_cdce if_axge; do
    grep -q "^${req_kmod}_load=\"YES\"$" "$ROOT_STAGE/boot/loader.conf" \
        || die "validation failed: ${req_kmod}_load=\"YES\" missing from loader.conf"
done
if [ "$AMD64_BUS_KMODS" -eq 1 ]; then
    for req_kmod in ig4 iicbus; do
        grep -q "^${req_kmod}_load=\"YES\"$" "$ROOT_STAGE/boot/loader.conf" \
            || die "validation failed: amd64 ${req_kmod}_load=\"YES\" missing from loader.conf"
    done
fi
if grep -E '^atrium_gpu_[a-z0-9_]*_load=' "$ROOT_STAGE/boot/loader.conf" >/dev/null 2>&1; then
    die "validation failed: native atrium_gpu_* driver must NOT be loaded in live loader.conf"
fi

# Verify MANIFEST.sha256 digest and ensure target payload omits conditord & live markers.
[ -f "$PAYLOAD_STAGE/MANIFEST.sha256" ] || die "validation failed: missing $PAYLOAD_STAGE/MANIFEST.sha256"
MANIFEST_CHECK_COUNT=0
SUMMARY_PAYLOAD_VERIFIED=0
while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
        ''|'#'*) continue ;;
    esac
    exp_hash="$(printf '%s\n' "$line" | awk '{print $1}')"
    rel_file="$(printf '%s\n' "$line" | awk '{print $2}')"
    [ -n "$exp_hash" ] && [ -n "$rel_file" ] || die "malformed MANIFEST.sha256 line: $line"
    case "$rel_file" in
        /*|*../*|../*|..) die "MANIFEST.sha256 contains unsafe path: $rel_file" ;;
    esac
    [ -f "$PAYLOAD_STAGE/$rel_file" ] || die "MANIFEST.sha256 references missing artifact: $rel_file"
    got_hash="$(sha256_file "$PAYLOAD_STAGE/$rel_file")"
    [ "$exp_hash" = "$got_hash" ] || die "SHA-256 mismatch for $rel_file: expected $exp_hash got $got_hash"
    MANIFEST_CHECK_COUNT=$((MANIFEST_CHECK_COUNT + 1))
    if [ "$FROM_STAGE_SET" -eq 1 ] && [ -n "$SUMMARY_PAYLOAD" ] && [ "$rel_file" = "$SUMMARY_PAYLOAD" ]; then
        if [ -n "$SUMMARY_PAYLOAD_SHA256" ] && [ "$got_hash" != "$SUMMARY_PAYLOAD_SHA256" ]; then
            die "STAGING_SUMMARY.txt payload_sha256 mismatch for $rel_file: summary=$SUMMARY_PAYLOAD_SHA256 got=$got_hash"
        fi
        SUMMARY_PAYLOAD_VERIFIED=1
    fi
    if [ -z "$PAYLOAD_TAR" ] || [ "$FROM_STAGE_SET" -eq 1 ]; then
        case "$rel_file" in
            *.tar|*.txz|*.tgz|*.tar.zst)
                tar -tf "$PAYLOAD_STAGE/$rel_file" > "$IMG_WORK/payload-toc.txt" \
                    || die "validation failed: unable to read payload archive $rel_file"
                if grep -E '(^|\./)(usr/local/bin/conditord|etc/atrium/live-media)' "$IMG_WORK/payload-toc.txt" >/dev/null 2>&1; then
                    die "validation failed: target base payload ($rel_file) must not contain conditord or live-media marker"
                fi
                rm -f "$IMG_WORK/payload-toc.txt"
                ;;
        esac
    fi
done < "$PAYLOAD_STAGE/MANIFEST.sha256"
[ "$MANIFEST_CHECK_COUNT" -ge 1 ] || die "MANIFEST.sha256 verified zero artifacts"
if [ "$FROM_STAGE_SET" -eq 1 ] && [ -n "$SUMMARY_PAYLOAD" ] && [ "$SUMMARY_PAYLOAD_VERIFIED" -eq 0 ]; then
    die "STAGING_SUMMARY.txt payload='$SUMMARY_PAYLOAD' not found in MANIFEST.sha256"
fi

if [ "$FROM_STAGE_SET" -eq 0 ]; then
    # Record a machine-readable staging summary inside STAGE (cleaned up in --dry-run).
    cat > "$STAGE/STAGING_SUMMARY.txt" <<EOF
arch=${ARCH}
rust_target=${RUST_TARGET}
esp_mib=${ESP_MIB}
root_mib=${ROOT_MIB}
root_fs=${ROOT_FS}
efi_fallback=${EFI_FALLBACK}
loader_stub=${LOADER_STUB}
gpu_trial_rc_staged=${GPU_TRIAL_RC_STAGED}
oobe_rc_staged=${OOBE_RC_STAGED}
atrium_core_spv=${CORE_SPV_COUNT}
atrium_text_spv=${TEXT_SPV_COUNT}
staged_binaries=${STAGED_BINS}
staged_fabrica_binaries=${STAGED_FABRICA_BINS}
staged_legacy_binaries=${STAGED_LEGACY_BINS}
fabrica_bins_source=${FABRICA_BINS_SOURCE}
missing_binaries=${MISSING_BINS:-none}
app_platform=${APP_PLATFORM}
login_screen=$LOGIN_SCREEN
live_system=$LIVE_SYSTEM
freebsd_base=$( [ -n "$FREEBSD_BASE" ] && printf '00-freebsd.tar' || printf 'none' )
unsigned_kmods=${KMODS_UNSIGNED:-none}
payload=${PAYLOAD_NAME}
payload_sha256=${PAYLOAD_SHA}
EOF
fi

if [ "$DRY_RUN" -eq 1 ] || [ "$STAGE_ONLY" -eq 1 ]; then
    printf 'build-live-installer: [%s] validated OK (arch=%s, ESP=%s MiB FAT32, root=%s MiB %s atrium-live)\n' \
        "$( [ "$DRY_RUN" -eq 1 ] && printf 'dry-run' || printf 'stage-only' )" \
        "$ARCH" "$ESP_MIB" "$ROOT_MIB" "$ROOT_FS"
    printf '  ESP entries:     EFI/BOOT/%s, EFI/atrium/loader.efi, EFI/atrium/loader.conf\n' "$EFI_FALLBACK"
    printf '  Safe graphics:   atrium_bootfb_load="YES", FRESCOD_SCANOUT=bootfb (atrium_gpu_* excluded)\n'
    printf '  Shader bundles:  atrium-core (%s .spv), atrium-text (%s .spv)\n' "$CORE_SPV_COUNT" "$TEXT_SPV_COUNT"
    printf '  Payload:         %s (sha256=%s, verified)\n' "$PAYLOAD_NAME" "$PAYLOAD_SHA"
    printf '  Binaries staged: %s (fabrica=%s, legacy=%s, source=%s, missing:%s)\n' \
        "$STAGED_BINS" "$STAGED_FABRICA_BINS" "$STAGED_LEGACY_BINS" "$FABRICA_BINS_SOURCE" "${MISSING_BINS:- none}"
    printf '  App platform:    %s\n' "$APP_PLATFORM"
    printf '  Login screen:    %s\n' "$LOGIN_SCREEN"
    printf '  Live system:     %s\n' "${LIVE_SYSTEM:-as staged}"
    printf '  FreeBSD base:    %s\n' "$( [ -n "$FREEBSD_BASE" ] && printf 'staged' || printf 'none (the installed system would not start)' )"
    if [ -n "$STAGE_DIR" ]; then
        printf '  Stage directory: %s\n' "$STAGE"
    fi
    exit 0
fi

# ── 9. Assemble bootable GPT disk image ──
# Full bootable image assembly requires FreeBSD makefs + mkimg so the live root
# partition carries a real, mountable filesystem (UFS2 via `makefs -t ffs`, or a
# prebuilt Tessera image via `--root-fs tessera --root-image PATH`). Never write
# an unbootable raw tar archive into a GPT filesystem partition.
command -v makefs >/dev/null 2>&1 && command -v mkimg >/dev/null 2>&1 \
    || die "makefs and mkimg are required to build a bootable GPT disk image (use --dry-run or --stage-dir DIR --stage-only on hosts without them; scripts/freebsd-base.sh tools builds both)"

mkdir -p "$(dirname "$OUTPUT")"
ESP_IMG="$IMG_WORK/esp.img"
ROOT_IMG="$IMG_WORK/root.img"

makefs -t msdos -s "${ESP_MIB}m" -o fat_type=32,sectors_per_cluster=1 "$ESP_IMG" "$ESP_STAGE"

if [ "$ROOT_FS" = "ufs" ]; then
    if [ -n "$ROOT_IMAGE" ]; then
        [ -f "$ROOT_IMAGE" ] || die "--root-image not found: $ROOT_IMAGE"
        ROOT_IMG="$ROOT_IMAGE"
    else
        if [ "$ROOT_MIB_EXPLICIT" -eq 0 ]; then
            _need="$(du -sk "$ROOT_STAGE" | awk '{ print int($1 / 1024 * 1.08) + 64 }')"
            [ "$_need" -le "$ROOT_MIB" ] || ROOT_MIB="$_need"
        fi
        if command -v python3 >/dev/null 2>&1; then
            python3 -I "$ROOT/scripts/makefs-root-spec.py" "$ROOT_STAGE" > "$IMG_WORK/root.mtree" || die "listing the root"
            makefs -t ffs -s "${ROOT_MIB}m" -o version=2 -F "$IMG_WORK/root.mtree" "$ROOT_IMG" "$ROOT_STAGE"
        else
            makefs -t ffs -s "${ROOT_MIB}m" -o version=2 "$ROOT_IMG" "$ROOT_STAGE"
        fi
    fi
elif [ "$ROOT_FS" = "tessera" ]; then
    [ -n "$ROOT_IMAGE" ] && [ -f "$ROOT_IMAGE" ] \
        || die "--root-fs tessera requires a prebuilt mkfs-tessera image via --root-image PATH (makefs builds UFS2 only)"
    ROOT_IMG="$ROOT_IMAGE"
fi

mkimg -s gpt \
    -p "efi:=$ESP_IMG" \
    -p "freebsd-ufs/atrium-live:=$ROOT_IMG" \
    -o "$OUTPUT"

OUT_SHA="$(sha256_file "$OUTPUT")"
printf 'build-live-installer: built %s (arch=%s, ESP=%s MiB, root=%s MiB %s, sha256=%s)\n' \
    "$OUTPUT" "$ARCH" "$ESP_MIB" "$ROOT_MIB" "$ROOT_FS" "$OUT_SHA"
if [ "$FROM_STAGE_SET" -eq 1 ]; then
    printf '  Source stage:      %s\n' "$STAGE"
fi
printf '  Vaahana USB test:  vaahana run ... --usb storage:%s,ro\n' "$OUTPUT"
printf '  Vaahana disk test: vaahana x86-sys ... --disk %s,ro\n' "$OUTPUT"
