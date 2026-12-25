#!/bin/sh
# igpu-radv-timings.sh: the RADV half of the iGPU's paired timings. Runs
# rdna4_perf_parity_bench on the host's RADV against the Ryzen iGPU (PCI id
# 1002:13c0) RUNS times and keeps each log. The iGPU must be on amdgpu (the
# rebind is the person's, with sudo); the R9700 is not touched.
#   RUNS=3 OUT=docs/igpu-runs/radv-<stamp> sh scripts/igpu-radv-timings.sh
set -eu
RUNS=${RUNS:-3}
OUT=${OUT:-docs/igpu-runs/radv-$(date -u +%Y%m%dT%H%M%SZ)}
D=0000:7c:00.0
P=/sys/bus/pci/devices/$D
[ "$(cat $P/vendor):$(cat $P/device)" = "0x1002:0x13c0" ] || { echo "no iGPU at $D"; exit 1; }
drv=$(basename "$(readlink $P/driver)")
[ "$drv" = amdgpu ] || { echo "iGPU is on $drv, not amdgpu"; exit 1; }
B=atrium-vk-icd/target/release/examples/rdna4_perf_parity_bench
(cd atrium-vk-icd && cargo build -q --release --example rdna4_perf_parity_bench && git checkout -q Cargo.lock)
mkdir -p "$OUT"
# The gfx clock amdgpu picked, every half second, so a clock difference is
# not read as a driver or compiler one (pp_dpm_sclk marks the current level).
card=$(ls -d $P/drm/card* 2>/dev/null | head -1)
[ -n "$card" ] || { echo "no drm card for $D"; exit 1; }
cat $P/power_dpm_force_performance_level > "$OUT/clk.txt" 2>&1 || true
(while :; do echo "$(date +%T) $(grep '\*' $P/pp_dpm_sclk | tr -s ' ') busy $(cat $P/gpu_busy_percent 2>/dev/null)%"; sleep 0.5; done) >> "$OUT/clk.txt" 2>&1 &
SP=$!
trap 'kill $SP 2>/dev/null' EXIT
vulkaninfo --summary 2>/dev/null | grep -E 'deviceName|driverInfo' > "$OUT/vulkaninfo.txt" || true
for i in $(seq 0 "$RUNS"); do	# run 0 is the warm-up, kept but not counted
	echo "run $i started $(date +%T)" > "$OUT/radv-run$i.txt"
	BENCH_DEVICE_ID=0x13c0 timeout 900 "$B" --run-id "$i" --skip-rt >> "$OUT/radv-run$i.txt" 2>&1 \
	    || echo "run $i exited $?" >> "$OUT/radv-run$i.txt"
	echo "run $i ended $(date +%T)" >> "$OUT/radv-run$i.txt"
	grep -E '^W[0-9]+_[A-Z_0-9]+ ' "$OUT/radv-run$i.txt" | cut -c1-120
done
echo "gfx clock levels seen:"; awk '{print $3}' "$OUT/clk.txt" | sort | uniq -c
echo "logs in $OUT"
