#!/bin/sh
# Two-radio Rootcanal per-driver listener handoff & host rediscovery gate on a
# disposable FreeBSD 16 guest over its SSH wrapper.
set -eu
root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin vinculum-two-radio-jailed 7
: "${B5_SSH:?path to an SSH wrapper for the disposable guest}"
: "${B5_HCI_ALPHA:?Bumble transport on Rootcanal alpha}"
: "${B5_HCI_BETA:?Bumble transport on Rootcanal beta}"
: "${B5_GUEST_PORT_ALPHA:?guest loopback port forwarded to Rootcanal alpha}"
: "${B5_GUEST_PORT_BETA:?guest loopback port forwarded to Rootcanal beta}"
: "${B5_RESULTS:?new directory for gate evidence}"
mkdir -m 700 "$B5_RESULTS"
python=${VINCULUM_VENV:-$HOME/.cache/vinculum-venv}/bin/python
[ -x "$python" ] || gate_abort "set VINCULUM_VENV to a venv with bumble installed"
g() { "$B5_SSH" "$1"; }
ctl() { g "su -m _vinculum -c '/usr/local/bin/vinculum-ctl -s /atrium/sockets/bluetooth-control/control.sock $*'"; }

alpha_pid=
beta_pid=
trap 'kill ${alpha_pid:-} ${beta_pid:-} 2>/dev/null || true; wait ${alpha_pid:-} ${beta_pid:-} 2>/dev/null || true' EXIT

"$python" -u "$root/vinculum/harness/peer_advertiser.py" "$B5_HCI_ALPHA" RadioAlpha 180 none > "$B5_RESULTS/alpha.log" 2>&1 &
alpha_pid=$!
"$python" -u "$root/vinculum/harness/peer_advertiser.py" "$B5_HCI_BETA" RadioBeta 180 none > "$B5_RESULTS/beta.log" 2>&1 &
beta_pid=$!

for tag in alpha beta; do
    n=0
    until grep -q '^advertising ' "$B5_RESULTS/$tag.log" 2>/dev/null; do
        [ "$n" -lt 100 ] || gate_abort "advertiser $tag did not start"
        sleep 0.2
        n=$((n + 1))
    done
done

# Verify jailed atrium-vinculumd started by portcullisd-bootstrap with controllers: discovery.
g 'test -d /root/two-radio-check && jls -n jid name ip4 ip6 && ps -axo jid,uid,args | awk '\''$1 ~ /^[1-9][0-9]*$/ '\''' > "$B5_RESULTS/services"
jid=$(sed -n 's/^jid=\([0-9]*\) name=atrium-vinculumd ip4=disable ip6=disable$/\1/p' "$B5_RESULTS/services")
[ -n "$jid" ] && grep -Eq "^[[:space:]]*$jid[[:space:]]+65024[[:space:]]+([^ ]*/)?atrium-vinculumd " "$B5_RESULTS/services" \
    || gate_abort "missing jailed atrium-vinculumd"
ok "atrium-vinculumd runs jailed under uid 65024 with controllers: discovery"

# Mismatched listener path must exit before opening its radio.
if g "/root/two-radio-check/inherited_driver /atrium/sockets/vinculum-controllers/spare.sock 65024 65025 65025 /usr/local/bin/atrium-vinculum-hci --controller tcp:127.0.0.1:$B5_GUEST_PORT_ALPHA --host-inherited /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-4-0.sock --host-uid 65024" > "$B5_RESULTS/mismatch.log" 2>&1; then
    g "rm -f /atrium/sockets/vinculum-controllers/spare.sock" || true
    gate_abort "mismatched listener succeeded"
fi
g "rm -f /atrium/sockets/vinculum-controllers/spare.sock" || true
grep -q "fd 3 is bound to a different path" "$B5_RESULTS/mismatch.log" || gate_abort "unexpected mismatch error"
ok "driver with mismatched inherited listener path exited before opening radio"

# Unprivileged driver uid 65025 lacks search permission on vinculum-controllers.
if g "su -m _vinculum-hci -c '/usr/local/bin/vinculum-ctl -s /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-3-0.sock status'" > "$B5_RESULTS/perm.log" 2>&1; then
    gate_abort "driver uid 65025 traversed controller socket directory"
fi
grep -qi "Permission denied" "$B5_RESULTS/perm.log" || gate_abort "unexpected permission check output"
ok "driver uid 65025 denied direct traversal of controller socket directory"

