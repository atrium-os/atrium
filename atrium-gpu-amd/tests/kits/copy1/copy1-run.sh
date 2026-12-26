# Host side: stage copy1/ (the rdna2-copy-bound module C, the rdna2-dead-range module R, the merged main module M and si-leftover, si-client-test, next.sh), run it; the verdict is next.sh's exit status.
set -u
cd ~/atrium-vm-amd64/igpu-tools
O="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4"
S="ssh $O -p 2230 root@127.0.0.1"; P="scp -q $O -P 2230"
$S 'mkdir -p /boot/atrium' </dev/null && $P copy1/next.sh copy1/si-client-test copy1/mod-C.ko copy1/mod-R.ko copy1/mod-M.ko copy1/si-leftover root@127.0.0.1:/root/ || exit 1
$S 'md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko /root/si-client-test /root/next.sh' </dev/null
RC=$(timeout 2400 $S 'sh /root/next.sh > /root/next.txt 2>&1; echo "rc $?"' </dev/null | sed -n 's/^rc //p')
if [ -z "$RC" ]; then R=$(cat run-dir); echo "the guest did not answer: an ELF core through the control socket before the reset"
  printf 'help\n' | timeout 10 socat - UNIX-CONNECT:$R/ctl.sock > $R/ctl-help.txt 2>&1
  printf 'pause\ndump %s/guest.core\n' "$R" | timeout 600 socat - UNIX-CONNECT:$R/ctl.sock; ls -la $R/guest.core; fi
D=~/atrium/docs/igpu-runs/igpu-$(date -u +%Y%m%dT%H%M%SZ)-copybound; mkdir -p $D; $P root@127.0.0.1:/root/next.txt "root@127.0.0.1:/root/out/*" $D/; echo $D
if [ "$RC" = 0 ]; then V=PASS; else V="FAIL (next.sh rc ${RC:-none: the guest did not answer})"; fi
echo "verdict: $V" | tee $D/VERDICT
