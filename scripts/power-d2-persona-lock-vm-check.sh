#!/bin/sh
# power-d2-persona-lock-vm-check.sh: End-to-end FreeBSD 16 arm64 HVF Vaahana VM
# gate for Decision D2 ("Lock persona on sleep") without physical hardware.
#
# Exercises the full live production chain across kernel + kmods + daemons:
#   ATRIUM-NODEBUG (debug.psci.suspend_bounce=1, POWER_PM_TYPE_PSCI, /dev/power)
#   + tessera_fs.ko (SEALED | KEY_GROUPS, /dev/tesserakeys TKEY_LOAD / TKEY_DROP)
#   + atrium-jaild + portcullisd (VerifyCredential, LaunchSessionComponent,
#                                 SessionEnded { user, persona: Some("work") })
#   + arcad (/dev/tesserakeys, V_CREATE/V_UNLOCK, VK_MINT, VK_LOAD,
#            V_LOCK_PERSONA, V_UNLOCK_PERSONA)
#   + ostiarius (--serve-prod as _ostiarius uid 50093, real vestibulum_gate)
#   + moderamend (_moderamen uid 65059, HostPowerActuator -> ostiarius.sock)
#
# Usage:
#   sh scripts/power-d2-persona-lock-vm-check.sh
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI     default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   POWER_SOAK_OBJ   default: $HOME/atrium-vm/power-soak-obj
#   USER_SYSROOT     default: <repo>/sysroot
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/power-d2-persona-lock
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

RUST_TARGET="aarch64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
POWER_SOAK_OBJ="${POWER_SOAK_OBJ:-$HOME/atrium-vm/power-soak-obj}"
KOBJ="${KOBJ:-$POWER_SOAK_OBJ$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/power-d2-persona-lock}"

KERNEL_BIN="$KOBJ/kernel"
TESSERA_KO="$POWER_SOAK_OBJ/kmods/tessera_fs.ko"
[ -f "$TESSERA_KO" ] || TESSERA_KO="$ROOT/atrium-tessera/kmod/tessera_fs.ko"

ARCAD_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"
MODERAMEND_BIN="$ROOT/moderamen/target/$RUST_TARGET/release/moderamend"
JAILD_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/portcullisd"
OSTIARIUS_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/ostiarius"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
FSCK_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

gate_begin power-d2-persona-lock 14

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -x "$VAAHANA_BIN" ]      || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ]     || gate_abort "UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ]         || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ]       || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ]       || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -x "$ARCAD_BIN" ]        || gate_abort "arcad binary missing: $ARCAD_BIN"
[ -x "$MODERAMEND_BIN" ]   || gate_abort "moderamend binary missing: $MODERAMEND_BIN"
[ -x "$JAILD_BIN" ]        || gate_abort "atrium-jaild binary missing: $JAILD_BIN"
[ -x "$PORTCULLISD_BIN" ]  || gate_abort "portcullisd binary missing: $PORTCULLISD_BIN"
[ -x "$OSTIARIUS_BIN" ]    || gate_abort "ostiarius binary missing: $OSTIARIUS_BIN"
[ -x "$MKFS_TESSERA_BIN" ] || gate_abort "mkfs-tessera binary missing: $MKFS_TESSERA_BIN"
[ -x "$FSCK_TESSERA_BIN" ] || gate_abort "tessera-fsck binary missing: $FSCK_TESSERA_BIN"
[ -x "$CLANG" ]            || gate_abort "clang missing: $CLANG"
[ -x "$LLVM_STRIP" ]       || gate_abort "llvm-strip missing: $LLVM_STRIP"
[ -d "$USER_SYSROOT/usr/include" ] || gate_abort "USER_SYSROOT missing: $USER_SYSROOT"

rm -rf "$EVIDENCE_DIR"
WORK_DIR="$EVIDENCE_DIR/work"
mkdir -p "$WORK_DIR"

# Cross-compile tiny C guest helpers on the Mac host (never in the VM).
cat > "$WORK_DIR/vestibulum_stub.c" <<'EOF'
#include <signal.h>
#include <unistd.h>

static void on_term(int sig) {
    (void)sig;
    _exit(0);
}

int main(void) {
    signal(SIGTERM, on_term);
    signal(SIGINT, on_term);
    for (;;) {
        pause();
    }
    return 0;
}
EOF

cat > "$WORK_DIR/d2_probe.c" <<'EOF'
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

static int write_all(int fd, const void *buf, size_t n) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < n) {
        ssize_t w = write(fd, p + off, n - off);
        if (w <= 0) {
            if (w < 0 && errno == EINTR) continue;
            return -1;
        }
        off += (size_t)w;
    }
    return 0;
}

static int read_all(int fd, void *buf, size_t n) {
    uint8_t *p = (uint8_t *)buf;
    size_t off = 0;
    while (off < n) {
        ssize_t r = read(fd, p + off, n - off);
        if (r <= 0) {
            if (r < 0 && errno == EINTR) continue;
            return -1;
        }
        off += (size_t)r;
    }
    return 0;
}

static int connect_unix(const char *path) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) {
        close(fd);
        errno = ENAMETOOLONG;
        return -1;
    }
    strcpy(sa.sun_path, path);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    return fd;
}

static void put_u16_le(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xffU);
    p[1] = (uint8_t)((v >> 8) & 0xffU);
}

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffU);
    p[1] = (uint8_t)((v >> 8) & 0xffU);
    p[2] = (uint8_t)((v >> 16) & 0xffU);
    p[3] = (uint8_t)((v >> 24) & 0xffU);
}

static void put_u64_le(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)((v >> (8 * i)) & 0xffU);
}

static uint32_t get_u32_le(const uint8_t *p) {
    return (uint32_t)p[0]
        | ((uint32_t)p[1] << 8)
        | ((uint32_t)p[2] << 16)
        | ((uint32_t)p[3] << 24);
}

static int unhex(const char *hex, uint8_t *out, size_t nbytes) {
    size_t i = 0, n = 0;
    while (hex[i] != '\0' && n < nbytes * 2) {
        if (hex[i] == '-') {
            i++;
            continue;
        }
        int v;
        char c = hex[i++];
        if (c >= '0' && c <= '9') v = c - '0';
        else if (c >= 'a' && c <= 'f') v = c - 'a' + 10;
        else if (c >= 'A' && c <= 'F') v = c - 'A' + 10;
        else return -1;
        if ((n & 1U) == 0) out[n / 2] = (uint8_t)(v << 4);
        else out[n / 2] |= (uint8_t)v;
        n++;
    }
    return (n == nbytes * 2 && hex[i] == '\0') ? 0 : -1;
}

