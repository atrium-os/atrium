#!/bin/sh
# vaahana-wave4-gate.sh: run Wave 4 cross-built FreeBSD Atrium test suites
# inside a fresh disposable APFS clone under Vaahana on Apple Silicon macOS.
#
# Defaults to ARCH=aarch64 (native HVF via `vaahana run`, SMP=4, MEM=2G).
# Covers:
#   - navigatord (all 87+ unit/integration tests, reconciled against --list)
#   - Crypta & VPN-only link delivery (crypta workspace, atrium-links,
#     atrium-net netconf/net-proto/atrium-mdns, portcullisd link/persona checks)
#   - Calendar / Praeco / Forum Shelf reminder delivery (incl. 33-week regression)
#   - Officina Write Equations & Fields (officina-text, officina-convert lib/fields/equations)
#
# Usage:
#   sh scripts/vaahana-wave4-gate.sh [--skip-build]
#
# Environment overrides:
#   ARCH          aarch64 (default) or amd64
#   VAAHANA_BIN   default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI  default: vaahana-uefi.fd (arm64) or vaahana-uefi-x86.fd (amd64)
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-{arm64,amd64}/base.raw
#   SYSROOT       default: <repo>/sysroot (arm64) or <repo>/sysroot-amd64 (amd64)
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/vaahana-wave4-evidence
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,23p' "$0"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH="${ARCH:-aarch64}"
case "$ARCH" in
    aarch64|arm64)
        ARCH=aarch64
        RUST_TARGET=aarch64-unknown-freebsd
        SYSROOT="${SYSROOT:-$ROOT/sysroot}"
        BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
        VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
        export CC_aarch64_unknown_freebsd="${CC_aarch64_unknown_freebsd:-clang}"
        export AR_aarch64_unknown_freebsd="${AR_aarch64_unknown_freebsd:-/opt/homebrew/opt/llvm/bin/llvm-ar}"
        export CFLAGS_aarch64_unknown_freebsd="${CFLAGS_aarch64_unknown_freebsd:---target=aarch64-unknown-freebsd --sysroot=$SYSROOT}"
        ;;
    amd64|x86_64)
        ARCH=amd64
        RUST_TARGET=x86_64-unknown-freebsd
        SYSROOT="${SYSROOT:-$ROOT/sysroot-amd64}"
        BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
        VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}"
        export CC_x86_64_unknown_freebsd="${CC_x86_64_unknown_freebsd:-clang}"
        export AR_x86_64_unknown_freebsd="${AR_x86_64_unknown_freebsd:-/opt/homebrew/opt/llvm/bin/llvm-ar}"
        export CFLAGS_x86_64_unknown_freebsd="${CFLAGS_x86_64_unknown_freebsd:---target=x86_64-unknown-freebsd --sysroot=$SYSROOT}"
        ;;
    *)
        echo "error: ARCH must be aarch64 or amd64" >&2
        exit 2
        ;;
esac

VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/vaahana-wave4-evidence}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"

