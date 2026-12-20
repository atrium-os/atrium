#!/bin/sh
# vaahana-mac-gate.sh: run cross-built FreeBSD Atrium test suites inside a
# fresh disposable APFS clone under Vaahana on Apple Silicon macOS.
#
# Defaults to ARCH=aarch64 (native HVF via `vaahana run`, SMP=4). Set
# ARCH=amd64 to run x86_64-unknown-freebsd (`vaahana x86-sys`, SMP=4, MEM=4G).
#
# Usage:
#   sh scripts/vaahana-mac-gate.sh [--skip-build]
#
# Environment overrides:
#   ARCH          aarch64 (default) or amd64
#   VAAHANA_BIN   default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI  default: vaahana-uefi.fd (arm64) or vaahana-uefi-x86.fd (amd64)
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-{arm64,amd64}/base.raw
#   SYSROOT       default: <repo>/sysroot (arm64) or <repo>/sysroot-amd64 (amd64)
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/vaahana-gate-evidence
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,18p' "$0"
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
        ;;
    amd64|x86_64)
        ARCH=amd64
        RUST_TARGET=x86_64-unknown-freebsd
        SYSROOT="${SYSROOT:-$ROOT/sysroot-amd64}"
        BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
        VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}"
        ;;
    *)
        echo "error: ARCH must be aarch64 or amd64" >&2
        exit 2
        ;;
esac

VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/vaahana-gate-evidence}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"

