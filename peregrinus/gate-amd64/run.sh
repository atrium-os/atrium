A=/usr/local/share/atrium/apps/pg7z
cd /work || { echo "FAIL no /work"; exit 1; }
echo "uid=$(id -u) jailed=$(sysctl -n security.jail.jailed)"
V=$A/vaahana-x86; Z=$A/7za.exe
$V $Z a t.7z $A/src > a.log 2>&1 < /dev/null; echo "add rc=$? $(tail -1 a.log)"
$V $Z t t.7z > t.log 2>&1 < /dev/null; echo "test rc=$? $(sed -n '/Everything/p' t.log)"
$V $Z x t.7z -oout > x.log 2>&1 < /dev/null; echo "extract rc=$?"
n=0; c=0; for f in $A/src/*; do c=$((c+1)); [ "$(md5 -q "$f")" = "$(md5 -q "out/src/${f##*/}")" ] || n=$((n+1)); done; echo "files differing: $n of $c"
$V $A/winbasic.exe 2>&1 < /dev/null | tail -1
(echo probe > $A/x) 2>/dev/null && echo "FAIL bundle is writable" || echo "ok bundle read-only"
[ -e /etc/master.passwd ] && echo "FAIL host /etc visible" || echo "ok no host /etc"
[ -e /root ] && echo "FAIL /root visible" || echo "ok no /root"
nc -z -w 3 10.0.2.2 8099 2>/dev/null && echo "FAIL network reachable" || echo "ok no network"
echo PEREGRINUS-7Z-DONE
