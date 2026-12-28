#!/bin/sh
# Host test of freebsd-base-pack.py: what it must stop at, and what it lets by.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin freebsd-base-pack 9
W="$(cd "$(mktemp -d)" && pwd -P)"; trap 'rm -rf "$W"' EXIT
P="$ROOT/scripts/freebsd-base-pack.py"
mkdir -p "$W/src" "$W/world/lib/x" "$W/world/tmp/t" "$W/kern/modules$W/src/sys/modules/zfs"
echo 'int k; /* BSD-2-Clause */' > "$W/src/k.c"
echo "k.o: $W/src/k.c" > "$W/kern/.depend.k.o"
lic() { # name, text of a source file the userland reads
    printf '%s\n' "$2" > "$W/src/x.c"; echo "x.o: $W/src/x.c" > "$W/world/lib/x/.depend.x.o"
    python3 -I "$P" licences --src "$W/src" --world "$W/world" --kernel "$W/kern" > "$W/out" 2>&1 && echo passes || echo stops
}
check "a GPL file stops it" stops "$(lic gpl ' * under the terms of the GNU General Public License')"
check "and it is named" 1 "$(grep -c 'x\.c' "$W/out")"
check "a CDDL file stops it" stops "$(lic cddl '/* CDDL HEADER START */')"
check "a file under GPL-2.0 or BSD goes through" passes "$(lic dual '/* SPDX-License-Identifier: GPL-2.0 OR BSD-2-Clause */')"
printf '/* CDDL HEADER START */\n' > "$W/src/z.c"
echo "z.o: $W/src/z.c" > "$W/kern/modules$W/src/sys/modules/zfs/.depend.z.o"
echo "t.o: $W/src/z.c" > "$W/world/tmp/t/.depend.t.o"
check "a module that is not shipped, and the build's own tools, are not looked at" passes "$(lic bsd '/* BSD-2-Clause */')"
rm "$W/world/lib/x/.depend.x.o"
check "a build with nothing to check stops it" stops "$(python3 -I "$P" licences --src "$W/src" --world "$W/world" --kernel "$W/kern" > /dev/null 2>&1 && echo passes || echo stops)"

mkdir -p "$W/root/bin" "$W/root/usr/include"
: > "$W/root/bin/sh"; : > "$W/root/usr/include/a.h"
printf '#mtree 2.0\n./bin type=dir uname=root gname=wheel mode=0755\n./bin/sh type=file uname=root gname=wheel mode=0555 flags=schg\n./usr/include/a.h type=file uname=root gname=wheel mode=0444\n' > "$W/root/METALOG"
list() { python3 -I "$P" list --root "$W/root" --out "$W/list" > "$W/out" 2>&1 && echo passes || echo stops; }
check "the list keeps owners and modes, drops file flags and headers" "passes 1 0 0" \
    "$(list) $(grep -c '^./bin/sh type=file uname=root gname=wheel mode=0555$' "$W/list") $(grep -c schg "$W/list") $(grep -c 'a\.h' "$W/list")"
: > "$W/root/bin/stray"
check "a file nobody recorded an owner for stops it" stops "$(list)"
rm "$W/root/bin/stray" "$W/root/bin/sh"
check "a recorded file that is not there stops it" stops "$(list)"
gate_end