# 36 checks: prereqs + 31 FreeBSD guest test suites + navigatord --list reconcile
#            + 33-week regression check + clean poweroff + clone cleanup
gate_begin vaahana-wave4-gate 36

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing: $LLVM_STRIP"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/navigatord" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/navigatord-build.json") \
        || gate_abort "cross-build navigatord ($RUST_TARGET)"
    (cd "$ROOT/crypta" && cargo build -p crypta-engine --bin atrium-crypta-wg --target "$RUST_TARGET" && cargo test --workspace --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/crypta-build.json") \
        || gate_abort "cross-build crypta ($RUST_TARGET)"
    (cd "$ROOT/atrium-links" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-links-build.json") \
        || gate_abort "cross-build atrium-links ($RUST_TARGET)"
    (cd "$ROOT/atrium-net" && cargo test --workspace --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-net-build.json") \
        || gate_abort "cross-build atrium-net ($RUST_TARGET)"
    (cd "$ROOT/portcullis" && cargo test -p portcullisd --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/portcullisd-build.json") \
        || gate_abort "cross-build portcullisd ($RUST_TARGET)"
    (cd "$ROOT/praeco" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/praeco-build.json") \
        || gate_abort "cross-build praeco ($RUST_TARGET)"
    (cd "$ROOT/forum-shelf" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/forum-shelf-build.json") \
        || gate_abort "cross-build forum-shelf ($RUST_TARGET)"
    (cd "$ROOT/atrium-calendar" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-calendar-build.json") \
        || gate_abort "cross-build atrium-calendar ($RUST_TARGET)"
    (cd "$ROOT/officina-text" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-text-build.json") \
        || gate_abort "cross-build officina-text ($RUST_TARGET)"
    (cd "$ROOT/officina-convert" && cargo test --lib --test fields --test equations --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-convert-build.json") \
        || gate_abort "cross-build officina-convert ($RUST_TARGET)"
fi

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

python3 - "$ROOT" "$ARCH" "$RUST_TARGET" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" <<'PY'
import fcntl
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

ROOT, ARCH, RUST_TARGET, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR, LLVM_STRIP, RESULTS_FILE = sys.argv[1:11]
VM_DIR = os.path.dirname(BASE_RAW)
RUN_RAW = os.path.join(VM_DIR, f"gate-w4-run-{ARCH}-{os.getpid()}.raw")
STAGE_TAR = os.path.join(VM_DIR, f"gate-w4-stage-{ARCH}-{os.getpid()}.tar")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "vaahana-wave4-gate-serial.log")


def load_artifacts(json_path):
    exes = {}
    with open(json_path) as f:
        for line in f:
            try:
                m = json.loads(line)
            except Exception:
                continue
            if m.get("reason") != "compiler-artifact":
                continue
            tgt = m.get("target", {})
            kinds = tgt.get("kind", [])
            name = tgt.get("name", "")
            is_test = m.get("profile", {}).get("test", False)
            ex = m.get("executable")
            if ex and is_test:
                kind = "lib" if any(k in ("lib", "rlib", "cdylib") for k in kinds) else (kinds[0] if kinds else "other")
                exes[(kind, name)] = ex
    return exes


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
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def parse_list(output):
    names = []
    for line in output.splitlines():
        line = line.strip()
        if line.endswith(": test"):
            names.append(line[:-6])
    return names


def parse_executed(output):
    ok_names = []
    fail_names = []
    ignored_names = []
    for line in output.splitlines():
        m = re.match(r"^test (.+?) \.\.\. (ok|FAILED|ignored)\s*$", line.strip())
        if m:
            name, st = m.group(1), m.group(2)
            if st == "ok":
                ok_names.append(name)
            elif st == "FAILED":
                fail_names.append(name)
            else:
                ignored_names.append(name)
    return ok_names, fail_names, ignored_names


nav = load_artifacts(os.path.join(EVIDENCE_DIR, "navigatord-build.json"))
cr = load_artifacts(os.path.join(EVIDENCE_DIR, "crypta-build.json"))
al = load_artifacts(os.path.join(EVIDENCE_DIR, "atrium-links-build.json"))
an = load_artifacts(os.path.join(EVIDENCE_DIR, "atrium-net-build.json"))
pc = load_artifacts(os.path.join(EVIDENCE_DIR, "portcullisd-build.json"))
pr = load_artifacts(os.path.join(EVIDENCE_DIR, "praeco-build.json"))
fs = load_artifacts(os.path.join(EVIDENCE_DIR, "forum-shelf-build.json"))
cal = load_artifacts(os.path.join(EVIDENCE_DIR, "atrium-calendar-build.json"))
ot = load_artifacts(os.path.join(EVIDENCE_DIR, "officina-text-build.json"))
oc = load_artifacts(os.path.join(EVIDENCE_DIR, "officina-convert-build.json"))

suites = [
    ("navigatord_bin", "navigatord_test", nav[("bin", "navigatord")], "", ""),
    ("crypta_proto_lib", "crypta_proto_lib", cr[("lib", "crypta_proto")], "", ""),
    ("crypta_wg_lib", "crypta_wg_lib", cr[("lib", "crypta_wg")], "", ""),
    ("crypta_wg_own", "crypta_wg_own", cr[("test", "own")], "", ""),
    ("crypta_wg_boringtun", "crypta_wg_boringtun", cr[("test", "boringtun")], "", ""),
    ("crypta_ac_lib", "crypta_ac_lib", cr[("lib", "crypta_ac")], "", ""),
    ("crypta_gp_lib", "crypta_gp_lib", cr[("lib", "crypta_gp")], "", ""),
    ("crypta_ctl_lib", "crypta_ctl_lib", cr[("lib", "crypta_ctl")], "", ""),
    ("crypta_engine_bin", "crypta_engine_bin", cr[("bin", "atrium-crypta-wg")], "", ""),
    ("crypta_engine_test", "crypta_engine_test", cr[("test", "engine")], "", ""),
    ("cryptad_bin", "cryptad_bin", cr[("bin", "atrium-cryptad")], "", ""),
    ("atrium_links_lib", "atrium_links_lib", al[("lib", "atrium_links")], "", ""),
    ("atrium_mdns_lib", "atrium_mdns_lib", an[("lib", "atrium_mdns")], "", ""),
    ("net_proto_lib", "net_proto_lib", an[("lib", "net_proto")], "", ""),
    ("atrium_netconf_lib", "atrium_netconf_lib", an[("lib", "atrium_netconf")], "", ""),
    ("portcullisd_bin", "portcullisd_bin", pc[("bin", "portcullisd")], "", ""),
    ("portcullisd_lib_vpn_personas", "portcullisd_lib", pc[("lib", "portcullisd")], "--skip jail_request:: --skip system_services::", ""),
    ("atrium_calendar_lib", "atrium_calendar_lib", cal[("lib", "atrium_calendar")], "", ""),
    ("atrium_calendar_reminders", "atrium_calendar_reminders", cal[("test", "reminders")], "", ""),
    ("atrium_calendar_planning", "atrium_calendar_planning", cal[("test", "planning")], "", ""),
    ("atrium_calendar_views", "atrium_calendar_views", cal[("test", "views")], "", ""),
    ("atrium_calendar_service", "atrium_calendar_service", cal[("test", "service")], "", "FASTI_TEST_BIN=/root/tests/fastid"),
    ("atrium_calendar_ical", "atrium_calendar_ical", cal[("bin", "calendar-ical")], "", ""),
    ("praeco_lib", "praeco_lib", pr[("lib", "praeco")], "", ""),
    ("praeco_wire", "praeco_wire", pr[("test", "wire")], "", ""),
    ("forum_shelf_lib", "forum_shelf_lib", fs[("lib", "forum_shelf")], "", ""),
    ("forum_shelf_reminders", "forum_shelf_reminders", fs[("test", "reminders")], "", ""),
    ("officina_text_lib", "officina_text_lib", ot[("lib", "officina_text")], "", "ATRIUM_FONTS_DIR=/root/tests/fonts"),
    ("officina_convert_lib", "officina_convert_lib", oc[("lib", "officina_convert")], "", "ATRIUM_FONTS_DIR=/root/tests/fonts"),
    ("officina_convert_fields", "officina_convert_fields", oc[("test", "fields")], "", "ATRIUM_FONTS_DIR=/root/tests/fonts"),
    ("officina_convert_equations", "officina_convert_equations", oc[("test", "equations")], "", "ATRIUM_FONTS_DIR=/root/tests/fonts"),
]
# 1 (prereqs) + 31 (suites) + 1 (navigatord_reconcile) + 1 (calendar_33_week_regression) + 1 (poweroff) + 1 (cleanup) = 36 checks.

file_map = []
seen = set()
for _, bin_name, host_path, _, _ in suites:
    if bin_name not in seen:
        file_map.append((bin_name, host_path))
        seen.add(bin_name)

file_map.extend([
    ("atrium-crypta-wg", os.path.join(ROOT, f"crypta/target/{RUST_TARGET}/debug/atrium-crypta-wg")),
    ("fastid", os.path.join(ROOT, f"atrium-calendar/target/{RUST_TARGET}/debug/fastid")),
])

try:
    with tempfile.TemporaryDirectory(prefix="vaahana-w4-") as td:
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in file_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                tf.add(dst, arcname=arcname)
            fonts_dir = os.path.join(ROOT, "fonts")
            if os.path.isdir(fonts_dir):
                tf.add(fonts_dir, arcname="fonts")
    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)
except Exception:
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
rows = []
poweroff_rc = -1
nav_reconcile_rc = 1
nav_reconcile_msg = "not run"
cal33_rc = 1
cal33_msg = "not run"
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    if ARCH == "aarch64":
        vmm_cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
                   "--disk", RUN_RAW, "--disk", STAGE_TAR]
        poweroff_label = "PSCI SYSTEM_OFF clean poweroff"
    else:
        vmm_cmd = [VAAHANA, "x86-sys", "--firmware", UEFI, "--pci", "--mem", "2G", "--smp", "1",
                   "--disk", RUN_RAW, "--disk", f"{STAGE_TAR},ro", "--net"]
        poweroff_label = "ACPI S5 clean poweroff"

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        wg_dir = os.path.join(ROOT, f"crypta/target/{RUST_TARGET}/debug")
        send_cmd(proc, reader, f"mkdir -p /root/tests {wg_dir}", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /root/tests; echo stage_rc=$?", "STAGED", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, f"cp /root/tests/atrium-crypta-wg {wg_dir}/", "WGCP", 30)

        for idx, (suite_name, bin_name, _, extra_args, env_prefix) in enumerate(suites):
            list_out = send_cmd(proc, reader, f"/root/tests/{bin_name} --list {extra_args}; echo LIST_RC=$?", f"L{idx}", 120)
            with open(os.path.join(EVIDENCE_DIR, f"{suite_name}.list.log"), "w") as lf:
                lf.write(list_out)

            run_cmd = f"cd /root/tests && {env_prefix} /root/tests/{bin_name} {extra_args}; echo EXIT_CODE=$?"
            out = send_cmd(proc, reader, run_cmd, f"S{idx}", 300)
            with open(os.path.join(EVIDENCE_DIR, f"{suite_name}.log"), "w") as sf:
                sf.write(out)

            m_rc = re.search(r"EXIT_CODE=(\d+)", out)
            rc = int(m_rc.group(1)) if m_rc else -1
            m_res = re.findall(r"test result: [^\r\n]+", out)
            summary = m_res[-1] if m_res else "no test result"

            listed = parse_list(list_out)
            ok_names, fail_names, ignored_names = parse_executed(out)
            missing = sorted(set(listed) - set(ok_names) - set(ignored_names))
            if listed and (missing or fail_names):
                rc = 1 if rc == 0 else rc
                summary = f"{summary}; missing={len(missing)} failed={len(fail_names)}"

            if suite_name == "navigatord_bin":
                if rc == 0 and len(listed) >= 87 and set(ok_names) == set(listed) and not fail_names and not ignored_names:
                    nav_reconcile_rc = 0
                    nav_reconcile_msg = f"listed={len(listed)} executed_ok={len(ok_names)} missing=0 failed=0"
                else:
                    nav_reconcile_rc = 1
                    nav_reconcile_msg = (
                        f"rc={rc} listed={len(listed)} ok={len(ok_names)} "
                        f"missing={missing[:5]} failed={fail_names[:5]} ignored={ignored_names[:5]}"
                    )

            if suite_name == "atrium_calendar_reminders":
                target = "eight_staggered_series_through_week_32_do_not_starve_week_33_one_offs_or_snoozes_and_do_not_replay_moved_occurrence"
                if rc == 0 and target in ok_names:
                    cal33_rc = 0
                    cal33_msg = f"{target} passed ({len(ok_names)}/{len(listed)} ok)"
                else:
                    cal33_rc = 1
                    cal33_msg = f"rc={rc} target_ok={target in ok_names}"

            rows.append((suite_name, rc, summary))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    for p_rm in (RUN_RAW, STAGE_TAR):
        if os.path.exists(p_rm):
            os.unlink(p_rm)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (not os.path.exists(RUN_RAW) and not os.path.exists(STAGE_TAR)) else 1
with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
    rf.write(f"navigatord_reconcile\t{nav_reconcile_rc}\t{nav_reconcile_msg}\n")
    rf.write(f"calendar_33_week_regression\t{cal33_rc}\t{cal33_msg}\n")
    rf.write(f"__poweroff__\t{poweroff_rc}\t{poweroff_label}\n")
    rf.write(f"__cleanup__\t{cleanup_ok}\tdisposable clone & stage tar deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
