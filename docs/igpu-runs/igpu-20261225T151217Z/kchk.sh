#!/bin/sh
# kchk.sh: the kmod checks and the gate on the module at /boot/atrium.
md5 /boot/atrium/atrium_gpu_amd_rdna2.ko
cd /boot/atrium
echo "### client"; sh client.sh 2>&1 | tail -4
echo "### cycle"; sh cycle.sh 4 1 2>&1 | tail -3
echo "### sdma"; sh sdma.sh 2>&1 | tail -3
echo "### contain"; sh contain.sh /boot/atrium/atrium_gpu_amd_rdna2.ko 2>&1 | grep -iE 'pass|fail|of [0-9]+' | tail -3
echo "### power"; sh power.sh 4 1 1 2>&1 | tail -2
echo "### gpucheck"; sh gpucheck-n.sh 3 2>&1 | tail -3
echo "### gate"; sh /root/vkdirect.sh 2>&1 | grep -E 'PASS|FAIL|gate exit|checks' | tail -4
echo "### sweep"; sed 's|kldload /boot/atrium/atrium_gpu_amd_rdna2.ko|kenv -u hw.atrium_rdna2.mtype 2>/dev/null; kldload /boot/atrium/atrium_gpu_amd_rdna2.ko|' /root/exs.sh > /root/exs-b.sh; sh /root/exs-b.sh 2>&1 | grep -v '| exit 0 | PASS'
dmesg | grep -iE 'fault|hang|recover' | tail -5
