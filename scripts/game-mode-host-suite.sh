#!/bin/sh
# game-mode-host-suite.sh: Wave 7 Track 4 unified host test, syntax, licence,
# and AGENTS.md static audit suite for all Game Mode crates and VM scripts.
#
# Usage:
#   sh scripts/game-mode-host-suite.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

TMP_WORK="$(mktemp -d /tmp/game-mode-host-suite.XXXXXX)"
cleanup() {
    rm -rf "$TMP_WORK"
}
trap cleanup EXIT INT TERM

# Expected checks:
#   1  minimum VM script count guard (>= 17 scripts)
#   N  sh -n per discovered scripts/game-mode-*-vm-check.sh (>= 17)
#   2  sh -n for scripts/moderamen-service.sh and scripts/lyra-service.sh
#   21 host cargo test --offline runs (including jaild-policy, portcullisd --lib, tessera-tools, atrium-gpu-app)
#   2  standalone rustc --edition 2021 --test runs (frescod game_mode + frame_stats)
#   1  licence-audit.py --offline across all 21 Game Mode crate lockfiles
#   1  static AGENTS.md SAFETY: / wire unwrap audit across Game Mode Rust files
#   1  static manifest & exclusive moderamen-wm mount audit across all 7 Game Mode manifests
#   1  static commissioning-consistency audit (moderamen-service.sh, lyra-service.sh, RUNBOOK.md)
VM_SCRIPTS=""
VM_COUNT=0
for s in "$ROOT"/scripts/game-mode-*-vm-check.sh; do
    [ -e "$s" ] || continue
    VM_SCRIPTS="$VM_SCRIPTS $s"
    VM_COUNT=$((VM_COUNT + 1))
done

MIN_VM_SCRIPTS=17
EXPECTED_VM_CHECKS="$VM_COUNT"
if [ "$EXPECTED_VM_CHECKS" -lt "$MIN_VM_SCRIPTS" ]; then
    EXPECTED_VM_CHECKS="$MIN_VM_SCRIPTS"
fi

gate_begin game-mode-host-suite $((1 + EXPECTED_VM_CHECKS + 2 + 21 + 2 + 1 + 1 + 1 + 1))

printf '==> Checking VM gate script syntax (%d discovered, min %d)\n' "$VM_COUNT" "$MIN_VM_SCRIPTS"
if [ "$VM_COUNT" -ge "$MIN_VM_SCRIPTS" ]; then
    ok "vm-scripts count $VM_COUNT >= $MIN_VM_SCRIPTS"
else
    bad "vm-scripts count $VM_COUNT < $MIN_VM_SCRIPTS"
fi

for s in $VM_SCRIPTS; do
    base="$(basename "$s")"
    if sh -n "$s"; then
        ok "sh -n $base"
    else
        bad "sh -n $base"
    fi
done

printf '==> Checking commissioning helper script syntax\n'
for s in "$ROOT/scripts/moderamen-service.sh" "$ROOT/scripts/lyra-service.sh"; do
    base="$(basename "$s")"
    if sh -n "$s"; then
        ok "sh -n $base"
    else
        bad "sh -n $base"
    fi
done

run_cargo_test() {
    label="$1"
    dir="$2"
    shift 2
    log="$TMP_WORK/$(printf '%s' "$label" | tr '/ ' '__').log"
    if python3 - "$ROOT/$dir" "$log" "$@" <<'PY'
import os, subprocess, sys
cwd, log_path, *args = sys.argv[1:]
env = os.environ.copy()
env["TMPDIR"] = "/tmp"
try:
    with open(log_path, "wb") as lf:
        p = subprocess.run(
            ["cargo", "test", "--offline", *args],
            cwd=cwd,
            env=env,
            stdout=lf,
            stderr=subprocess.STDOUT,
            timeout=180,
        )
    sys.exit(p.returncode)
except subprocess.TimeoutExpired:
    with open(log_path, "ab") as lf:
        lf.write(b"\nTIMEOUT after 180s running cargo test\n")
    sys.exit(124)
PY
    then
        summary="$(grep -E 'test result:' "$log" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i == "passed;") p += $(i-1)
                    if ($i == "failed;") f += $(i-1)
                    if ($i == "ignored;") ign += $(i-1)
                }
            }
            END { printf "%d passed, %d failed, %d ignored", p+0, f+0, ign+0 }
        ')"
        ok "cargo test $label ($summary)"
    else
        bad "cargo test $label"
        tail -n 30 "$log" >&2
    fi
}

