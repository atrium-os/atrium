#!/bin/sh
# lost.sh (guest): GFXOFF on, and a wake's ping lost on purpose (inject 0x80000000). The driver must give GFX up, touch no GC register
# again and never ask for a GPU reset. The ping before the allow must have been answered (next74 lost that one instead). Nothing is asked of the device afterwards, not even a detach.
. /root/lib.sh; GATE_N=3; n=lost
kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; kenv hw.atrium_rdna2.excl=1 >/dev/null; kenv hw.atrium_rdna2.turns=0 >/dev/null
say "lost attach"; attach 0x80000000 1 1; say "lost: wait for GFXOFF"; waits_off || echo "GFX was never allowed off"
say "lost: the wake"; sysctl -n $N.gds_word > /root/out/lost.txt 2>&1
sysctl $N.gpu_dead $N.gpu_resets $N.pings $N.gfxoff_wakes $N.gfx_refused $N.pg_found $N.allow_pings $N.allow_ping_fails >> /root/out/lost.txt; sync; sleep 6; dmesg >> /root/out/dmesg-all.txt; cat /root/out/lost.txt; grep -a 'gfxoff: ' /root/out/dmesg-all.txt
ck "the lost ping was seen: one wake, no answer, the device given up" '[ "$(v lost gpu_dead) $(v lost pings) $(v lost gfxoff_wakes)" = "1 0 1" ] && [ "$(grep -a -c "PING LOST: no answer from the KIQ after a wake (60," /root/out/dmesg-all.txt)" = 1 ]'
ck "it was the ping after a wake: the one before the allow was answered" '[ "$(v lost allow_ping_fails)" = 0 ] && [ "$(v lost allow_pings)" -ge 1 ]'
ck "and no GPU reset was tried" '[ "$(v lost gpu_resets)" = 0 ] && ! grep -a -q "recover: " /root/out/dmesg-all.txt'
finish lost
