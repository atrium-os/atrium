# health.sh, sourced by run.sh and healthtest.sh: health N stops the run (exit 1) when the kernel log since the start of the run ($D/kernel.log)
# holds an error of the host, or a CPU's thread did not run for 2 s ($D/host.log), and says which.
health() { local w p b
  while IFS='|' read -r w p; do b=$(grep -a -v -E ' audit: | traps: ' $D/kernel.log | grep -a -i -m1 -E "${p//;/|}"); [ -z "$b" ] || { say "HOST NOT HEALTHY after guest $1: $w: $b"; exit 1; }; done <<'L'
machine check|hardware error;mce:
PCIe AER|AER:
IOMMU fault|AMD-Vi.*(fault;event;timeout);IO_PAGE_FAULT
lockup|soft lockup;hard lockup;blocked for more than
RCU stall|rcu.*(stall;detected)
kernel bug|BUG:;Oops;general protection
NVMe|nvme.*(timeout;reset;abort)
vfio|vfio.*(error;fail;timeout;timed out;not ready;unable;stuck)
PSP/ccp|ccp.*(error;fail;timeout;timed out)
L
  b=$(grep -a -m1 -E 'cpu[0-9]+:([2-9]|[0-9]{2,})[0-9]{3}ms' $D/host.log); [ -z "$b" ] || { say "HOST NOT HEALTHY after guest $1: CPU stall: $b"; exit 1; }
  say "host healthy after guest $1"; }
