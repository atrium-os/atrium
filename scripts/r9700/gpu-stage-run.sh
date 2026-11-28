#!/bin/sh
# gpu-stage-run.sh: one silicon bring-up run of atrium_gpu_amd_pci on the
# R9700 box, done in a single ssh call (docs/spec/r9700-bare-metal.md).
#
#   gpu-stage-run.sh --identify              print the guest PCI function and BARs
#   gpu-stage-run.sh <sha256> <stage>...     stages: 3 4a 4b 4c 4d 4e 5a 5b 5c1
#   gpu-stage-run.sh <sha256>,<gpu sha256>,<test sha256> 5c2
#   gpu-stage-run.sh <sha256>,<gpu sha256>,<test sha256> render
#   gpu-stage-run.sh <sha256>,<gpu sha256>,<test sha256>,<suite sha256>,<iso sha256> 5f
#   FUZZ_SHA=<sha256> gpu-stage-run.sh <sha256>,<gpu sha256>,<test sha256> fz:<seconds>:<seed>
#   FRESCO_SHA=<sha256> gpu-stage-run.sh <sha256>,<gpu sha256>,<test sha256> fc
#   gpu-stage-run.sh <pci sha256>,<gpu sha256>,<installed frescod sha256> fc-only
# fc-only runs the eight Fresco reference scenes with the installed kernel
# cache and zero pixel tolerance. It runs alone and uses no si-client tests.
#
# The kmod must already be at /root/kmod/atrium_gpu_amd_pci.ko. Stage 5c2
# (the client node on silicon) also needs the gpu module at
# /root/kmod/atrium_gpu_amd.ko and the userspace test at /root/si-client-test
# (tests/si_client_test.c), each checked against its sha256: it loads both
# modules, attaches, runs the test once against /dev/atrium-gpu0, then
# detaches and unloads both. Stage 5f is 5c2 plus the two acceptance suites
# on queue fds, /root/atrium-gpu-test (tests/atrium_gpu_test.c) and
# /root/test-gpu-isolation (tests/test_gpu_isolation.c), each run once after
# si-client-test and checked against its sha256. The script
# checks its sha256, probes before, clears the kernel message buffer, sets
# the kenvs for the stages, loads the module and hands it the GPU (attach
# ends in ENXIO after the mode 1 reset, as designed; with stage 5a it stays
# attached for 60 s with telemetry watched, then detaches), saves the kernel log,
# gives the GPU back to vgapci, unsets the kenvs, unloads, probes after, and
# takes one temperature reading 30 s later. Stage fz is 5c2 plus the §10.5
# fuzz gate after si-client-test: /root/si-fuzz (tests/si_fuzz.c, checked
# against FUZZ_SHA) in mode "all" for <seconds> with <seed>, then
# si-client-test once more as the health check. Stage fc is 5c2 plus the
# Fresco renderer check instead of the first si-client-test: /root/frescod (checked against
# FRESCO_SHA) with FRESCOD_GPU_CHECK, which draws the same scenes with the
# gpu and the compute renderer and compares the screens (§4.6); PNGs of
# any scene that differs go to /root/runs/<stamp>-fc-*.png. Then
# si-client-test as the health check. The kernel's messages over
# the whole run are in /root/runs/<stamp>.kern (the buffer wraps). The whole report is printed and
# kept in /root/runs/. It never sets keep_state, gfx_cg or mode1_reset.
#
# This loads a kernel module and writes the GPU: only run it with the
# owner's explicit go for that run.
set -u

KO=/root/kmod/atrium_gpu_amd_pci.ko
GPU_KO=/root/kmod/atrium_gpu_amd.ko
TEST=/root/si-client-test
SUITE=/root/atrium-gpu-test
ISO=/root/test-gpu-isolation
PROBE=/root/atrium-gpu-probe
FUZZ=/root/si-fuzz
FRESCOD=/root/frescod
KNOBS="psp_bootload psp_ipfw smu_init gc_up_ok gmc ih gfx mes dispatch attach mes_mscratch vm_test uq_test client"

if [ "$#" -lt 2 ] && [ "${1:-}" != --identify ]; then
	echo "usage: $0 --identify | <sha256> <stage>..." >&2
	exit 2
