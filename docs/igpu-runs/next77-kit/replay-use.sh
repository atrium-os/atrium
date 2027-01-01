#!/bin/bash
# replay-use.sh DIR KIT...: each kit's own "use by turns" check (us_ of its soak.sh, with its lib.sh's helpers) over the results in DIR/out, run by run.
b=$1; shift; T=$HOME/atrium-vm-amd64/igpu-tools
for k; do f=$b/$k.fn; sed "s#/root/#$b/#g" $T/$k/lib.sh | sed -n '/^N=/p;/^all3() {/p;/^g() {/p;/^clean() {/p;/^v() {/p;/^p1() {/p' > $f
  sed "s#/root/#$b/#g" $T/$k/soak.sh | awk '/^z_\(\) \{/ {print} /^us_\(\) \{/ {p=1} p {print; if (/; }$/) p=0}' >> $f
  echo "== $k, soak.sh md5 $(md5sum < $T/$k/soak.sh | cut -c1-32)"; grep -A1 '^us_' $f | sed "s#$b#/root#g"
  for r in 1 2 3; do dash -c ". $f; us_ $r" && echo "run $r: PASS" || echo "run $r: FAIL"; done
  dash -c ". $f; all3 us_" && echo "use by turns, 3 of 3: PASS" || echo "use by turns, 3 of 3: FAIL"; done
echo "== the lines it reads"; for a in td ts tc; do for r in 1 2 3; do echo "$a$r: $(grep -a -E '^GATE|^exit' $b/out/$a$r.txt | tr '\n' ' ') $(grep -a -hE 'allow_ping_fails|gpu_resets|gpu_dead|pg_found' $b/out/$a$r.txt | sed 's/.*\.0\.//' | tr '\n' ' ')"; done; done