# 21 checks: prereqs + 18 FreeBSD guest test suites + clean poweroff + clone cleanup
gate_begin vaahana-mac-gate 21

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing: $LLVM_STRIP"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/praeco" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/praeco-build.json") \
        || gate_abort "cross-build praeco ($RUST_TARGET)"
    (cd "$ROOT/forum-shelf" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/forum-shelf-build.json") \
        || gate_abort "cross-build forum-shelf ($RUST_TARGET)"
    (cd "$ROOT/atrium-calendar" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-calendar-build.json") \
        || gate_abort "cross-build atrium-calendar ($RUST_TARGET)"
    (cd "$ROOT/portcullis" && cargo build -p opifex --bin opifex-check --bin opifex-fetch --target "$RUST_TARGET" && cargo test -p opifex --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/opifex-build.json") \
        || gate_abort "cross-build opifex ($RUST_TARGET)"
    (cd "$ROOT/fresco-3d" && cargo test --no-run --target "$RUST_TARGET" --features vulkan-extension --message-format=json-render-diagnostics > "$EVIDENCE_DIR/fresco-3d-build.json") \
        || gate_abort "cross-build fresco-3d ($RUST_TARGET)"
    (cd "$ROOT/atrium-spv-compile" && cargo build --target "$RUST_TARGET") \
        || gate_abort "cross-build atrium-spv-compile ($RUST_TARGET)"
    # Shared library (cdylib) must not link executable Scrt1.o.
    (cd "$ROOT/atrium-vk-icd" && RUSTFLAGS="-C link-arg=--sysroot=$SYSROOT -C link-arg=-L$SYSROOT/lib -C link-arg=-L$SYSROOT/usr/lib -C link-arg=$SYSROOT/usr/lib/crti.o -C link-arg=$SYSROOT/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$SYSROOT/usr/lib/crtendS.o -C link-arg=$SYSROOT/usr/lib/crtn.o" cargo build --lib --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-vk-icd-lib.json") \
        || gate_abort "cross-build atrium-vk-icd cdylib ($RUST_TARGET)"
    (cd "$ROOT/atrium-vk-icd" && cargo test --no-run --target "$RUST_TARGET" --message-format=json-render-diagnostics > "$EVIDENCE_DIR/atrium-vk-icd-build.json") \
        || gate_abort "cross-build atrium-vk-icd tests ($RUST_TARGET)"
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
RUN_RAW = os.path.join(VM_DIR, f"gate-run-{ARCH}-{os.getpid()}.raw")
STAGE_TAR = os.path.join(VM_DIR, f"gate-stage-{ARCH}-{os.getpid()}.tar")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "vaahana-mac-gate-serial.log")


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


vk = load_artifacts(os.path.join(EVIDENCE_DIR, "atrium-vk-icd-build.json"))
pr = load_artifacts(os.path.join(EVIDENCE_DIR, "praeco-build.json"))
fs = load_artifacts(os.path.join(EVIDENCE_DIR, "forum-shelf-build.json"))
cal = load_artifacts(os.path.join(EVIDENCE_DIR, "atrium-calendar-build.json"))
op = load_artifacts(os.path.join(EVIDENCE_DIR, "opifex-build.json"))
f3d = load_artifacts(os.path.join(EVIDENCE_DIR, "fresco-3d-build.json"))

suites = [
    ("praeco_lib", "praeco_lib", pr[("lib", "praeco")], ""),
    ("praeco_wire", "praeco_wire", pr[("test", "wire")], ""),
    ("forum_shelf_lib", "forum_shelf_lib", fs[("lib", "forum_shelf")], ""),
    ("forum_shelf_reminders", "forum_shelf_reminders", fs[("test", "reminders")], ""),
    ("atrium_calendar_lib", "atrium_calendar_lib", cal[("lib", "atrium_calendar")], ""),
    ("atrium_calendar_reminders", "atrium_calendar_reminders", cal[("test", "reminders")], ""),
    ("opifex_lib", "opifex_lib", op[("lib", "opifex")], ""),
    ("opifex_renderer", "opifex_daemon", op[("test", "daemon")], "renderer"),
    ("fresco_3d_lib", "fresco_3d_lib", f3d[("lib", "fresco_3d")], ""),
    ("fresco_3d_extension_isolation", "fresco_3d_extension_isolation", f3d[("test", "extension_isolation")], ""),
    ("atrium_vk_icd_lib", "atrium_vk_icd_lib", vk[("lib", "atrium_vk_icd")], ""),
    ("atrium_vk_icd_phase1_capability_audit", "vk_phase1", vk[("test", "phase1_capability_audit")], ""),
    ("atrium_vk_icd_loader_contract", "vk_loader_contract", vk[("test", "loader_contract")], ""),
    ("atrium_vk_icd_tier2_pipeline_wire", "vk_tier2_pipeline_wire", vk[("test", "tier2_pipeline_wire")], ""),
    ("atrium_vk_icd_tier2_present", "vk_tier2_present", vk[("test", "tier2_present")], ""),
    ("atrium_vk_icd_tier2_render_pixels", "vk_tier2_render_pixels", vk[("test", "tier2_render_pixels")], ""),
    ("atrium_vk_icd_tier2_compute", "vk_tier2_compute", vk[("test", "tier2_compute")], ""),
    ("atrium_vk_icd_end_to_end", "vk_end_to_end", vk[("test", "end_to_end")], ""),
]

file_map = []
seen = set()
for _, bin_name, host_path, _ in suites:
    if bin_name not in seen:
        file_map.append((bin_name, host_path))
        seen.add(bin_name)
file_map.extend([
    ("libatrium_vk_icd.so", os.path.join(ROOT, f"atrium-vk-icd/target/{RUST_TARGET}/debug/libatrium_vk_icd.so")),
    ("atrium_icd.json", os.path.join(ROOT, "atrium-vk-icd/atrium_icd.json")),
    ("opifex-check", os.path.join(ROOT, f"portcullis/target/{RUST_TARGET}/debug/opifex-check")),
    ("opifex-fetch", os.path.join(ROOT, f"portcullis/target/{RUST_TARGET}/debug/opifex-fetch")),
    ("atrium-spv-compile", os.path.join(ROOT, f"atrium-spv-compile/target/{RUST_TARGET}/debug/atrium-spv-compile")),
])

try:
    with tempfile.TemporaryDirectory(prefix="vaahana-gate-") as td:
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in file_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                if not arcname.endswith(".json"):
                    subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                tf.add(dst, arcname=arcname)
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
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    if ARCH == "aarch64":
        vmm_cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
                   "--disk", RUN_RAW, "--disk", STAGE_TAR]
        poweroff_label = "PSCI SYSTEM_OFF clean poweroff"
    else:
        vmm_cmd = [VAAHANA, "x86-sys", "--firmware", UEFI, "--pci", "--mem", "4G", "--smp", "4",
                   "--disk", RUN_RAW, "--disk", f"{STAGE_TAR},ro", "--net"]
        poweroff_label = "ACPI S5 clean poweroff"

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        vk_dir = os.path.join(ROOT, "atrium-vk-icd")
        op_dir = os.path.join(ROOT, f"portcullis/target/{RUST_TARGET}/debug")
        spv_dir = os.path.join(ROOT, "atrium-spv-compile/target/debug")
        send_cmd(proc, reader, f"mkdir -p /root/tests {vk_dir} {op_dir} {spv_dir}", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /root/tests; echo stage_rc=$?", "STAGED", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, f"cp /root/tests/atrium_icd.json {vk_dir}/", "ICD", 30)
        send_cmd(proc, reader, f"cp /root/tests/opifex-check /root/tests/opifex-fetch {op_dir}/", "OP", 30)
        send_cmd(proc, reader, f"cp /root/tests/atrium-spv-compile {spv_dir}/", "SPV", 30)

        for idx, (suite_name, bin_name, _, extra_args) in enumerate(suites):
            out = send_cmd(proc, reader, f"cd /root/tests && LD_LIBRARY_PATH=/root/tests /root/tests/{bin_name} {extra_args}; echo EXIT_CODE=$?", f"S{idx}", 300)
            m_rc = re.search(r"EXIT_CODE=(\d+)", out)
            rc = int(m_rc.group(1)) if m_rc else -1
            m_res = re.findall(r"test result: [^\r\n]+", out)
            summary = m_res[-1] if m_res else "no test result"
            with open(os.path.join(EVIDENCE_DIR, f"{suite_name}.log"), "w") as sf:
                sf.write(out)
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