run_standalone_rustc_test() {
    label="$1"
    src="$2"
    bin="$TMP_WORK/$(printf '%s' "$label" | tr '/ ' '__')"
    log="$bin.log"
    if rustc --edition 2021 --test "$ROOT/$src" -o "$bin" >"$log" 2>&1 && "$bin" >>"$log" 2>&1; then
        summary="$(grep -E 'test result:' "$log" | tail -n 1 | sed 's/^test result: ok\. //')"
        ok "rustc --test $label ($summary)"
    else
        bad "rustc --test $label"
        tail -n 30 "$log" >&2
    fi
}

printf '==> Running host cargo test --offline across Game Mode crates\n'
run_cargo_test "moderamen" "moderamen"
run_cargo_test "atrium-inspect" "atrium-inspect"
run_cargo_test "atrium-gpu-amd/rs-host-tests" "atrium-gpu-amd/rs-host-tests"
run_cargo_test "atrium-gpu-rs(--lib --bin game_mode_contention)" "atrium-gpu-rs" --lib --bin game_mode_contention
run_cargo_test "memfed" "memfed"
run_cargo_test "memoryd" "memoryd"
run_cargo_test "praeco" "praeco"
# choragus/tests/e2e.rs requires FreeBSD/Linux anonymous shared memory (Ring::create_anon);
# live FreeBSD 16 choragusd E2E is gated in scripts/game-mode-av-shm-vm-check.sh.
if [ "$(uname -s)" = "Darwin" ]; then
    run_cargo_test "choragus(--lib)" "choragus" --lib
else
    run_cargo_test "choragus" "choragus"
fi
run_cargo_test "forum-wm" "forum-wm"
run_cargo_test "forum-bar" "forum-bar"
run_cargo_test "forum-shelf" "forum-shelf"
run_cargo_test "curia" "curia"
run_cargo_test "portcullis(-p jaild -p jaild-policy -p opifex -p portcullis-toml)" "portcullis" -p jaild -p jaild-policy -p opifex -p portcullis-toml
run_cargo_test "portcullis(-p portcullisd --lib)" "portcullis" -p portcullisd --lib
run_cargo_test "mail/atrium-mail" "mail/atrium-mail"
run_cargo_test "atrium-liveupd" "atrium-liveupd"
run_cargo_test "atrium-tessera/rs(-p tessera-tools)" "atrium-tessera/rs" -p tessera-tools
run_cargo_test "peregrinus/peregrinus-bridge" "peregrinus/peregrinus-bridge"
run_cargo_test "fresco-protocol" "fresco-protocol"
run_cargo_test "fresco-client" "fresco-client"
run_cargo_test "atrium-gpu-app" "atrium-gpu-app"

printf '==> Running standalone rustc --test checks\n'
run_standalone_rustc_test "frescod/src/game_mode.rs" "frescod/src/game_mode.rs"
run_standalone_rustc_test "frescod/src/frame_stats.rs" "frescod/src/frame_stats.rs"

printf '==> Running offline licence-audit across Game Mode crates\n'
LICENCE_LOG="$TMP_WORK/licence-audit.log"
if python3 "$ROOT/scripts/licence-audit.py" --offline \
    moderamen atrium-inspect atrium-gpu-amd/rs-host-tests atrium-gpu-rs \
    atrium-gpu-app memfed memoryd praeco choragus forum-wm forum-bar forum-shelf \
    curia portcullis mail/atrium-mail atrium-liveupd atrium-tessera/rs \
    peregrinus/peregrinus-bridge fresco-protocol fresco-client frescod >"$LICENCE_LOG" 2>&1; then
    LICENCE_LINE="$(cat "$LICENCE_LOG" | tr '\n' ' ' | sed 's/ *$//')"
    ok "licence-audit ($LICENCE_LINE)"