fi
# The guest assigns its own PCI addresses and vgapci units. The audio
# function and any emulated boot display must stay outside the stage run.
devices=$(pciconf -l) || exit 1
gpu=$(printf '%s\n' "$devices" | awk '
	$1 ~ /^[[:alnum:]_]+@pci[0-9]+:[0-9]+:[0-9]+:[0-9]+:$/ {
		vendor = device = display = 0
		for (i = 2; i <= NF; i++) {
			if ($i == "vendor=0x1002") vendor = 1
			if ($i == "device=0x7551") device = 1
			if ($i ~ /^class=0x03[0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F]$/) display = 1
		}
		if (vendor && device && display) { found = $1; count++ }
	}
	END {
		if (count != 1) exit 1
		sub(/:$/, "", found)
		print found
	}') || { echo "Expected one 1002:7551 display function in pciconf -l" >&2; exit 1; }
GPU_SEL=${gpu#*@}
GPU_DEV=${gpu%@*}
if [ "${1:-}" = --identify ]; then
	[ "$#" -eq 1 ] || exit 2
	echo "$GPU_DEV at $GPU_SEL"
	exec pciconf -lb "$GPU_SEL"
fi
case "$GPU_DEV" in
vgapci[0-9]*) ;;
*) echo "REFUSED: $GPU_SEL has driver $GPU_DEV, expected vgapci" >&2; exit 1 ;;
esac
shas=$1; shift
want=${shas%%,*}
want_gpu=""; want_test=""; want_suite=""; want_iso=""
case $shas in
*,*,*,*,*) rest=${shas#*,}; want_gpu=${rest%%,*}; rest=${rest#*,}
	want_test=${rest%%,*}; rest=${rest#*,}; want_suite=${rest%%,*}
	want_iso=${rest#*,} ;;
*,*,*) rest=${shas#*,}; want_gpu=${rest%%,*}; want_test=${rest#*,} ;;
esac

kenvs=""
hold=0
client=0
render=0
fresco_only=0
client_bin=$TEST
suites=0
fuzz=""
fcheck=0
for s in "$@"; do
	case $s in
	3)  kenvs="$kenvs psp_bootload psp_ipfw smu_init gc_up_ok" ;;
	4a) kenvs="$kenvs gmc" ;;
	4b) kenvs="$kenvs ih" ;;
	4c) kenvs="$kenvs gfx" ;;
	4d) kenvs="$kenvs mes" ;;
	4e) kenvs="$kenvs dispatch" ;;	# needs 4d
	5a) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach"; hold=60 ;;
	5b) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach vm_test"; hold=30 ;;
	5c1) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach vm_test uq_test"; hold=30 ;;
	5c2) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1 ;;
	render) [ "$#" -eq 1 ] || { echo "render runs by itself" >&2; exit 2; }
		kenvs="psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1; render=1 ;;
	5f) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1; suites=1 ;;
	fz:*:*) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1; fuzz=${s#fz:} ;;
	fc) kenvs="$kenvs psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1; fcheck=1 ;;
	fc-only) [ "$#" -eq 1 ] || { echo "fc-only runs by itself" >&2; exit 2; }
		kenvs="psp_bootload psp_ipfw gc_up_ok attach client"; hold=10; client=1; fresco_only=1
		client_bin=/usr/local/bin/frescod ;;
	*)  echo "unknown stage $s" >&2; exit 2 ;;
	esac
done

mkdir -p /root/runs
out=/root/runs/$(date -u +%Y%m%dT%H%M%SZ).log

temps() {
	sysctl -a 2>/dev/null | grep -E 'pchtherm.*temperature|acpi\.thermal\.tz[0-9]+\.temperature' |
	    tr '\n' ' '
	echo
}

