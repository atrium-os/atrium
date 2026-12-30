#!/bin/bash
# crashcheck.sh DIR: after the restart. The last trail line and the last heartbeat on disk, in host time; and whether the dump is readable
# (its own time of the crash is in the dmesg file beside it; sudo is needed if /var/crash/<stamp> is not readable).
D=$1; echo "last trail lines:"; grep -a '^@t' $D/trail.log | tail -2; echo "raw tail:"; tail -c 80 $D/trail.log | cat -v; echo "last heartbeat: $(tail -1 $D/host.log)"
grep -a '^@t' $D/trail.log | awk '{ if (NR > 1 && $2 != p + 1) g++; p = $2 } END { print NR " lines, gaps: " g + 0 }'
ls -la /var/crash/20*/ 2>&1 | tail -6; for f in /var/crash/20*/dmesg.*; do [ -e "$f" ] && { echo "$f"; grep -m3 -n -E 'sysrq|Kernel panic' "$f"; }; done