else
    bad "licence-audit"
    cat "$LICENCE_LOG" >&2
fi

printf '==> Running static AGENTS.md SAFETY/wire-unwrap audit\n'
AUDIT_LOG="$TMP_WORK/static-audit.log"
if python3 - "$ROOT" >"$AUDIT_LOG" 2>&1 <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
targets = [
    "moderamen/src",
    "atrium-inspect/src",
    "memfed/src",
    "curia/src/game_mode.rs",
    "forum-wm/src/game_mode.rs",
    "forum-wm/src/config.rs",
    "portcullis/opifex/src/moderamen.rs",
    "portcullis/jaild/src/rctl.rs",
    "portcullis/jaild/src/pf.rs",
    "portcullis/portcullis-toml/src",
    "atrium-liveupd/src/game_mode.rs",
    "atrium-gpu-amd/rs-host-tests/src",
    "frescod/src/game_mode.rs",
    "frescod/src/frame_stats.rs",
    "atrium-gpu-app/src/session/graphics.rs",
    "atrium-gpu-rs/src/bin/game_mode_contention.rs",
    "praeco/src",
    "choragus/src/gamemode.rs",
    "atrium-tessera/rs/tessera-tools/src/game_mode.rs",
    "peregrinus/peregrinus-bridge/src",
]

safety_only_targets = [
    "choragus/src",
    "forum-wm/src/main.rs",
]

missing_safety = []
wire_unwraps = []
checked_files = 0

def scan_file(f, check_unwraps):
    global checked_files
    checked_files += 1
    rel = f.relative_to(root)
    lines = f.read_text(errors="replace").splitlines()
    test_line = len(lines) + 1
    for i, l in enumerate(lines, 1):
        if l.strip() == "#[cfg(test)]":
            test_line = i
            break
    is_test_module = f.name == "tests.rs"
    for i, l in enumerate(lines[: test_line - 1], 1):
        code = l.split("//")[0]
        if re.search(r"\bunsafe\s*\{", code) or re.search(r"\bunsafe\s+fn\b", code):
            win = "\n".join(lines[max(0, i - 7) : i])
            if "SAFETY:" not in win:
                missing_safety.append(f"{rel}:{i}: {l.strip()}")
        if check_unwraps and not is_test_module and re.search(r"\.(unwrap|expect)\s*\(", code):
            # Exclude Mutex::lock().unwrap(), Praeco's checked slice, and static section helpers.
            if (
                ".lock().unwrap()" in code
                or 'expect("in notification section")' in code
                or 'expect("in app section")' in code
                or 'expect("listed")' in code
                or (f.name == "lib.rs" and f.parent.parent.name == "praeco")
            ):
                continue
            wire_unwraps.append(f"{rel}:{i}: {l.strip()}")

seen = set()
for t in targets:
    p = root / t
    files = [p] if p.is_file() else sorted(p.rglob("*.rs"))
    for f in files:
        if f not in seen:
            seen.add(f)
            scan_file(f, True)

for t in safety_only_targets:
    p = root / t
    files = [p] if p.is_file() else sorted(p.rglob("*.rs"))
    for f in files:
        if f not in seen:
            seen.add(f)
            scan_file(f, False)

print(f"checked_files={checked_files} missing_safety={len(missing_safety)} wire_unwraps={len(wire_unwraps)}")
for item in missing_safety:
    print(f"MISSING_SAFETY: {item}")
for item in wire_unwraps:
    print(f"WIRE_UNWRAP: {item}")
if missing_safety or wire_unwraps:
    sys.exit(1)
PY
then
    AUDIT_LINE="$(head -n 1 "$AUDIT_LOG")"
    ok "static SAFETY/wire-unwrap audit ($AUDIT_LINE)"
