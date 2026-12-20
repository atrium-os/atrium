#!/bin/sh
# Self-test for scripts/lib/vaahana-env.sh and scripts/lib/vaahana_env.py.
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
ATRIUM_REAL="$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)"
. "$SCRIPT_DIR/gate.sh"
. "$SCRIPT_DIR/vaahana-env.sh"

gate_begin vaahana-env-selftest 9

TMP="$(mktemp -d "${TMPDIR:-/tmp}/vaahana-env-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/ws/atrium" "$TMP/ws/vaahana/target/release" "$TMP/ws/vaahana/guest/uefi"
printf '#!/bin/sh\nexit 0\n' > "$TMP/ws/vaahana/target/release/vaahana"
chmod +x "$TMP/ws/vaahana/target/release/vaahana"
printf 'x86\n' > "$TMP/ws/vaahana/guest/uefi/vaahana-uefi-x86.fd"
printf 'arm64\n' > "$TMP/ws/vaahana/guest/uefi/vaahana-uefi.fd"

# 1. Sibling checkout discovery (no symlinks, empty HOME, minimal PATH)
got_bin="$(env -i HOME="$TMP/emptyhome" PATH=/usr/bin:/bin ROOT="$TMP/ws/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_bin")"
check "sh resolves sibling vaahana binary" "$TMP/ws/vaahana/target/release/vaahana" "$got_bin"

# 2. Sibling checkout UEFI discovery
got_uefi="$(env -i HOME="$TMP/emptyhome" PATH=/usr/bin:/bin ROOT="$TMP/ws/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_uefi vaahana-uefi-x86.fd")"
check "sh resolves sibling vaahana UEFI" "$TMP/ws/vaahana/guest/uefi/vaahana-uefi-x86.fd" "$got_uefi"

# 3. Fallback filename list (preferred missing -> fallback found)
got_fb="$(env -i HOME="$TMP/emptyhome" PATH=/usr/bin:/bin ROOT="$TMP/ws/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_uefi vaahana-uefi-x86-tpm2.fd vaahana-uefi-x86.fd")"
check "sh resolves fallback UEFI filename" "$TMP/ws/vaahana/guest/uefi/vaahana-uefi-x86.fd" "$got_fb"

# 4. PATH install + prefix share/vaahana/uefi discovery (no source checkout)
mkdir -p "$TMP/prefix/bin" "$TMP/prefix/share/vaahana/uefi"
printf '#!/bin/sh\nexit 0\n' > "$TMP/prefix/bin/vaahana"
chmod +x "$TMP/prefix/bin/vaahana"
printf 'installed\n' > "$TMP/prefix/share/vaahana/uefi/vaahana-uefi-x86.fd"

got_path_bin="$(env -i HOME="$TMP/emptyhome" PATH="$TMP/prefix/bin:/usr/bin:/bin" ROOT="$TMP/no-sibling/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_bin")"
check "sh resolves vaahana from PATH" "$TMP/prefix/bin/vaahana" "$got_path_bin"

got_prefix_uefi="$(env -i HOME="$TMP/emptyhome" PATH="$TMP/prefix/bin:/usr/bin:/bin" ROOT="$TMP/no-sibling/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_uefi vaahana-uefi-x86.fd")"
check "sh resolves UEFI from prefix share dir" "$TMP/prefix/share/vaahana/uefi/vaahana-uefi-x86.fd" "$got_prefix_uefi"

# 5. XDG_DATA_HOME UEFI discovery
mkdir -p "$TMP/xdg/vaahana/uefi"
printf 'xdg\n' > "$TMP/xdg/vaahana/uefi/vaahana-uefi-x86-tpm2-sb.fd"
got_xdg="$(env -i HOME="$TMP/emptyhome" XDG_DATA_HOME="$TMP/xdg" PATH=/usr/bin:/bin ROOT="$TMP/no-sibling/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_uefi vaahana-uefi-x86-tpm2-sb.fd")"
check "sh resolves UEFI from XDG_DATA_HOME" "$TMP/xdg/vaahana/uefi/vaahana-uefi-x86-tpm2-sb.fd" "$got_xdg"

# 6. Explicit VAAHANA_HOME override beats PATH
got_home_bin="$(env -i HOME="$TMP/emptyhome" VAAHANA_HOME="$TMP/ws/vaahana" PATH="$TMP/prefix/bin:/usr/bin:/bin" ROOT="$TMP/no-sibling/atrium" sh -eu -c ". '$SCRIPT_DIR/vaahana-env.sh'; vaahana_resolve_bin")"
check "sh VAAHANA_HOME beats PATH" "$TMP/ws/vaahana/target/release/vaahana" "$got_home_bin"

# 7. Real host check: resolves /home/user/vaahana (or installed vaahana) without symlinks
got_real="$(ROOT="$ATRIUM_REAL" vaahana_resolve_bin)"
if [ -x "$got_real" ]; then
    ok "real checkout vaahana binary is executable ($got_real)"
else
    bad "real checkout vaahana binary missing or not executable ($got_real)"
fi

# 8. Python helper parity
if env -i HOME="$TMP/emptyhome" XDG_DATA_HOME="$TMP/xdg" PATH=/usr/bin:/bin \
    python3 -I - "$SCRIPT_DIR" "$TMP" <<'PY'
import sys
from pathlib import Path

lib_dir, tmp = sys.argv[1], Path(sys.argv[2])
sys.path.insert(0, lib_dir)
from vaahana_env import resolve_vaahana_bin, resolve_vaahana_uefi

b = resolve_vaahana_bin(tmp / "ws/atrium")
assert b == tmp / "ws/vaahana/target/release/vaahana", b
u = resolve_vaahana_uefi("vaahana-uefi-x86.fd", atrium_root=tmp / "ws/atrium", vaahana_bin=b)
assert u == tmp / "ws/vaahana/guest/uefi/vaahana-uefi-x86.fd", u
sb = resolve_vaahana_uefi("vaahana-uefi-x86-tpm2-sb.fd", atrium_root=tmp / "no-sibling/atrium")
assert sb == tmp / "xdg/vaahana/uefi/vaahana-uefi-x86-tpm2-sb.fd", sb
PY
then
    ok "vaahana_env.py resolves sibling, PATH, prefix, and XDG"
else
    bad "vaahana_env.py resolution check failed"
fi

gate_end
