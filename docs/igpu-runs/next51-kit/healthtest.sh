#!/bin/bash
# healthtest.sh: run.sh's health check on made-up excerpts (text files in a scratch directory; the real kernel log is not touched).
cd "$(dirname "$0")"; T=$(mktemp -d); F=0; say() { echo "$*" >> $D/steps.log; }; . ./health.sh
P='Dec 30 21:00:00.000001 girivs-ubuntu kernel: '
t() { D=$T/$((++N)); mkdir $D; printf '%s\n' "${P}wlp17s0: associated" "${P}vfio-pci 0000:7c:00.0: resetting" "${P}vfio-pci 0000:7c:00.0: reset done" "${P}audit: type=1400 audit(1.2:3): apparmor=\"DENIED\" comm=\"oops AER: mce: \"" ${2:+"$P$2"} "${P}wlp17s0: associated" > $D/kernel.log
  printf '%s\n' 1798642609.695 "1798642609.905 cpu3:450ms" ${3:+"$3"} > $D/host.log
  (health 1; echo went on >> $D/steps.log); if [ -z "$1" ]; then w='host healthy after guest 1 went on '; else w="HOST NOT HEALTHY after guest 1: $1:"; fi
  g=$(tr '\n' ' ' < $D/steps.log); case "$g" in *"went on "*) s=1;; *) s=0;; esac
  if [ -z "$1" ] && [ "$g" = "$w" ]; then r=ok; elif [ -n "$1" ] && [ $s = 0 ] && [ "${g#"$w"}" != "$g" ]; then r=ok; else r=FAIL; F=1; fi; echo "$r ${1:-clean}: $g" | cut -c1-170; }
t ''
t 'machine check' 'mce: [Hardware Error]: Machine check events logged'
t 'PCIe AER' 'pcieport 0000:00:08.1: AER: Uncorrectable (Fatal) error message received from 0000:7c:00.0'
t 'IOMMU fault' 'vfio-pci 0000:7c:00.0: AMD-Vi: Event logged [IO_PAGE_FAULT domain=0x0010 address=0x1000 flags=0x0000]'
t 'lockup' 'watchdog: BUG: soft lockup - CPU#5 stuck for 22s! [vaahana:1234]'
t 'lockup' 'watchdog: CPU5: Watchdog detected hard LOCKUP on cpu 5'
t 'RCU stall' 'rcu: INFO: rcu_preempt detected stalls on CPUs/tasks:'
t 'kernel bug' 'BUG: kernel NULL pointer dereference, address: 0000000000000008'
t 'NVMe' 'nvme nvme0: I/O tag 12 (100c) opcode 0x1 (I/O Cmd) QID 3 timeout, aborting'
t 'PSP/ccp' 'ccp 0000:7c:00.2: psp: command 0x3 timed out, disabling PSP'
t 'CPU stall' '' '1798642610.105 cpu7:2100ms'
rm -r $T; [ $F = 0 ] && [ $N = 11 ] && echo "PASS, $N of 11" || { echo FAIL; exit 1; }
