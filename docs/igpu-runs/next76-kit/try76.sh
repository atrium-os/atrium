#!/bin/bash
# try.sh mock NAME SCRIPT [BAD]: one of next58's guest scripts against the pretend driver.
# try.sh replay SCRIPT OLDRUN: the checks of full.sh or follow.sh over an earlier run's results.
# Every call works in a new directory of its own; nothing is ever removed.
M=$HOME/atrium-vm-amd64/igpu-tools/drytools; K=$HOME/atrium-vm-amd64/igpu-tools/next76; b=$(mktemp -d $M/run.XXXXXX)
if [ $1 = replay ]; then k=$2; mkdir $b/out
  for f in $HOME/atrium/docs/igpu-runs/$3/*; do case ${f##*/} in drg*|wk*) ;; *) cp $f $b/out/;; esac; done
  sed "s#/root/#$b/#g; s#/dev/console#/dev/null#; /dmesg-all.txt; dmesg -c/d" $K/lib.sh > $b/lib.sh
  cat >> $b/lib.sh <<'E'
cl() { NR=$((NR+1)); }; dr() { :; }; use() { :; }; kenv() { :; }; dmesg() { :; }; sysctl() { case "$*" in *witness*) echo 1;; esac; }
E
  sed "s#/root/#$b/#g; s#^dr() { attach#dr_x() { attach#" $K/$k.sh > $b/r.sh; dash $b/r.sh > $b/res.txt 2> $b/err.txt; rc=$?; n="replay $k"
else n=$2; k=$3; mkdir -p $b/bin $b/boot/atrium; : > $b/msg; echo 0 > $b/attach; echo vgq > $b/mod-vgq.ko; echo park > $b/mod-park.ko; ln -s $M/fake76 $b/si-privreg; echo main > $b/mod-main.ko; echo armed > $b/mod-armed.ko; echo park > $b/mod-park.ko; : > $b/si-leftover-park
  for t in kenv kldload kldunload md5 dmesg devctl sysctl sleep; do ln -s $M/fake76 $b/bin/$t; done; cp $M/fake76 $b/si-leftover; cp $M/fake76 $b/si-leftover-park
  for f in lib $k; do sed "s#/root/#$b/#g; s#/boot/#$b/boot/#g; s#/dev/console#$b/con#" $K/$f.sh > $b/$f.sh; done
  env MK=$b SEED=5 WS=60 PS=5 ARM_S=5 BAD=$4 PATH=$b/bin:$PATH timeout 90 dash $b/$k.sh > $b/res.txt 2> $b/err.txt; rc=$?
fi
echo "== $n rc $rc: $(grep -c '^gate ok' $b/res.txt) ok; $(grep -E '^VGQ|^STOP' $b/res.txt | tr '\n' ' ') [$b]
$(grep -E '^gate FAIL|^REPORT wakes' $b/res.txt | cut -c1-230)
$(head -3 $b/err.txt)"