static int cmd_fresco_listen(const char *sock_path) {
    unlink(sock_path);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return 1;
    }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(sock_path) >= sizeof(sa.sun_path)) {
        close(fd);
        return 1;
    }
    strcpy(sa.sun_path, sock_path);
    if (bind(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        perror("bind");
        close(fd);
        return 1;
    }
    chmod(sock_path, 0666);
    if (listen(fd, 16) != 0) {
        perror("listen");
        close(fd);
        return 1;
    }
    for (;;) {
        int c = accept(fd, NULL, NULL);
        if (c >= 0) close(c);
    }
    return 0;
}

static int cmd_ostiarius(const char *sock_path, const char *json_line) {
    int fd = connect_unix(sock_path);
    if (fd < 0) {
        perror("connect ostiarius");
        return 1;
    }
    size_t len = strlen(json_line);
    if (write_all(fd, json_line, len) != 0 || write_all(fd, "\n", 1) != 0) {
        perror("write ostiarius");
        close(fd);
        return 1;
    }
    char buf[8192];
    size_t pos = 0;
    while (pos + 1 < sizeof(buf)) {
        char ch = 0;
        ssize_t r = read(fd, &ch, 1);
        if (r <= 0) break;
        if (ch == '\n') break;
        buf[pos++] = ch;
    }
    buf[pos] = '\0';
    close(fd);
    printf("%s\n", buf);
    return (strstr(buf, "\"status\":\"ok\"") != NULL) ? 0 : 1;
}

static int cmd_moderamen(const char *sock_path, const char *json_frame) {
    int fd = connect_unix(sock_path);
    if (fd < 0) {
        perror("connect moderamen");
        return 1;
    }
    uint32_t rlen = (uint32_t)strlen(json_frame);
    uint8_t hdr[4];
    put_u32_le(hdr, rlen);
    if (write_all(fd, hdr, 4) != 0 || write_all(fd, json_frame, rlen) != 0) {
        perror("write moderamen");
        close(fd);
        return 1;
    }
    if (read_all(fd, hdr, 4) != 0) {
        perror("read moderamen hdr");
        close(fd);
        return 1;
    }
    uint32_t len = get_u32_le(hdr);
    if (len == 0 || len >= 16384) {
        fprintf(stderr, "moderamen reply bad len=%u\n", len);
        close(fd);
        return 1;
    }
    char buf[16384];
    if (read_all(fd, buf, len) != 0) {
        perror("read moderamen body");
        close(fd);
        return 1;
    }
    buf[len] = '\0';
    close(fd);
    printf("%s\n", buf);
    if (strstr(buf, "\"kind\":\"denied\"") != NULL) return 3;
    if (strstr(buf, "\"kind\":\"ok\"") != NULL || strstr(buf, "\"kind\":\"status\"") != NULL) return 0;
    return 1;
}

static int push_str(uint8_t *dst, size_t cap, size_t *off, const char *s) {
    uint32_t n = (uint32_t)strlen(s);
    if (*off + 4 + n > cap) return -1;
    put_u32_le(dst + *off, n);
    *off += 4;
    memcpy(dst + *off, s, n);
    *off += n;
    return 0;
}

static int arca_call(const char *sock_path, uint16_t op, const uint8_t *body, size_t body_len,
                     uint8_t *status_out, uint8_t *resp, size_t resp_cap, size_t *resp_len) {
    int fd = connect_unix(sock_path);
    if (fd < 0) {
        perror("connect arcad");
        return -1;
    }
    uint8_t hdr[6];
    put_u32_le(hdr, (uint32_t)(2 + body_len));
    put_u16_le(hdr + 4, op);
    if (write_all(fd, hdr, 6) != 0 || (body_len > 0 && write_all(fd, body, body_len) != 0)) {
        perror("write arcad");
        close(fd);
        return -1;
    }
    uint8_t rhdr[5];
    if (read_all(fd, rhdr, 5) != 0) {
        perror("read arcad hdr");
        close(fd);
        return -1;
    }
    uint32_t n = get_u32_le(rhdr);
    if (n < 1 || (size_t)(n - 1) > resp_cap) {
        fprintf(stderr, "arcad reply bad len=%u\n", n);
        close(fd);
        return -1;
    }
    *status_out = rhdr[4];
    *resp_len = (size_t)(n - 1);
    if (*resp_len > 0 && read_all(fd, resp, *resp_len) != 0) {
        perror("read arcad body");
        close(fd);
        return -1;
    }
    close(fd);
    return 0;
}

static int cmd_arca_vk_mint(const char *sock, const char *user, const char *persona,
                            const char *uuid_hex, uint64_t group, const char *label) {
    uint8_t uuid[16];
    if (unhex(uuid_hex, uuid, 16) != 0) {
        fprintf(stderr, "bad uuid hex\n");
        return 2;
    }
    uint8_t body[1024];
    size_t off = 0;
    if (push_str(body, sizeof(body), &off, user) != 0) return 2;
    if (push_str(body, sizeof(body), &off, persona) != 0) return 2;
    if (off + 24 > sizeof(body)) return 2;
    memcpy(body + off, uuid, 16);
    off += 16;
    put_u64_le(body + off, group);
    off += 8;
    if (push_str(body, sizeof(body), &off, label) != 0) return 2;

    uint8_t st = 255;
    uint8_t resp[256];
    size_t rlen = 0;
    if (arca_call(sock, 0x00B0U, body, off, &st, resp, sizeof(resp), &rlen) != 0) return 99;
    if (st != 0) {
        fprintf(stderr, "VK_MINT status=%u\n", st);
        return (int)st;
    }
    if (rlen != 16) {
        fprintf(stderr, "VK_MINT unexpected reply len=%zu\n", rlen);
        return 98;
    }
    for (size_t i = 0; i < 16; i++) printf("%02x", resp[i]);
    printf("\n");
    return 0;
}

static int cmd_arca_vk_load(const char *sock, const char *user, const char *persona,
                            const char *key_id_hex, const char *uuid_hex, uint64_t group) {
    uint8_t key_id[16], uuid[16];
    if (unhex(key_id_hex, key_id, 16) != 0 || unhex(uuid_hex, uuid, 16) != 0) {
        fprintf(stderr, "bad hex args\n");
        return 2;
    }
    uint8_t body[1024];
    size_t off = 0;
    if (push_str(body, sizeof(body), &off, user) != 0) return 2;
    if (push_str(body, sizeof(body), &off, persona) != 0) return 2;
    if (off + 40 > sizeof(body)) return 2;
    memcpy(body + off, key_id, 16);
    off += 16;
    memcpy(body + off, uuid, 16);
    off += 16;
    put_u64_le(body + off, group);
    off += 8;

    uint8_t st = 255;
    uint8_t resp[256];
    size_t rlen = 0;
    if (arca_call(sock, 0x00B1U, body, off, &st, resp, sizeof(resp), &rlen) != 0) return 99;
    printf("status=%u\n", st);
    return (int)st;
}