run() {
result=0
echo "== run $(date -u) stages: $* kenvs:$kenvs"
got=$(sha256 -q "$KO" 2>/dev/null)
if [ -z "$got" ] || [ "$got" != "$want" ]; then
	echo "REFUSED: $KO sha256 $got, want $want"
	exit 1
fi
echo "sha256 ok: $got"
if [ "$client" = 1 ]; then
	g=$(sha256 -q "$GPU_KO" 2>/dev/null); t=$(sha256 -q "$client_bin" 2>/dev/null)
	if [ -z "$want_gpu" ] || [ -z "$want_test" ] || [ "$g" != "$want_gpu" ] || [ "$t" != "$want_test" ]; then
		echo "REFUSED: $GPU_KO sha256 $g (want $want_gpu), $client_bin sha256 $t (want $want_test)"
		exit 1
	fi
	echo "sha256 ok: gpu module $g, test $t"
fi
if [ "$suites" = 1 ]; then
	u=$(sha256 -q "$SUITE" 2>/dev/null); i=$(sha256 -q "$ISO" 2>/dev/null)
	if [ -z "$want_iso" ] || [ "$u" != "$want_suite" ] || [ "$i" != "$want_iso" ]; then
		echo "REFUSED: $SUITE sha256 $u (want $want_suite), $ISO sha256 $i (want $want_iso)"
		exit 1
	fi
	echo "sha256 ok: suite $u, isolation $i"
fi
if [ -n "$fuzz" ]; then
	f=$(sha256 -q "$FUZZ" 2>/dev/null)
	if [ -z "${FUZZ_SHA:-}" ] || [ "$f" != "$FUZZ_SHA" ]; then
		echo "REFUSED: $FUZZ sha256 $f (want ${FUZZ_SHA:-unset})"
		exit 1
	fi
	echo "sha256 ok: si-fuzz $f"
fi
if [ "$fcheck" = 1 ]; then
	f=$(sha256 -q "$FRESCOD" 2>/dev/null)
	if [ -z "${FRESCO_SHA:-}" ] || [ "$f" != "$FRESCO_SHA" ]; then
		echo "REFUSED: $FRESCOD sha256 $f (want ${FRESCO_SHA:-unset})"
		exit 1
	fi
	echo "sha256 ok: frescod $f"
fi
if kldstat -q -m atrium_gpu_amd_pci 2>/dev/null || kldstat | grep -q atrium_gpu_amd; then
	echo "REFUSED: an atrium_gpu_amd module is already loaded"
	exit 1
fi
echo "== before"; temps
[ -x "$PROBE" ] && "$PROBE" pci "$GPU_SEL" --status

sysctl kern.msgbuf_clear=1 >/dev/null
for k in $kenvs; do kenv -q hw.atrium_gpu.$k=1 >/dev/null; done
echo "== kldload"
kldload "$KO"; rc=$?; echo "kldload rc=$rc"
[ "$rc" -eq 0 ] || result=1
if [ "$client" = 1 ]; then
	kldload "$GPU_KO"; rc=$?; echo "kldload gpu module rc=$rc"
	[ "$rc" -eq 0 ] || result=1
fi
if [ "$hold" -gt 0 ]; then
	devctl set driver -f "$GPU_SEL" atrium_gpu_amd_pci; rc=$?; echo "attach rc=$rc (0 expected: stays attached)"
	[ "$rc" -eq 0 ] || result=1
	if [ "$client" = 1 ]; then
		ls -l /dev/atrium-gpu0 /dev/atrium-gpu0ctl
		# fc: frescod first, on a card with its whole re-init budget
		# (run fc-b1e2ef3: si-client-test 14 had spent it all).
		if [ "$fresco_only" = 1 ]; then
			if [ "$result" -eq 0 ]; then
				env -i PATH=/usr/local/bin:/usr/bin:/bin \
				    FRESCO_COMPUTE_CACHE=/usr/local/share/atrium/fresco-kernels \
				    FRESCOD_GPU_CHECK_TOL=0 FRESCOD_GPU_CHECK="${out%.log}-fc" \
				    timeout 900 "$client_bin"; rc=$?
				echo "frescod reference scenes rc=$rc"
				[ "$rc" -eq 0 ] || result=1
			fi
		elif [ "$render" = 1 ]; then
			if [ "$result" -eq 0 ]; then
				timeout 600 "$TEST" --render-only; rc=$?
				echo "si-client-test --render-only rc=$rc"
				[ "$rc" -eq 0 ] || result=1
			fi
		elif [ "$fcheck" != 1 ]; then
			echo "== si-client-test"
			timeout 600 "$TEST"; echo "si-client-test rc=$?"
		fi
		if [ "$suites" = 1 ]; then
			echo "== atrium-gpu-test"
			timeout 300 "$SUITE"; echo "atrium-gpu-test rc=$?"
			echo "== test-gpu-isolation"
			timeout 600 "$ISO"; echo "test-gpu-isolation rc=$?"
			sysctl dev.atrium_gpu_amd_pci.0.vram 2>/dev/null
		fi
		if [ -n "$fuzz" ]; then
			fsecs=${fuzz%%:*}; fseed=${fuzz#*:}
			r0=$(sysctl -n dev.atrium_gpu_amd_pci.0.si_protected_regs 2>/dev/null | awk '/^reinits/ {print $2}')
			echo "== si-fuzz all $fsecs $fseed"
			timeout $((fsecs + 1800)) "$FUZZ" all "$fsecs" "$fseed"; echo "si-fuzz rc=$?"
			sysctl dev.atrium_gpu_amd_pci.0.si_protected_regs 2>/dev/null | grep reinits
			r1=$(sysctl -n dev.atrium_gpu_amd_pci.0.si_protected_regs 2>/dev/null | awk '/^reinits/ {print $2}')
			# si-client-test 14 spends 2 of the 3 re-inits per 600 s: let
			# any window the fuzz opened run out first.
			if [ "${r1:-0}" != "${r0:-0}" ]; then
				echo "== re-inits during the fuzz (${r0:-0} -> ${r1:-0}): waiting 610 s"
				sleep 610
			fi
			echo "== si-client-test after the fuzz"
			timeout 600 "$TEST"; echo "si-client-test rc=$?"
		fi
		if [ "$fcheck" = 1 ]; then
			echo "== frescod gpu renderer check"
			mkdir -p /root/fresco-kernels
			# FRESCO_WX (stage 6c): run the check with this GPU W^X
			# setting (isolation.gpu_wx, AMD_WX_*: 1 client BOs, 2 queue
			# pages; the driver default is 1 since 6d), restored after.
			wx_old=$(sysctl -n dev.atrium_gpu_amd.0.isolation.gpu_wx)
			echo "isolation.gpu_wx=$wx_old"
			if [ -n "${FRESCO_WX:-}" ]; then
				sysctl dev.atrium_gpu_amd.0.isolation.gpu_wx="$FRESCO_WX"
			fi
			FRESCO_COMPUTE_CACHE=/root/fresco-kernels FRESCOD_GPU_CHECK="${out%.log}-fc" \
			    timeout 900 "$FRESCOD"; echo "frescod check rc=$?"
			if [ -n "${FRESCO_WX:-}" ]; then
				sysctl dev.atrium_gpu_amd.0.isolation.gpu_wx="$wx_old"
			fi
			sysctl dev.atrium_gpu_amd_pci.0.si_protected_regs 2>/dev/null | grep reinits
			echo "== si-client-test after the check (its health check)"
			timeout 600 "$TEST"; echo "si-client-test rc=$?"
		fi
		sysctl dev.atrium_gpu_amd.0.isolation 2>/dev/null
	fi
	echo "== attached, holding ${hold} s"; temps
	sleep "$hold"
	echo "== after ${hold} s attached"; temps
	# Deferred BO frees can hold the gpu child for a moment (EBUSY).
	for i in 1 2 3 4 5; do
		devctl set driver -f "$GPU_SEL" vgapci; rc=$?
		echo "detach + give-back rc=$rc (try $i)"
		[ "$rc" = 0 ] && break
		sleep 2
	done
else
	devctl set driver -f "$GPU_SEL" atrium_gpu_amd_pci; echo "attach rc=$? (ENXIO expected)"
fi
echo "== kernel log"
dmesg | sed -n '/atrium_gpu_amd/,$p'
echo "stray lines: $(dmesg | grep -ci stray)"

echo "== cleanup"
devctl set driver -f "$GPU_SEL" vgapci; rc=$?; echo "give-back rc=$rc"
[ "$rc" -eq 0 ] || result=1
for k in $KNOBS keep_state gfx_cg mode1_reset; do kenv -q -u hw.atrium_gpu.$k 2>/dev/null; done
echo "kenvs left: $(kenv | grep -c hw.atrium_gpu)"
if [ "$client" = 1 ]; then
	kldunload atrium_gpu_amd; rc=$?; echo "kldunload gpu module rc=$rc"
	[ "$rc" -eq 0 ] || result=1
fi
kldunload atrium_gpu_amd_pci; rc=$?; echo "kldunload rc=$rc"
[ "$rc" -eq 0 ] || result=1
echo "atrium modules loaded: $(kldstat | grep -c atrium_gpu_amd)"

echo "== after"
[ -x "$PROBE" ] && "$PROBE" pci "$GPU_SEL" --status
sleep 30
echo "== temps 30 s after"; temps
echo "== done, log $out"
return "$result"
}

# The whole run's kernel log, next to the run log: newsyslog keeps only 5
# rotations of /var/log/messages, which a 24 h run outlives (fz24h-2963f5db
# lost hours). tail -F follows across rotations.
kern=${out%.log}.kern
tail -n 0 -F /var/log/messages > "$kern" 2>/dev/null &
kpid=$!
set -o pipefail
run "$@" 2>&1 | tee "$out"
rc=$?
sleep 2
kill "$kpid" 2>/dev/null
echo "kernel log for the run: $kern ($(wc -l < "$kern") lines)" | tee -a "$out"
exit "$rc"
