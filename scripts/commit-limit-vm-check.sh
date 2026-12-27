#!/bin/sh
# What a jail's commit limit (rctl swapuse:deny, jaild's [resource_control] commit_percent)
# does and does not hold, asked of the kernel directly.
#
#   ARCH=amd64 sh scripts/commit-limit-vm-check.sh
#
# Needs a running guest with kern.racct.enable=1 (scripts/cloud-vm.sh up). No Atrium service
# is involved: the check makes a jail "climit" by hand, puts swapuse:deny on it and runs
# scripts/commit-limit/probe inside. The facts it pins are the ones to know before a machine
# turns commit_percent on (docs/spec/peregrinus.md §10.14):
#   - heap and shared memory objects are counted, and refused at the limit;
#   - a native Rust program aborts when refused (signal 6), unless it asks with try_reserve;
#   - fork needs the parent's private memory a second time; posix_spawn does not;
#   - pages of a file on a tmpfs are NOT counted. That check passes while the gap exists and
#     fails the day the kernel starts counting them, so the spec is corrected then.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin commit-limit 9
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
P="$ROOT/scripts/commit-limit/probe"
(cd "$P" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target "$TARGET" >/dev/null 2>&1) \
    || gate_abort "the probe did not build"
[ "$(got 'sysctl -n kern.racct.enable')" = 1 ] || gate_abort "kern.racct.enable is not 1 in the guest"

D=/var/tmp/climit
"$V" "jail -r climit 2>/dev/null; rctl -r jail:climit 2>/dev/null; umount $D/t 2>/dev/null; rm -rf $D; mkdir -p $D/t && cat > $D/probe && chmod 755 $D/probe" \
    < "$P/target/$TARGET/release/commit-probe"
# run.sh <limit MiB> <mode> <MiB> [path]: the probe in the jail under the limit; prints its
# output, the jail's counters while the probe holds its memory, and its exit code.
"$V" "cat > $D/run.sh" <<EOF
#!/bin/sh
L=\$1; shift
jail -r climit 2>/dev/null; rctl -r jail:climit 2>/dev/null
jail -c name=climit path=/ persist || exit 9
rctl -a jail:climit:swapuse:deny=\${L}M || exit 9
rm -f $D/in $D/out; mkfifo $D/in
(jexec climit $D/probe "\$@" < $D/in > $D/out 2>&1; echo "rc=\$?" >> $D/out) &
exec 3> $D/in
i=0; while [ \$i -lt 150 ] && ! grep -q '^held\|^rc=' $D/out; do sleep 0.2; i=\$((i+1)); done
echo "swapuse=\$(rctl -u jail:climit | sed -n 's/^swapuse=//p' | awk '{printf "%d", \$1/1048576}')"
trap '' PIPE   # a probe that was refused has gone, and nobody reads the fifo
echo go >&3 2>/dev/null; exec 3>&-; wait
grep -v '^heap: ' $D/out; grep '^heap: ' $D/out | tail -1
jail -r climit; rctl -r jail:climit
EOF
"$V" "chmod 755 $D/run.sh; mount -t tmpfs -o size=1g tmpfs $D/t"
run() { got "$D/run.sh $*"; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
val() { printf '%s\n' "$1" | sed -n "s/^$2//p" | tail -1; }

R=$(run 256 heap 64)
S=$(val "$R" 'swapuse=')
echo "    64 MiB of heap in use: the jail's swapuse reads ${S:-?} MiB"
check "memory under the limit is given, and counted while held" "1 1 1" \
    "$(has "$R" '^heap: 64 MiB$') $(has "$R" '^rc=0$') $([ "${S:-0}" -ge 64 ] && echo 1 || echo 0)"

R=$(run 256 heap 512)
H=$(val "$R" 'heap: ' | cut -d' ' -f1)
echo "    asked for 512 MiB under 256: got ${H:-0} MiB, then: $(printf '%s\n' "$R" | grep 'allocation' | head -1)"
check "a native program is refused before the limit and aborts (signal 6)" "1 1 1" \
    "$([ "${H:-999}" -lt 256 ] && echo 1 || echo 0) $(has "$R" 'memory allocation of .* failed') $(has "$R" '^rc=134$')"

R=$(run 256 try 512)
check "one that asks with try_reserve gets an error it can handle" "1 1" "$(has "$R" '^try: refused at [0-9]* MiB$') $(has "$R" '^rc=3$')"

R=$(run 256 shm 512)
check "a shared memory object is counted too" "1" "$(has "$R" '^shm: refused at setup: Cannot allocate memory')"

R=$(run 256 file 512 $D/t/f)
check "NOT counted: 512 MiB written to a file on a tmpfs under a 256 MiB limit" "1 1" \
    "$(has "$R" '^file: wrote 512 MiB$') $([ "$(val "$R" 'swapuse=')" -lt 256 ] && echo 1 || echo 0)"
"$V" "rm -f $D/t/f" >/dev/null 2>&1

R=$(run 256 fork 96)
echo "    holding 96 MiB of heap: swapuse $(val "$R" 'swapuse=') MiB; $(printf '%s\n' "$R" | grep '^fork:')"
check "fork needs the memory a second time: refused under 256 MiB" "1" "$(has "$R" '^fork: refused: Cannot allocate memory')"
R=$(run 512 fork 96)
check "and given under 512 MiB" "1" "$(has "$R" '^fork: ok$')"
R=$(run 256 spawn 96)
check "starting a program with posix_spawn does not need it twice" "1" "$(has "$R" '^spawn: ok')"

"$V" "umount $D/t; rm -rf $D" >/dev/null 2>&1
check "the jail, its rules and the tmpfs are gone" "0 0 0" \
    "$(got 'jls -h name | grep -c climit') $(got 'rctl | grep -c jail:climit') $(got "mount | grep -c $D")"
gate_end
