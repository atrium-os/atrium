#!/bin/bash
# sudo bash powerlog.sh > FILE   The CPU package's energy counters (RAPL; root only), four times a second, for the iGPU power test.
# It only reads, and writes nothing but its output. Ends by itself after HOURS (3), or with Ctrl-C.
set -u; P=/sys/class/powercap/intel-rapl:0; C=/sys/class/powercap/intel-rapl:0:0; H=${HOURS:-3}
[ -r $P/energy_uj ] && [ -r $C/energy_uj ] || { echo "run it with sudo" >&2; exit 1; }
[ "$(cat $P/name) $(cat $C/name)" = "package-0 core" ] || { echo "not the counters this was written for" >&2; exit 1; }
echo "# max $(cat $P/max_energy_range_uj) $(cat $C/max_energy_range_uj)"; echo "recording; leave this open" >&2
E=$((SECONDS + H * 3600)); while [ $SECONDS -lt $E ]; do read -r p < $P/energy_uj; read -r c < $C/energy_uj; echo "$EPOCHREALTIME $p $c"; sleep 0.25; done
