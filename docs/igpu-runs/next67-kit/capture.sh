#!/bin/bash
# sudo bash capture.sh on|off|status   Crash recording for girivs-ubuntu, for the iGPU freeze test.
#  on   crash dumps armed (kdump), a stuck CPU or an oops becomes a crash that is dumped, the system journal is on disk every second.
#  off  everything back. Only USE_KDUMP in /etc/default/kdump-tools outlives a reboot; a copy of that file is kept beside it.
set -u
K=/etc/default/kdump-tools; J=/run/systemd/journald.conf.d; S=/run/igpu-capture.sysctl
V="kernel.softlockup_panic kernel.hardlockup_panic kernel.panic_on_oops kernel.unknown_nmi_panic kernel.panic_on_io_nmi kernel.panic_on_unrecovered_nmi kernel.panic"
status() { a=$(cat /sys/kernel/kexec_crash_loaded); echo "crash dump armed: $a"; sysctl $V; echo "journal sync: $(cat $J/igpu-capture.conf 2>/dev/null | tail -1)"
  [ "$a" = 1 ] && [ "$(sysctl -n kernel.softlockup_panic)" = 1 ] && [ -f $J/igpu-capture.conf ] && echo "CAPTURE ON" || echo "CAPTURE NOT ON"; }
[ "$(id -u)" = 0 ] || [ "${1:-}" = status ] || { echo "run it with sudo"; exit 1; }
case "${1:-}" in
on) [ -e $K.before-igpu ] || cp -p $K $K.before-igpu
  [ -e $S ] || sysctl $V > $S	# before kdump-config, which sets panic_on_oops itself
  sed -i 's/^USE_KDUMP=.*/USE_KDUMP=1/' $K; kdump-config symlinks "$(uname -r)"; kdump-config load
  sysctl -q -w kernel.softlockup_panic=1 kernel.hardlockup_panic=1 kernel.panic_on_oops=1 kernel.unknown_nmi_panic=1 kernel.panic_on_io_nmi=1 kernel.panic_on_unrecovered_nmi=1 kernel.panic=60
  mkdir -p $J; printf '[Journal]\nSyncIntervalSec=1s\n' > $J/igpu-capture.conf; systemctl restart systemd-journald; status;;
off) kdump-config unload; [ -e $K.before-igpu ] && mv $K.before-igpu $K
  # After a reboot $S is gone, but kdump armed at boot has set panic_on_oops: every one of these is 0 on this machine otherwise.
  if [ -e $S ]; then sysctl -q -p $S && rm $S; else for v in $V; do sysctl -q -w $v=0; done; fi; rm -f $J/igpu-capture.conf; systemctl restart systemd-journald; status;;
status) status;;
*) sed -n 2,5p "$0"; exit 2;;
esac