# Wait for vinculumd to select one of the two root-published controllers.
n=0
until ctl status > "$B5_RESULTS/status-1.log" 2>&1 && grep -q 'ready: true' "$B5_RESULTS/status-1.log"; do
    [ "$n" -lt 60 ] || gate_abort "vinculumd never became ready (first controller)"
    sleep 0.5
    n=$((n + 1))
done
g "cat /var/log/atrium/atrium-vinculumd.log" > "$B5_RESULTS/vinculumd-1.log"
selected=$(awk '/controller transport .*atrium-vinculum-hci-0-[34]-0\.sock/{line=$0} END{print line}' "$B5_RESULTS/vinculumd-1.log")
case "$selected" in
    *0-3-0.sock*)
        first_name="0-3-0"; first_want="RadioAlpha"; first_forbid="RadioBeta"
        second_name="0-4-0"; second_want="RadioBeta"; second_forbid="RadioAlpha"
        ;;
    *0-4-0.sock*)
        first_name="0-4-0"; first_want="RadioBeta"; first_forbid="RadioAlpha"
        second_name="0-3-0"; second_want="RadioAlpha"; second_forbid="RadioBeta"
        ;;
    *)
        gate_abort "could not identify selected controller in log: $selected"
        ;;
esac

ctl scan 5 > "$B5_RESULTS/scan-1.log" 2>&1 || gate_abort "first scan failed"
grep -q "$first_want" "$B5_RESULTS/scan-1.log" || gate_abort "first controller ($first_name) missed $first_want"
if grep -q "$first_forbid" "$B5_RESULTS/scan-1.log"; then
    gate_abort "first controller ($first_name) leaked $first_forbid"
fi
ok "jailed vinculumd selected $first_name (uid 0 publisher) and discovered only $first_want"

# Detach the active controller driver and unlink its socket, just as dispensatord does.
before_lines=$(wc -l < "$B5_RESULTS/vinculumd-1.log" | tr -d ' ')
g "pid=\$(cat /root/two-radio-check/driver-$first_name.pid); kill \"\$pid\" 2>/dev/null || true; rm -f /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-$first_name.sock" \
    || gate_abort "detach first driver ($first_name)"

n=0
until g "tail -n +$((before_lines + 1)) /var/log/atrium/atrium-vinculumd.log" > "$B5_RESULTS/vinculumd-2.log" \
    && grep -q "controller transport .*atrium-vinculum-hci-$second_name.sock" "$B5_RESULTS/vinculumd-2.log"; do
    [ "$n" -lt 60 ] || gate_abort "vinculumd did not restart and rediscover $second_name"
    sleep 0.5
    n=$((n + 1))
done
grep -q "transport closed" "$B5_RESULTS/vinculumd-1.log" || grep -q "transport closed" "$B5_RESULTS/vinculumd-2.log" \
    || g "cat /var/log/atrium/atrium-vinculumd.log" | grep -q "transport closed" \
    || gate_abort "missing transport closed log on detach"
ok "detach closed vinculumd and bootstrap restarted it onto $second_name"

n=0
until ctl status > "$B5_RESULTS/status-2.log" 2>&1 && grep -q 'ready: true' "$B5_RESULTS/status-2.log"; do
    [ "$n" -lt 60 ] || gate_abort "vinculumd never became ready on $second_name"
    sleep 0.5
    n=$((n + 1))
done
ctl scan 5 > "$B5_RESULTS/scan-2.log" 2>&1 || gate_abort "second scan failed"
grep -q "$second_want" "$B5_RESULTS/scan-2.log" || gate_abort "rediscovered controller ($second_name) missed $second_want"
if grep -q "$second_forbid" "$B5_RESULTS/scan-2.log"; then
    gate_abort "rediscovered controller ($second_name) leaked $second_forbid"
fi
ok "rediscovered controller $second_name discovered only $second_want"

g "/root/two-radio-check/controller_listener_test --nocapture" > "$B5_RESULTS/controller-listener-test.log" 2>&1 \
    || gate_abort "FreeBSD controller_listener test failed"
g "/root/two-radio-check/vinculumd_test transport_tests --nocapture" > "$B5_RESULTS/vinculumd-transport-test.log" 2>&1 \
    || gate_abort "FreeBSD vinculumd transport_tests failed"
ok "cross-built FreeBSD controller_listener and vinculumd transport_tests passed"

gate_end