static int cmd_check_eacces(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        int e = errno;
        printf("open_errno=%d (%s)\n", e, strerror(e));
        return (e == EACCES) ? 0 : 1;
    }
    char buf[64];
    ssize_t r = read(fd, buf, sizeof(buf));
    int e = errno;
    close(fd);
    if (r < 0) {
        printf("read_errno=%d (%s)\n", e, strerror(e));
        return (e == EACCES) ? 0 : 1;
    }
    printf("UNEXPECTED_READ bytes=%zd\n", r);
    return 1;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    if (strcmp(argv[1], "fresco-listen") == 0 && argc == 3) {
        return cmd_fresco_listen(argv[2]);
    }
    if (strcmp(argv[1], "ostiarius") == 0 && argc == 4) {
        return cmd_ostiarius(argv[2], argv[3]);
    }
    if (strcmp(argv[1], "moderamen") == 0 && argc == 4) {
        return cmd_moderamen(argv[2], argv[3]);
    }
    if (strcmp(argv[1], "arca-vk-mint") == 0 && argc == 8) {
        return cmd_arca_vk_mint(argv[2], argv[3], argv[4], argv[5], strtoull(argv[6], NULL, 0), argv[7]);
    }
    if (strcmp(argv[1], "arca-vk-load") == 0 && argc == 8) {
        return cmd_arca_vk_load(argv[2], argv[3], argv[4], argv[5], argv[6], strtoull(argv[7], NULL, 0));
    }
    if (strcmp(argv[1], "check-eacces") == 0 && argc == 3) {
        return cmd_check_eacces(argv[2]);
    }
    fprintf(stderr, "bad d2-probe args\n");
    return 2;
}
EOF

XCC_FLAGS="-target aarch64-unknown-freebsd16.0 --sysroot=$USER_SYSROOT -fuse-ld=lld -O2 -Wall -Werror"
"$CLANG" $XCC_FLAGS -I"$ROOT/atrium-tessera/core/include" \
    "$ROOT/atrium-tessera/kmod/tessera-keyload.c" -o "$WORK_DIR/tessera-keyload" \
    || gate_abort "failed cross-compiling tessera-keyload"
"$CLANG" $XCC_FLAGS -I"$ROOT/atrium-tessera/core/include" \
    "$ROOT/atrium-tessera/kmod/tessera-quota-set.c" -o "$WORK_DIR/tessera-quota-set" \
    || gate_abort "failed cross-compiling tessera-quota-set"
"$CLANG" $XCC_FLAGS -I"$ROOT/freebsd-src/usr/src/sys" \
    "$ROOT/freebsd-src/usr/src/usr.sbin/zzz/zzz.c" -o "$WORK_DIR/zzz" \
    || gate_abort "failed cross-compiling zzz"
"$CLANG" $XCC_FLAGS -static "$WORK_DIR/vestibulum_stub.c" -o "$WORK_DIR/vestibulum" \
    || gate_abort "failed cross-compiling vestibulum stub"
"$CLANG" $XCC_FLAGS "$WORK_DIR/d2_probe.c" -o "$WORK_DIR/d2-probe" \
    || gate_abort "failed cross-compiling d2-probe"

RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KERNEL_BIN" "$TESSERA_KO" \
    "$ARCAD_BIN" "$MODERAMEND_BIN" "$JAILD_BIN" "$PORTCULLISD_BIN" "$OSTIARIUS_BIN" \
    "$MKFS_TESSERA_BIN" "$FSCK_TESSERA_BIN" \
    "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" "$CLEANUP_PY" <<'PY' || py_rc=$?
import base64
import fcntl
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI, BASE_RAW_S, LOCK_PATH,
    KERNEL_BIN_S, TESSERA_KO_S,
    ARCAD_S, MODERAMEND_S, JAILD_S, PORTCULLISD_S, OSTIARIUS_S,
    MKFS_TESSERA_S, FSCK_TESSERA_S,
    LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S, CLEANUP_PY,
) = sys.argv[1:20]