else
    bad "static SAFETY/wire-unwrap audit"
    cat "$AUDIT_LOG" >&2
fi

printf '==> Running static manifest & moderamen-wm exclusivity audit\n'
MANIFEST_LOG="$TMP_WORK/manifest-audit.log"
if python3 - "$ROOT" >"$MANIFEST_LOG" 2>&1 <<'PY'
import os
import pathlib
import sys
import tomllib

root = pathlib.Path(sys.argv[1])
errors = []

def load_toml(rel):
    p = root / rel
    if not p.is_file():
        errors.append(f"missing manifest: {rel}")
        return {}
    return tomllib.loads(p.read_text(encoding="utf-8"))

def has_mount(data, source, kind):
    return any(m.get("source") == source and m.get("kind") == kind for m in data.get("mounts", []))

def has_socket(data, path, owner, group, mode):
    return any(
        s.get("path") == path
        and s.get("owner") == owner
        and s.get("group") == group
        and s.get("mode") == mode
        for s in data.get("sockets", [])
    )

# 1. moderamend
m_mod = load_toml("moderamen/etc/services.d/60-atrium-moderamend.toml")
if m_mod.get("devfs_ruleset") != 34:
    errors.append("60-atrium-moderamend.toml: devfs_ruleset != 34")
if m_mod.get("exec", {}).get("uid") != 65059 or m_mod.get("exec", {}).get("gid") != 65059:
    errors.append("60-atrium-moderamend.toml: exec uid/gid != 65059")
for src, kind in [
    ("/var/run/atrium/moderamen-wm", "rw_nullfs"),
    ("/var/run/atrium/moderamen-status", "rw_nullfs"),
    ("/atrium/sockets/audio-gamemode", "rw_nullfs"),
    ("/var/run/atrium/fresco-gamemode", "rw_nullfs"),
    ("/var/run/atrium/memfed", "rw_nullfs"),
    ("/var/db/atrium", "ro_nullfs"),
    ("/var/run/atrium/app-registry", "ro_nullfs"),
]:
    if not has_mount(m_mod, src, kind):
        errors.append(f"60-atrium-moderamend.toml: missing {kind} mount {src}")
for spath in [
    "/var/run/atrium/moderamen-wm/moderamend-wm.sock",
    "/var/run/atrium/moderamen-status/moderamend-status.sock",
]:
    if not has_socket(m_mod, spath, 65059, 65059, "0666"):
        errors.append(f"60-atrium-moderamend.toml: missing socket {spath}")

# 2. choragusd
m_chor = load_toml("choragus/etc/services.d/36-atrium-choragusd.toml")
if not has_socket(m_chor, "/atrium/sockets/audio-gamemode/audio-gamemode.sock", 65017, 65017, "0666"):
    errors.append("36-atrium-choragusd.toml: missing audio-gamemode.sock pre-bind")
argv = m_chor.get("exec", {}).get("argv", [])
if not any(i + 1 < len(argv) and argv[i] == "--moderamen-uid" and argv[i + 1] == "65059" for i in range(len(argv))):
    errors.append("36-atrium-choragusd.toml: missing --moderamen-uid 65059 in argv")

# 3. frescod
m_fresco = load_toml("frescod/etc/services.d/40-atrium-frescod.toml")
for src in ["/var/run/atrium/fresco-gamemode", "/var/run/atrium/fresco-stats"]:
    if not has_mount(m_fresco, src, "rw_nullfs"):
        errors.append(f"40-atrium-frescod.toml: missing rw_nullfs mount {src}")
if not has_socket(m_fresco, "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock", 65010, 65010, "0666"):
    errors.append("40-atrium-frescod.toml: missing fresco-gamemode.sock pre-bind")

# 4. memoryd
m_memd = load_toml("memoryd/etc/services.d/50-atrium-memoryd.toml")
if not has_mount(m_memd, "/var/run/atrium/moderamen-status", "ro_nullfs"):
    errors.append("50-atrium-memoryd.toml: missing ro_nullfs mount /var/run/atrium/moderamen-status")