ROOT = Path(ROOT_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
BASE_RAW = Path(BASE_RAW_S)
VM_DIR = BASE_RAW.parent

PID = os.getpid()
RUN_RAW_NAME = f"power-d2-run-{PID}.raw"
EVD_RAW_NAME = f"power-d2-evd-{PID}.raw"
RUN_RAW = VM_DIR / RUN_RAW_NAME
EVD_RAW = VM_DIR / EVD_RAW_NAME
STAGE_TAR = VM_DIR / f"power-d2-stage-{PID}.tar"
SERIAL_LOG = EVIDENCE_DIR / "guest-serial.log"

rows = []

def run_host(cmd):
    res = subprocess.run(cmd, text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(f"host cmd failed: {' '.join(map(str, cmd))}\n{res.stderr}")

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/d2gate
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /usr/local/sbin /usr/sbin \
    /etc/atrium/services.d /etc/atrium/session.d \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status /var/run/atrium/moderamen-power \
    /var/db/atrium/arca /var/lib/atrium/jails/org.atrium.vestibulum \
    /usr/local/share/atrium/apps/org.atrium.vestibulum/bin \
    /atrium/sockets/fresco /atrium/sockets/ostiarius /atrium/sockets/ostiarius-lock \
    /atrium/sockets/arca /atrium/sockets/portcullis
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets /var/lib/atrium /var/lib/atrium/jails
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
PK_ID=""
WK_ID=""
SK_ID=""
P_SHA=""
W_SHA=""
S_SHA=""
W_MD=""
S_MD=""
ok_step()   { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

install -m 0755 "$W/arcad"             /usr/local/bin/atrium-arcad
install -m 0755 "$W/moderamend"        /usr/local/bin/atrium-moderamend
install -m 0755 "$W/atrium-jaild"      /usr/local/bin/atrium-jaild
install -m 0755 "$W/portcullisd"       /usr/local/bin/portcullisd
install -m 0755 "$W/ostiarius"         /usr/local/bin/atrium-ostiarius
install -m 0755 "$W/mkfs-tessera"      /usr/local/bin/mkfs-tessera
install -m 0755 "$W/tessera-fsck"      /usr/local/bin/tessera-fsck
install -m 0755 "$W/tessera-keyload"   /usr/local/bin/tessera-keyload
install -m 0755 "$W/tessera-quota-set" /usr/local/bin/tessera-quota-set
install -m 0755 "$W/d2-probe"          /usr/local/bin/d2-probe
install -m 0755 "$W/zzz"               /usr/local/bin/zzz
install -m 0755 "$W/zzz"               /usr/sbin/zzz
install -m 0755 "$W/vestibulum"        /usr/local/share/atrium/apps/org.atrium.vestibulum/bin/vestibulum
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium-login.pam"  /etc/pam.d/atrium-login
install -m 0644 "$W/45-atrium-ostiarius.toml" /etc/atrium/services.d/45-atrium-ostiarius.toml
install -m 0644 "$W/org.atrium.vestibulum.toml" /etc/atrium/session.d/org.atrium.vestibulum.toml

# Check 2: boot_atrium_kernel_and_tesserakeys
KVER="$(sysctl -n kern.version 2>/dev/null || true)"
KSCH="$(sysctl -n kern.sched.name 2>/dev/null || true)"
KMOD_LOAD=1
if ! kldstat -q -n tessera_fs 2>/dev/null; then
    kldload /boot/kernel.d2gate/tessera_fs.ko >"$LOGS/kldload.log" 2>&1 || KMOD_LOAD=0
fi
if [ "$KMOD_LOAD" -eq 1 ] \
   && [ -c /dev/tesserakeys ] \
   && [ -c /dev/power ] \
   && sysctl kern.psci.suspend_count >/dev/null 2>&1 \
   && sysctl kern.tessera.suspend_count >/dev/null 2>&1 \
   && sysctl debug.psci.suspend_bounce=1 >"$LOGS/sysctl.log" 2>&1; then
    ok_step boot_atrium_kernel_and_tesserakeys "Laminar=$KSCH; /dev/tesserakeys + /dev/power + suspend_bounce=1 ready"
else
    fail_step boot_atrium_kernel_and_tesserakeys "kernel/kmod/device check failed (sched=$KSCH kmod=$KMOD_LOAD)"
fi

# Check 3: daemons_and_accounts_up
pw groupadd _login -g 50001 >/dev/null 2>&1 || true
pw useradd _login -u 50001 -g 50001 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
pw groupadd _ostiarius -g 50093 >/dev/null 2>&1 || true
pw useradd _ostiarius -u 50093 -g 50093 -G operator -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
pw groupadd _moderamen -g 65059 >/dev/null 2>&1 || true
pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
pw groupadd _volumes -g 65060 >/dev/null 2>&1 || true
pw useradd _volumes -u 65060 -g 65060 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
pw groupadd alice -g 1001 >/dev/null 2>&1 || true
pw useradd alice -u 1001 -g 1001 -m -d /home/alice -s /bin/sh >/dev/null 2>&1 || true
printf 'd2-test-passcode\n' | pw usermod alice -h 0 >/dev/null 2>&1 || true
mkdir -p /home/alice/.atrium/apps /home/alice/.atrium/persona-apps/work /home/alice/.atrium/persona-apps/school
chown root:wheel /home/alice/.atrium /home/alice/.atrium/apps
chmod 0755 /home/alice/.atrium /home/alice/.atrium/apps /home/alice/.atrium/persona-apps /home/alice/.atrium/persona-apps/work /home/alice/.atrium/persona-apps/school

for uid in 50002 50010 50011 50012; do
    pw groupadd "atrium-app-$uid" -g "$uid" >/dev/null 2>&1 || true
    pw useradd "atrium-app-$uid" -u "$uid" -g "$uid" -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
done

mkdir -p /var/db/atrium /var/run/atrium
chmod 0700 /var/db/atrium
cat > /var/db/atrium/app-registry <<'REG'
50002 _login org.atrium.vestibulum session
50010 alice org.atrium.curia session
50011 alice com.example.workapp persona=work
50012 alice com.example.schoolapp persona=school
REG
chmod 0600 /var/db/atrium/app-registry
cp /var/db/atrium/app-registry /var/run/atrium/app-registry
chmod 0644 /var/run/atrium/app-registry

chown _ostiarius:_ostiarius /atrium/sockets/ostiarius /atrium/sockets/ostiarius-lock
chmod 0755 /atrium/sockets/ostiarius /atrium/sockets/ostiarius-lock
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status /var/run/atrium/moderamen-power
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status /var/run/atrium/moderamen-power
chmod 0700 /var/db/atrium/arca

# Ensure standard devfsrules_jail (ruleset 4) is loaded for atrium-jaild.
if ! devfs rule -s 4 show 2>/dev/null | grep -q 'hide'; then
    service devfs restart >/dev/null 2>&1 || true
fi

rm -f /atrium/sockets/fresco/fresco.sock \
      /atrium/sockets/ostiarius/ostiarius.sock \
      /atrium/sockets/ostiarius/active-session \
      /atrium/sockets/ostiarius/session-locked \
      /atrium/sockets/ostiarius-lock/lock.sock \
      /atrium/sockets/arca/arcad.sock \
      /atrium/sockets/portcullis.sock \
      /atrium/sockets/portcullis/portcullis.sock \
      /var/run/atrium/jaild.sock \
      /var/run/atrium/moderamen-wm/moderamend-wm.sock \
      /var/run/atrium/moderamen-status/moderamend-status.sock \
      /var/run/atrium/moderamen-power/moderamend-power.sock

/usr/local/bin/d2-probe fresco-listen /atrium/sockets/fresco/fresco.sock >"$LOGS/fresco-listen.log" 2>&1 &
FRESCO_PID=$!

/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket /var/run/atrium/jaild.sock >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!

/usr/local/bin/portcullisd >"$LOGS/portcullisd.log" 2>&1 &
PORTCULLIS_PID=$!

ARCA_DIR=/var/db/atrium/arca \
ARCA_SOCKET=/atrium/sockets/arca/arcad.sock \
ARCA_APP_REGISTRY=/var/run/atrium/app-registry \
ARCA_VESTIBULUM_UID=50093 \
ARCA_SERVICES="atrium-volumes=65060" \
ARCA_SIGILLUM_SOCKET=none \
ARCA_TPM_SWTPM=none \
/usr/local/bin/atrium-arcad >"$LOGS/arcad.log" 2>&1 &
ARCAD_PID=$!

su -m _ostiarius -c 'env \
    OSTIARIUS_NO_BOOT=1 \
    OSTIARIUS_SOCK=/atrium/sockets/ostiarius/ostiarius.sock \
    OSTIARIUS_SEAT=/atrium/sockets/ostiarius/active-session \
    OSTIARIUS_LOCK_SOCK=/atrium/sockets/ostiarius-lock/lock.sock \
    OSTIARIUS_VERIFY_SOCK=none \
    BROKER_SOCK=/atrium/sockets/portcullis.sock \
    ARCA_SOCKET=/atrium/sockets/arca/arcad.sock \
    FRESCO_SOCK=/atrium/sockets/fresco/fresco.sock \
    SIGILLUM_SOCKET=none \
    /usr/local/bin/atrium-ostiarius --serve-prod' >"$LOGS/ostiarius.log" 2>&1 &
OSTIARIUS_PID=$!

j=0
while [ "$j" -lt 80 ] && [ ! -S /atrium/sockets/ostiarius/ostiarius.sock ]; do
    sleep 0.1
    j=$((j + 1))
done

su -m _moderamen -c '/usr/local/bin/atrium-moderamend' >"$LOGS/moderamend.log" 2>&1 &
MODERAMEN_PID=$!

i=0
while [ "$i" -lt 100 ]; do
    if [ -S /var/run/atrium/jaild.sock ] \
       && [ -S /atrium/sockets/portcullis.sock ] \
       && [ -S /atrium/sockets/arca/arcad.sock ] \
       && [ -S /atrium/sockets/ostiarius/ostiarius.sock ] \
       && [ -S /var/run/atrium/moderamen-power/moderamend-power.sock ]; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ -S /var/run/atrium/jaild.sock ] \
   && [ -S /atrium/sockets/portcullis.sock ] \
   && [ -S /atrium/sockets/arca/arcad.sock ] \
   && [ -S /atrium/sockets/ostiarius/ostiarius.sock ] \
   && [ -S /var/run/atrium/moderamen-power/moderamend-power.sock ] \
   && kill -0 "$JAILD_PID" 2>/dev/null \
   && kill -0 "$PORTCULLIS_PID" 2>/dev/null \
   && kill -0 "$ARCAD_PID" 2>/dev/null \
   && kill -0 "$OSTIARIUS_PID" 2>/dev/null \
   && kill -0 "$MODERAMEN_PID" 2>/dev/null; then
    ok_step daemons_and_accounts_up "jaild, portcullisd, arcad, ostiarius(_ostiarius 50093), moderamend(_moderamen 65059) live"
else
    fail_step daemons_and_accounts_up "one or more daemons failed to bind sockets"
fi

# Check 4: login_unlocks_arca (as org.atrium.vestibulum _login uid 50002)
LOGIN_OUT="$(su -m atrium-app-50002 -c '/usr/local/bin/d2-probe ostiarius /atrium/sockets/ostiarius/ostiarius.sock '\''{"op":"login","user":"alice","password":"d2-test-passcode","frontend":"cli"}'\''' 2>&1)"
LOGIN_RC=$?
printf 'LOGIN_RC=%s OUT=%s\n' "$LOGIN_RC" "$LOGIN_OUT" >"$LOGS/login.log"
SEAT_WHO="$(cat /atrium/sockets/ostiarius/active-session 2>/dev/null | tr -d '\r\n' || true)"
LOCK_NOW="$(cat /atrium/sockets/ostiarius/session-locked 2>/dev/null | tr -d '\r\n' || true)"
if [ "$LOGIN_RC" -eq 0 ] && [ "$SEAT_WHO" = "alice" ] && [ -z "$LOCK_NOW" ]; then
    ok_step login_unlocks_arca "vestibulum uid 50002 login -> alice active + Arca unlocked"
else
    fail_step login_unlocks_arca "login failed rc=$LOGIN_RC seat='$SEAT_WHO' lock='$LOCK_NOW' out=$LOGIN_OUT"
fi

# Check 5: sealed_keygroups_via_live_arcad
M=/mnt/d2-sealed
IMG=/var/tmp/d2-sealed.img
VK_ID=11223344556677889900aabbccddeeff
VOL_UUID=deadbeef11223344556677889900aa11
rm -f "$IMG"
mkdir -p "$M"
truncate -s 128M "$IMG"
DEV=/dev/$(mdconfig -a -t vnode -f "$IMG")
head -c 32 /dev/random > "$W/vk.key"
MNT_OK=0
if /usr/local/bin/tessera-keyload load "$W/vk.key" "$VK_ID" "$VOL_UUID" >"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload format "$VK_ID" "$VOL_UUID" "$DEV" >>"$LOGS/sealed.log" 2>&1 \
   && mount -t tessera -r "$DEV" "$M" >>"$LOGS/sealed.log" 2>&1 \
   && mount -u -o rw "$M" >>"$LOGS/sealed.log" 2>&1; then
    MNT_OK=1
fi

mkdir -p "$M/personal" "$M/work" "$M/school"
/usr/local/bin/tessera-quota-set "$M/personal" 33554432 >>"$LOGS/sealed.log" 2>&1 || true
/usr/local/bin/tessera-quota-set "$M/work" 33554432 >>"$LOGS/sealed.log" 2>&1 || true
/usr/local/bin/tessera-quota-set "$M/school" 33554432 >>"$LOGS/sealed.log" 2>&1 || true

PK_ID="$(su -m _volumes -c "/usr/local/bin/d2-probe arca-vk-mint /atrium/sockets/arca/arcad.sock alice personal $VOL_UUID 101 Personal" 2>>"$LOGS/sealed.log" || true)"
WK_ID="$(su -m _volumes -c "/usr/local/bin/d2-probe arca-vk-mint /atrium/sockets/arca/arcad.sock alice work $VOL_UUID 102 Work" 2>>"$LOGS/sealed.log" || true)"
SK_ID="$(su -m _volumes -c "/usr/local/bin/d2-probe arca-vk-mint /atrium/sockets/arca/arcad.sock alice school $VOL_UUID 103 School" 2>>"$LOGS/sealed.log" || true)"
printf 'PK_ID=%s\nWK_ID=%s\nSK_ID=%s\n' "$PK_ID" "$WK_ID" "$SK_ID" >>"$LOGS/sealed.log"

KG_OK=0
if [ "$MNT_OK" -eq 1 ] && [ "${#PK_ID}" -eq 32 ] && [ "${#WK_ID}" -eq 32 ] && [ "${#SK_ID}" -eq 32 ] \
   && /usr/local/bin/tessera-keyload group-create "$M" "$PK_ID" 101 >>"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload group-create "$M" "$WK_ID" 102 >>"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload group-create "$M" "$SK_ID" 103 >>"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload quota-group "$M/personal" 101 >>"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload quota-group "$M/work" 102 >>"$LOGS/sealed.log" 2>&1 \
   && /usr/local/bin/tessera-keyload quota-group "$M/school" 103 >>"$LOGS/sealed.log" 2>&1; then
    printf 'personal-data-d2-2026-12-17\n' > "$M/personal/p.txt"
    printf 'top-secret-work-payload-d2-2026\n' > "$M/work/secret.txt"
    printf 'school-notes-stay-open-d2-2026\n' > "$M/school/s.txt"
    sync
    P_SHA="$(sha256 -q "$M/personal/p.txt" 2>/dev/null || echo ERR)"
    W_SHA="$(sha256 -q "$M/work/secret.txt" 2>/dev/null || echo ERR)"
    S_SHA="$(sha256 -q "$M/school/s.txt" 2>/dev/null || echo ERR)"
    INFO_W="$(/usr/local/bin/tessera-keyload group-info "$M/work" 2>&1 || true)"
    if printf '%s' "$INFO_W" | grep -qi 'open'; then
        KG_OK=1
    fi
fi
if [ "$KG_OK" -eq 1 ]; then
    ok_step sealed_keygroups_via_live_arcad "arcad VK_MINT loaded Personal(101)/Work(102)/School(103) into /dev/tesserakeys; sha=$W_SHA"
else
    fail_step sealed_keygroups_via_live_arcad "sealed keygroup setup via arcad failed (see logs/sealed.log)"
fi

# Check 6: live_persona_apps_and_overlay_mounted
W_OVL_DIR=/home/alice/.atrium/persona-apps/work/com.example.workapp
W_OVL_IMG=/home/alice/.atrium/persona-apps/work/com.example.workapp.img
S_OVL_DIR=/home/alice/.atrium/persona-apps/school/com.example.schoolapp
S_OVL_IMG=/home/alice/.atrium/persona-apps/school/com.example.schoolapp.img
mkdir -p "$W_OVL_DIR" "$S_OVL_DIR"
OVL_OK=1
/usr/local/bin/mkfs-tessera --create -s 32 "$W_OVL_IMG" >"$LOGS/overlay.log" 2>&1 || OVL_OK=0
/usr/local/bin/mkfs-tessera --create -s 32 "$S_OVL_IMG" >>"$LOGS/overlay.log" 2>&1 || OVL_OK=0
W_MD="$(mdconfig -a -t vnode -f "$W_OVL_IMG" 2>>"$LOGS/overlay.log" || true)"
S_MD="$(mdconfig -a -t vnode -f "$S_OVL_IMG" 2>>"$LOGS/overlay.log" || true)"
if [ -n "$W_MD" ] && [ -n "$S_MD" ] \
   && mount -t tessera "/dev/$W_MD" "$W_OVL_DIR" >>"$LOGS/overlay.log" 2>&1 \
   && mount -t tessera "/dev/$S_MD" "$S_OVL_DIR" >>"$LOGS/overlay.log" 2>&1; then
    printf 'work-overlay-state\n' > "$W_OVL_DIR/state.txt"
    sync
else
    OVL_OK=0
fi

su -m atrium-app-50011 -c '/usr/local/share/atrium/apps/org.atrium.vestibulum/bin/vestibulum' >/dev/null 2>&1 &
WORK_PID=$!
su -m atrium-app-50012 -c '/usr/local/share/atrium/apps/org.atrium.vestibulum/bin/vestibulum' >/dev/null 2>&1 &
SCHOOL_PID=$!
sleep 0.3

if [ "$OVL_OK" -eq 1 ] && kill -0 "$WORK_PID" 2>/dev/null && kill -0 "$SCHOOL_PID" 2>/dev/null \
   && mount | grep -q "$W_OVL_DIR" && mount | grep -q "$S_OVL_DIR"; then
    ok_step live_persona_apps_and_overlay_mounted "work pid=$WORK_PID (uid 50011) + overlay /dev/$W_MD; school pid=$SCHOOL_PID (uid 50012) + overlay /dev/$S_MD"
else
    fail_step live_persona_apps_and_overlay_mounted "failed launching persona apps or overlays (ovl=$OVL_OK)"
fi

# Check 7: moderamen_peer_auth_and_toggle
UNAUTH_OUT="$(su -m atrium-app-50011 -c '/usr/local/bin/d2-probe moderamen /var/run/atrium/moderamen-power/moderamend-power.sock '\''{"op":"set_persona_lock_on_sleep","persona":"work","lock":true}'\''' 2>&1)"
UNAUTH_RC=$?
AUTH_OUT="$(su -m atrium-app-50010 -c '/usr/local/bin/d2-probe moderamen /var/run/atrium/moderamen-power/moderamend-power.sock '\''{"op":"set_persona_lock_on_sleep","persona":"work","lock":true}'\''' 2>&1)"
AUTH_RC=$?
QRY_OUT="$(su -m atrium-app-50010 -c '/usr/local/bin/d2-probe moderamen /var/run/atrium/moderamen-power/moderamend-power.sock '\''{"op":"query_power"}'\''' 2>&1)"
QRY_RC=$?
printf 'UNAUTH_RC=%s %s\nAUTH_RC=%s %s\nQRY_RC=%s %s\n' "$UNAUTH_RC" "$UNAUTH_OUT" "$AUTH_RC" "$AUTH_OUT" "$QRY_RC" "$QRY_OUT" >"$LOGS/moderamen-toggle.log"

if [ "$UNAUTH_RC" -eq 3 ] && [ "$AUTH_RC" -eq 0 ] && [ "$QRY_RC" -eq 0 ] \
   && printf '%s' "$QRY_OUT" | grep -q '"lock_personas_on_sleep":\["work"\]'; then
    ok_step moderamen_peer_auth_and_toggle "uid 50011 InhibitOnly denied; curia uid 50010 armed lock_personas_on_sleep=[\"work\"]"
else
    fail_step moderamen_peer_auth_and_toggle "toggle check failed (unauth=$UNAUTH_RC auth=$AUTH_RC qry=$QRY_RC)"
fi

# Check 8: suspend_triggers_full_d2_chain
P0="$(sysctl -n kern.psci.suspend_count 2>/dev/null || echo 0)"
T0="$(sysctl -n kern.tessera.suspend_count 2>/dev/null || echo 0)"
SUSP_OUT="$(su -m atrium-app-50010 -c '/usr/local/bin/d2-probe moderamen /var/run/atrium/moderamen-power/moderamend-power.sock '\''{"op":"request_action","action":"suspend"}'\''' 2>&1)"
SUSP_RC=$?

t=0
P1="$P0"
while [ "$t" -lt 300 ]; do
    P1="$(sysctl -n kern.psci.suspend_count 2>/dev/null || echo 0)"
    if [ "$P1" -gt "$P0" ] 2>/dev/null; then
        break
    fi
    sleep 0.1
    t=$((t + 1))
done
T1="$(sysctl -n kern.tessera.suspend_count 2>/dev/null || echo 0)"
LOCK_FILE_WHO="$(cat /atrium/sockets/ostiarius/session-locked 2>/dev/null | tr -d '\n' || true)"
JAIL_VEST_UP="$(jls -j app-org-atrium-vestibulum name 2>/dev/null || true)"
printf 'SUSP_RC=%s %s\nP=%s->%s T=%s->%s lock=%s jail=%s\n' \
    "$SUSP_RC" "$SUSP_OUT" "$P0" "$P1" "$T0" "$T1" "$LOCK_FILE_WHO" "$JAIL_VEST_UP" >"$LOGS/suspend-d2.log"

if [ "$SUSP_RC" -eq 0 ] && [ "$((P1 - P0))" -eq 1 ] && [ "$((T1 - T0))" -ge 1 ] \
   && [ "$LOCK_FILE_WHO" = "alice" ]; then
    ok_step suspend_triggers_full_d2_chain "psci +1 ($P1), tessera +$((T1 - T0)) ($T1), session-locked=alice, jail=${JAIL_VEST_UP:-none}"
else
    fail_step suspend_triggers_full_d2_chain "suspend chain failed (rc=$SUSP_RC P=$P0->$P1 T=$T0->$T1 lock='$LOCK_FILE_WHO')"
fi

# Check 9: post_wake_work_quiesced_school_alive
WORK_DEAD=0
if ! kill -0 "$WORK_PID" 2>/dev/null; then
    WORK_DEAD=1
fi
W_UNMOUNTED=0
if ! mount | grep -q "$W_OVL_DIR"; then
    W_UNMOUNTED=1
fi
SCHOOL_ALIVE=0
if kill -0 "$SCHOOL_PID" 2>/dev/null && mount | grep -q "$S_OVL_DIR"; then
    SCHOOL_ALIVE=1
fi
if [ "$WORK_DEAD" -eq 1 ] && [ "$W_UNMOUNTED" -eq 1 ] && [ "$SCHOOL_ALIVE" -eq 1 ]; then
    ok_step post_wake_work_quiesced_school_alive "work pid $WORK_PID stopped + overlay unmounted; school pid $SCHOOL_PID + overlay kept running"
else
    fail_step post_wake_work_quiesced_school_alive "work_dead=$WORK_DEAD w_umount=$W_UNMOUNTED school_alive=$SCHOOL_ALIVE"
fi

# Check 10: post_wake_work_key_dropped_eacces
EACCES_OUT="$(/usr/local/bin/d2-probe check-eacces "$M/work/secret.txt" 2>&1)"
EACCES_RC=$?
INFO_LOCKED="$(/usr/local/bin/tessera-keyload group-info "$M/work" 2>&1 || true)"
P_SHA_LOCKED="$(sha256 -q "$M/personal/p.txt" 2>/dev/null || echo ERR)"
S_SHA_LOCKED="$(sha256 -q "$M/school/s.txt" 2>/dev/null || echo ERR)"
printf 'EACCES_RC=%s %s\nINFO_LOCKED=%s\nP_SHA=%s S_SHA=%s\n' \
    "$EACCES_RC" "$EACCES_OUT" "$INFO_LOCKED" "$P_SHA_LOCKED" "$S_SHA_LOCKED" >"$LOGS/locked-read.log"

if [ "$EACCES_RC" -eq 0 ] && printf '%s' "$INFO_LOCKED" | grep -qi 'locked' \
   && [ "$P_SHA_LOCKED" = "$P_SHA" ] && [ "$S_SHA_LOCKED" = "$S_SHA" ]; then
    ok_step post_wake_work_key_dropped_eacces "work/secret.txt -> $EACCES_OUT (group locked); personal+school sha256 intact"
else
    fail_step post_wake_work_key_dropped_eacces "locked isolation failed (rc=$EACCES_RC info='$INFO_LOCKED' p=$P_SHA_LOCKED s=$S_SHA_LOCKED)"
fi

# Check 11: post_wake_arca_rejects_work_vk_load
WK_LOAD_LOCKED="$(su -m _volumes -c "/usr/local/bin/d2-probe arca-vk-load /atrium/sockets/arca/arcad.sock alice work $WK_ID $VOL_UUID 102" 2>&1)"
WK_LOCKED_RC=$?
SK_LOAD_OPEN="$(su -m _volumes -c "/usr/local/bin/d2-probe arca-vk-load /atrium/sockets/arca/arcad.sock alice school $SK_ID $VOL_UUID 103" 2>&1)"
SK_OPEN_RC=$?
if [ "$WK_LOCKED_RC" -eq 2 ] && [ "$SK_OPEN_RC" -eq 0 ]; then
    ok_step post_wake_arca_rejects_work_vk_load "arcad VK_LOAD(work) returned LOCKED (2); VK_LOAD(school) returned OK (0)"
else
    fail_step post_wake_arca_rejects_work_vk_load "unexpected VK_LOAD rc: work=$WK_LOCKED_RC ($WK_LOAD_LOCKED) school=$SK_OPEN_RC ($SK_LOAD_OPEN)"
fi

# Check 12: unlock_reloads_work_key_and_restores_access
UNL_OUT="$(su -m atrium-app-50002 -c '/usr/local/bin/d2-probe ostiarius /atrium/sockets/ostiarius/ostiarius.sock '\''{"op":"unlock","password":"d2-test-passcode"}'\''' 2>&1)"
UNL_RC=$?
LOCK_AFTER="$(cat /atrium/sockets/ostiarius/session-locked 2>/dev/null | tr -d '\r\n' || true)"
W_SHA_AFTER="$(sha256 -q "$M/work/secret.txt" 2>/dev/null || echo ERR)"
INFO_AFTER="$(/usr/local/bin/tessera-keyload group-info "$M/work" 2>&1 || true)"
printf 'UNL_RC=%s %s\nLOCK_AFTER=%s\nW_SHA_AFTER=%s\nINFO_AFTER=%s\n' \
    "$UNL_RC" "$UNL_OUT" "$LOCK_AFTER" "$W_SHA_AFTER" "$INFO_AFTER" >"$LOGS/unlock.log"

if [ "$UNL_RC" -eq 0 ] && [ -z "$LOCK_AFTER" ] \
   && [ "$W_SHA_AFTER" = "$W_SHA" ] && printf '%s' "$INFO_AFTER" | grep -qi 'open'; then
    ok_step unlock_reloads_work_key_and_restores_access "ostiarius Unlock cleared lock, V_UNLOCK_PERSONA reloaded key, work/secret.txt sha256=$W_SHA_AFTER"
else
    fail_step unlock_reloads_work_key_and_restores_access "unlock failed (rc=$UNL_RC sha=$W_SHA_AFTER vs $W_SHA info='$INFO_AFTER')"
fi

# Check 13: clean_unmount_and_fsck
kill "$SCHOOL_PID" 2>/dev/null || true
wait "$SCHOOL_PID" 2>/dev/null || true
UMOUNT_OK=1
umount "$S_OVL_DIR" >>"$LOGS/fsck.log" 2>&1 || UMOUNT_OK=0
[ -n "$S_MD" ] && mdconfig -d -u "${S_MD#md}" >>"$LOGS/fsck.log" 2>&1 || true
umount "$M" >>"$LOGS/fsck.log" 2>&1 || UMOUNT_OK=0
mdconfig -d -u "${DEV#md}" >>"$LOGS/fsck.log" 2>&1 || UMOUNT_OK=0

# Teardown vestibulum lock-screen jail via logout or process cleanup before checks.
su -m atrium-app-50002 -c '/usr/local/bin/d2-probe ostiarius /atrium/sockets/ostiarius/ostiarius.sock '\''{"op":"logout"}'\''' >>"$LOGS/logout.log" 2>&1 || true
for p in "$MODERAMEN_PID" "$OSTIARIUS_PID" "$ARCAD_PID" "$PORTCULLIS_PID" "$JAILD_PID" "$FRESCO_PID"; do
    kill "$p" 2>/dev/null || true
done
for p in "$MODERAMEN_PID" "$OSTIARIUS_PID" "$ARCAD_PID" "$PORTCULLIS_PID" "$JAILD_PID" "$FRESCO_PID"; do
    wait "$p" 2>/dev/null || true
done

FSCK_OVL_OUT="$(/usr/local/bin/tessera-fsck "$W_OVL_IMG" 2>&1 || true)"
printf '%s\n' "$FSCK_OVL_OUT" >>"$LOGS/fsck.log"
if [ "$UMOUNT_OK" -eq 1 ] && printf '%s' "$FSCK_OVL_OUT" | grep -q 'CLEAN'; then
    ok_step clean_unmount_and_fsck "all overlays + sealed volume unmounted cleanly; work overlay tessera-fsck CLEAN"
else
    fail_step clean_unmount_and_fsck "unmount/fsck failed (umount=$UMOUNT_OK; see logs/fsck.log)"
fi

# Check 14: zero_kernel_and_daemon_panics
dmesg >"$LOGS/dmesg.log" 2>&1 || true
PANIC_HIT=0
if grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null; then
    PANIC_HIT=1
fi
if grep -qi 'panicked at' "$LOGS/arcad.log" "$LOGS/portcullisd.log" "$LOGS/jaild.log" "$LOGS/ostiarius.log" "$LOGS/moderamend.log" 2>/dev/null; then
    PANIC_HIT=1
fi
if [ "$PANIC_HIT" -eq 0 ]; then
    ok_step zero_kernel_and_daemon_panics "zero kernel panics/KASSERTs/traps and zero Rust daemon panics"
else
    fail_step zero_kernel_and_daemon_panics "panic detected in dmesg or daemon logs"
fi
'''

STAGE_BINS = [
    ("arcad", ARCAD_S),
    ("moderamend", MODERAMEND_S),
    ("atrium-jaild", JAILD_S),
    ("portcullisd", PORTCULLISD_S),
    ("ostiarius", OSTIARIUS_S),
    ("mkfs-tessera", MKFS_TESSERA_S),
    ("tessera-fsck", FSCK_TESSERA_S),
    ("tessera-keyload", str(WORK / "tessera-keyload")),
    ("tessera-quota-set", str(WORK / "tessera-quota-set")),
    ("d2-probe", str(WORK / "d2-probe")),
    ("zzz", str(WORK / "zzz")),
    ("vestibulum", str(WORK / "vestibulum")),
]
STAGE_FILES = [
    ("tessera_fs.ko", TESSERA_KO_S),
    ("jaild.policy.toml", str(ROOT / "etc/jaild.policy.toml")),
    ("atrium-login.pam", str(ROOT / "portcullis/ostiarius/etc/pam.d/atrium-login")),
    ("45-atrium-ostiarius.toml", str(ROOT / "portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml")),
    ("org.atrium.vestibulum.toml", str(ROOT / "portcullis/ostiarius/etc/session.d/org.atrium.vestibulum.toml")),
]

try:
    with tempfile.TemporaryDirectory(prefix="power-d2-stage-") as td:
        with tarfile.open(STAGE_TAR, "w") as tf:
            kdst = os.path.join(td, "kernel")
            shutil.copy2(KERNEL_BIN_S, kdst)
            run_host([LLVM_STRIP, "--strip-debug", kdst])
            tf.add(kdst, arcname="kernel")
            for arcname, hostpath in STAGE_BINS:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                run_host([LLVM_STRIP, "--strip-debug", dst])
                tf.add(dst, arcname=arcname)
            for arcname, hostpath in STAGE_FILES:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                if arcname.endswith(".ko"):
                    run_host([LLVM_STRIP, "--strip-debug", dst])
                tf.add(dst, arcname=arcname)
            drv = os.path.join(td, "run-d2.sh")
            with open(drv, "w") as f:
                f.write(GUEST_DRIVER)
            os.chmod(drv, 0o755)
            tf.add(drv, arcname="run-d2.sh")
    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)
    rows.append(("prerequisites_and_stage", 0, f"packed stage tar ({os.path.getsize(STAGE_TAR)} bytes)"))
except Exception:
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

with open(EVD_RAW, "wb") as f:
    f.truncate(16 * 1024 * 1024)

class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return bytes(self.buf[start_pos:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout ({timeout_s}s) waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(RUN_RAW)], check=True)
    vmm = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(RUN_RAW), "--disk", str(STAGE_TAR), "--disk", str(EVD_RAW),
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        send_cmd(proc, reader, "rm -rf /opt/d2gate && install -d -m 0755 /opt/d2gate /boot/kernel.d2gate", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/d2gate; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "cp /opt/d2gate/kernel /boot/kernel.d2gate/kernel && "
            "cp /opt/d2gate/tessera_fs.ko /boot/kernel.d2gate/tessera_fs.ko && "
            "chmod 555 /boot/kernel.d2gate/kernel /boot/kernel.d2gate/tessera_fs.ko && "
            "printf 'tessera_fs_load=\"YES\"\\n' > /boot/loader.conf.local && "
            "(grep -q '^kern.sched.name=' /boot/loader.conf || printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf) && "
            "nextboot -k kernel.d2gate && echo NEXTBOOT_OK",
            "NB", 120,
        )
        if "NEXTBOOT_OK" not in nb:
            raise RuntimeError(f"nextboot setup failed: {nb}")

        p_reb = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        send_cmd(proc, reader, "sh /opt/d2gate/run-d2.sh; echo D2_DONE=$?", "D2DONE", 300)
        send_cmd(proc, reader, "(cd /opt/d2gate && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    if EVD_RAW.stat().st_size > 0:
        with tarfile.open(EVD_RAW, "r:") as tf:
            tf.extractall(EVIDENCE_DIR)
    res_tsv = EVIDENCE_DIR / "results.tsv"
    if res_tsv.exists():
        for line in res_tsv.read_text().splitlines():
            parts = line.split("\t", 3)
            if len(parts) == 4 and parts[0] == "CHECK":
                rows.append((parts[1], int(parts[2]), parts[3]))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=10)
    subprocess.run(["python3", CLEANUP_PY, str(VM_DIR), RUN_RAW_NAME, EVD_RAW_NAME], check=False)
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

# Fold clean poweroff/cleanup status into the 14th check if needed.
if poweroff_rc != 0:
    rows.append(("poweroff_and_cleanup", 1, f"poweroff_rc={poweroff_rc}"))

with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
PY

[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc msg; do
    [ -n "$name" ] || continue
    if [ "$rc" = "0" ]; then
        ok "$name ($msg)"
    else
        bad "$name (rc=$rc: $msg)"
    fi
done < "$RESULTS_FILE"

gate_end
exit $?