# 5. memfed
m_memf = load_toml("memfed/etc/services.d/51-atrium-memfed.toml")
if not has_mount(m_memf, "/var/run/atrium/memfed", "rw_nullfs"):
    errors.append("51-atrium-memfed.toml: missing rw_nullfs mount /var/run/atrium/memfed")
if not has_socket(m_memf, "/var/run/atrium/memfed/memfed-ctl.sock", 50091, 50091, "0666"):
    errors.append("51-atrium-memfed.toml: missing memfed-ctl.sock pre-bind (50091:50091 0666)")

# 6. forum-wm
m_wm = load_toml("portcullis/ostiarius/etc/session.d/org.atrium.forum-wm.toml")
for src in ["/var/run/atrium/moderamen-wm", "/var/run/atrium/fresco-stats", "/var/db/atrium"]:
    if not has_mount(m_wm, src, "ro_nullfs"):
        errors.append(f"org.atrium.forum-wm.toml: missing ro_nullfs mount {src}")

# 7. forum-bar
m_bar = load_toml("portcullis/ostiarius/etc/session.d/org.atrium.forum-bar.toml")
if not has_mount(m_bar, "/var/run/atrium/moderamen-status", "ro_nullfs"):
    errors.append("org.atrium.forum-bar.toml: missing ro_nullfs mount /var/run/atrium/moderamen-status")

# Exclusivity: across every service/session manifest in the repo, only
# 60-atrium-moderamend.toml (owner rw) and org.atrium.forum-wm.toml (client ro)
# may mount moderamen-wm.
all_manifests = []
skip_dirs = {".git", "freebsd-src", "scratch", "sysroot", "target", "vendor", "third_party"}
for dp, dn, fn in os.walk(root):
    dn[:] = [d for d in dn if d not in skip_dirs]
    p = pathlib.Path(dp)
    if p.name in ("services.d", "session.d") and p.parent.name == "etc":
        for name in sorted(fn):
            if name.endswith(".toml"):
                all_manifests.append(p / name)
all_manifests.sort()
wm_mounters = []
for mf in all_manifests:
    rel = mf.relative_to(root).as_posix()
    d = tomllib.loads(mf.read_text(encoding="utf-8"))
    for m in d.get("mounts", []):
        if "moderamen-wm" in m.get("source", "") or "moderamen-wm" in m.get("dest", ""):
            wm_mounters.append((rel, m.get("kind")))
expected_mounters = {
    ("moderamen/etc/services.d/60-atrium-moderamend.toml", "rw_nullfs"),
    ("portcullis/ostiarius/etc/session.d/org.atrium.forum-wm.toml", "ro_nullfs"),
}
if set(wm_mounters) != expected_mounters or len(wm_mounters) != 2:
    errors.append(f"moderamen-wm exclusivity violation: found {wm_mounters}")

# etc/jaild.policy.toml
pol = load_toml("etc/jaild.policy.toml")
ms = pol.get("mount_sources", {})
for rp in ["/var/run/atrium/fresco-stats", "/var/run/atrium/moderamen-status"]:
    if rp not in ms.get("ro_paths", []):
        errors.append(f"etc/jaild.policy.toml: missing {rp} in mount_sources.ro_paths")
for wp in [
    "/var/run/atrium/fresco-stats",
    "/var/run/atrium/moderamen-wm",
    "/var/run/atrium/moderamen-status",
    "/var/run/atrium/fresco-gamemode",
]:
    if wp not in ms.get("rw_paths", []):
        errors.append(f"etc/jaild.policy.toml: missing {wp} in mount_sources.rw_paths")
if 34 not in pol.get("devfs_rulesets", {}).get("allowed_ids", []):
    errors.append("etc/jaild.policy.toml: missing devfs_ruleset 34")

print(f"checked_manifests=7 scanned_manifests={len(all_manifests)} moderamen_wm_mounters={len(wm_mounters)} errors={len(errors)}")
for e in errors:
    print(f"MANIFEST_ERROR: {e}")
if errors:
    sys.exit(1)
PY
then
    MANIFEST_LINE="$(head -n 1 "$MANIFEST_LOG")"
    ok "manifest & moderamen-wm exclusivity audit ($MANIFEST_LINE)"
else
    bad "manifest & moderamen-wm exclusivity audit"
    cat "$MANIFEST_LOG" >&2
fi

printf '==> Running static commissioning-consistency audit\n'
COMM_LOG="$TMP_WORK/commissioning-audit.log"
if python3 - "$ROOT" >"$COMM_LOG" 2>&1 <<'PY'
import pathlib
import re
import sys
import tomllib

root = pathlib.Path(sys.argv[1])
errors = []

def read_req(rel):
    p = root / rel
    if not p.is_file():
        errors.append(f"missing file: {rel}")
        return ""
    return p.read_text(encoding="utf-8")

manifest_text = read_req("moderamen/etc/services.d/60-atrium-moderamend.toml")
mod_svc = read_req("scripts/moderamen-service.sh")
lyra_svc = read_req("scripts/lyra-service.sh")
runbook = read_req("RUNBOOK.md")

if manifest_text and mod_svc:
    m_mod = tomllib.loads(manifest_text)
    dests = [m.get("dest", "") for m in m_mod.get("mounts", []) if m.get("dest")]
    for dest in dests:
        if (
            f'"$R/{dest}"' not in mod_svc
            and not re.search(rf"(?<![A-Za-z0-9_/-]){re.escape(dest)}(?![A-Za-z0-9_/-])", mod_svc)
        ):
            errors.append(f"scripts/moderamen-service.sh missing mountpoint dest from 60-atrium-moderamend.toml: {dest}")
    if "var/run/atrium/app-registry" not in mod_svc:
        errors.append("scripts/moderamen-service.sh missing var/run/atrium/app-registry mountpoint setup")
    if "_moderamen" not in mod_svc:
        errors.append("scripts/moderamen-service.sh missing _moderamen account")
    if not re.search(r"id\s+-u\s+_moderamen.*65059", mod_svc):
        errors.append("scripts/moderamen-service.sh missing fail-closed `id -u _moderamen` == 65059 check")
    if not re.search(r"id\s+-g\s+_moderamen.*65059", mod_svc):
        errors.append("scripts/moderamen-service.sh missing fail-closed `id -g _moderamen` == 65059 check")
    mount_count = len(dests)
else:
    mount_count = 0

if lyra_svc:
    if not re.search(r"for d in .*\baudio-gamemode\b", lyra_svc):
        errors.append("scripts/lyra-service.sh missing audio-gamemode in socket dir loop")
    if "atrium/sockets/audio-gamemode" not in lyra_svc:
        errors.append("scripts/lyra-service.sh missing choragusd jail mountpoint atrium/sockets/audio-gamemode")

for ref in [
    "scripts/moderamen-service.sh",
    "scripts/lyra-service.sh",
    "scripts/game-mode-commission-vm-check.sh",
    "scripts/game-mode-jailed-boot-vm-check.sh",
    "scripts/game-mode-downstream-restart-vm-check.sh",
    "scripts/game-mode-adversarial-vm-check.sh",
    "scripts/game-mode-jailed-boot-amd64-vm-check.sh",
    "scripts/game-mode-frescod-live-vm-check.sh",
    "scripts/game-mode-desktop-e2e-vm-check.sh",
    "scripts/game-mode-two-games-stress-vm-check.sh",
]:
    if ref not in runbook:
        errors.append(f"RUNBOOK.md missing reference to {ref}")

print(f"checked_mounts={mount_count} errors={len(errors)}")
for e in errors:
    print(f"COMM_ERROR: {e}")
if errors:
    sys.exit(1)
PY
then
    COMM_LINE="$(head -n 1 "$COMM_LOG")"
    ok "commissioning-consistency audit ($COMM_LINE)"
else
    bad "commissioning-consistency audit"
    cat "$COMM_LOG" >&2
fi

gate_end
