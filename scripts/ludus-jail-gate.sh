#!/bin/sh
# Ludus M3 jail gate (docs/spec/ludus.md §9). Run as root INSIDE a
# disposable, commissioned Atrium guest, from the kit that
# scripts/ludus-guest-vm.sh stages:
#
#   sh ludus-jail-gate.sh ABSOLUTE_KIT_DIRECTORY
#
# The kit holds bin/{ludus-worker,ludus-yard,ludus-gate-host}, shaders/,
# bundle/ (the cooked yard) and gate.sh. The guest must already have a
# software Vulkan from packages (the unjailed check installs it); the
# worker's bundle carries a copy, because its jail's root is its bundle.
#
# It signs and installs one worker bundle and two game bundles, authorises
# the worker for the compositor's user, and runs the supervisor, which puts
# each of the four programs in its own jail.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
kit=${1:?usage: ludus-jail-gate.sh ABSOLUTE_KIT_DIRECTORY}
case "$kit" in /*) ;; *) exit 2;; esac
cd "$kit"
. ./gate.sh
# However the gate ends, it stops the daemons it started and says so when
# it ends before its last line: a command that fails under `set -e` would
# otherwise leave them running with nothing printed, and timeout(1), which
# waits for every descendant, would sit on them until its limit.
started=
work=
broker_pid=
ended=0
# The GPU broker is run the way the system runs it: the service file, by
# the service supervisor, in the jail jaild makes for it. Its output is
# the service's log.
broker_log=/var/log/atrium/atrium-gpu-broker.log
broker_jail=atrium-gpu-broker
broker_file=34-atrium-gpu-brokerd.toml
broker_status=/var/run/atrium/gpu-broker-status
stop_broker() {
    [ -n "$broker_pid" ] || return 0
    # The supervisor takes its service's jail down on the way out.
    kill "$broker_pid" 2>/dev/null || true
    waited=0
    while { kill -0 "$broker_pid" 2>/dev/null || jls -j "$broker_jail" jid >/dev/null 2>&1; } && [ "$waited" -lt 30 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    broker_pid=
}
# start_broker SERVICE_FILE KEPT_LOG: the old log is set aside as KEPT_LOG's
# predecessor would be, and the service is started from SERVICE_FILE alone.
# The one line added asks it to log who it serves, which a shipped system
# does not keep.
louder() {
    awk '/^\[capabilities\]$/ { print "[[exec.env]]\nkey   = \"ATRIUM_GPU_BROKER_LOG\"\nvalue = \"debug\"\n" } { print }' "$1"
}
start_broker() {
    install -d -o root -g wheel -m 0755 "$work/services"
    rm -f "$work/services"/*.toml
    louder "$1" >"$work/$broker_file.louder"
    grep -q '^key   = "ATRIUM_GPU_BROKER_LOG"$' "$work/$broker_file.louder" || gate_abort "the service file has no place for the log's level"
    install -o root -g wheel -m 0644 "$work/$broker_file.louder" "$work/services/$broker_file"
    rm -f "$broker_log" "$broker_status/drawing"
    daemon -f -p "$work/supervisor.pid" -o "$output/gpu-supervisor.log" "$kit/bin/atrium-portcullisd-bootstrap" \
        --services-dir "$work/services" --admin-socket "" </dev/null >/dev/null 2>&1 3>&-
    tries=0
    until [ -s "$work/supervisor.pid" ]; do
        tries=$((tries + 1))
        [ "$tries" -lt 10 ] || gate_abort "the service supervisor did not start"
        sleep 1
    done
    broker_pid=$(cat "$work/supervisor.pid")
    tries=0
    until grep -Fq 'gpu-brokerd: ready ' "$broker_log" 2>/dev/null &&
        grep -Fq 'gpu-brokerd: subscribed to portcullis-doors ' "$broker_log"; do
        tries=$((tries + 1))
        if [ "$tries" -ge 40 ] || ! kill -0 "$broker_pid" 2>/dev/null; then
            tail -20 "$output/gpu-supervisor.log" "$broker_log" /var/log/atrium/jaild.log 2>/dev/null || true
            gate_abort "the GPU broker's service did not start"
        fi
        sleep 1
    done
}
# What runs in the broker's jail: the uids there, one line.
broker_uids() {
    ps -J "$(jls -j "$broker_jail" jid 2>/dev/null)" -o uid= 2>/dev/null | sort -u | tr -d ' ' | tr '\n' ' ' | sed 's/ $//'
}
# in_broker PROGRAM [ARGS]: run one of the broker's jail's programs as the
# broker's user there. The driver's control node takes no other caller.
in_broker() { timeout 120 jexec -u _gpu-broker "$broker_jail" "$@"; }
jaild_restarted=0
finish() {
    status=$?
    trap - EXIT
    stop_broker 2>/dev/null || true
    # The jaild this gate started is its descendant, and timeout(1) waits
    # for every descendant: it ends with the gate.
    [ "$jaild_restarted" = 0 ] || service atrium-jaild stop >/dev/null 2>&1 || true
    for name in $started; do
        pkill -x "$name" 2>/dev/null || true
    done
    [ -z "$work" ] || rm -rf "$work"
    if [ "$ended" = 0 ]; then
        echo "  FAIL the gate stopped early with status $status"
        echo "ludus-jails: stopped early"
        exit 1
    fi
    exit "$status"
}
trap finish EXIT
# An abort has said why and printed the count; it is not an early stop.
gate_abort() {
    bad "$*"
    GATE_EXPECT=0
    ended=1
    gate_end || true
    exit 1
}
show=0
[ -x bin/frescod ] && [ "${LUDUS_GATE_SHOW:-0}" = 1 ] && show=1
# With LUDUS_GATE_LAUNCH=1 and bin/limend in the kit, a third game is then
# launched the ordinary way (`portcullis launch`) and gets its scene by
# asking limend, which runs as its own user (ludus.md §9.8).
launch=0
[ "$show" = 1 ] && [ -x bin/limend ] && [ "${LUDUS_GATE_LAUNCH:-0}" = 1 ] && launch=1
# With new-game/ in the kit, a project fresh from the SDK's game template
# with its level cooked, and the tree's portcullisd and its tests, that
# project is then put in a workspace and Run (ludus.md §9.37).
newgame=0
[ "$launch" = 1 ] && [ -d new-game ] && [ -x bin/portcullisd ] && [ -x bin/portcullisd-tests ] && [ -x bin/frescod-tests ] && newgame=1
# With LUDUS_GATE_SOUND=1 too, bin/lyrad and bin/choragusd in the kit and a
# sound device in the guest, the audio service runs for that game, and what
# reached the device is kept (LYRA_DUMP) for the host to judge.
# And with Artifex in the kit too, and the tools a workspace cooks a level
# with, the level of that project is opened in Artifex's Level view.
editor=0
[ "$newgame" = 1 ] && [ -x bin/artifex ] && [ -x bin/cargo-atrium ] && [ -x bin/ludus-cook ] && editor=1
sound=0
[ "$launch" = 1 ] && [ -x bin/lyrad ] && [ -x bin/choragusd ] && [ "${LUDUS_GATE_SOUND:-0}" = 1 ] && sound=1
# With LUDUS_GATE_DRIVER=atrium, and lib/libatrium_vk_icd.so,
# bin/aqueduct-gpu-host and bin/atrium-spv-compile in the kit, the workers
# draw with Atrium's own Vulkan driver in place of the packaged software
# one: the driver in the worker's bundle, the GPU broker on the system's
# socket, and an executor jail of its own for each worker. The executor is
# the driver's CPU backend, so this needs no GPU; every other check is the
# same, which is the point.
own=0
case ${LUDUS_GATE_DRIVER:-} in atrium | igpu)
    [ -f lib/libatrium_vk_icd.so ] && [ -x bin/aqueduct-gpu-host ] && [ -x bin/atrium-spv-compile ] && own=1 ;;
esac
# With LUDUS_GATE_DRIVER=igpu and a GPU under Atrium's kernel driver in the
# guest, the launched game's frames are drawn on that GPU, by an executor
# jail that holds a device descriptor the broker minted for it and has no
# GPU node of its own. The pair of games of the first stage still draw on
# the CPU backend, because the iGPU driver gives out one graphics queue at
# a time.
igpu=0
[ "$own" = 1 ] && [ "${LUDUS_GATE_DRIVER:-}" = igpu ] && [ "${LUDUS_GATE_LAUNCH:-0}" = 1 ] && [ -c /dev/atrium-gpu0 ] && igpu=1
# With the window manager and the Game Mode daemon in the kit too, the
# launched game is played once more full screen (game-mode.md §2.3).
mode=0
[ "$launch" = 1 ] && [ "${LUDUS_GATE_GAMEMODE:-0}" = 1 ] && [ -x bin/forum-wm ] && [ -x bin/forum-ctl ] &&
    [ -x bin/moderamend ] && [ -f 60-atrium-moderamend.toml ] && mode=1
# moderamend asks portcullisd which jails run, and portcullisd answers only a
# service whose manifest in services.d grants that; it is there before
# portcullisd starts.
[ "$mode" = 0 ] || {
    install -d -o root -g wheel -m 0755 /etc/atrium/services.d
    install -o root -g wheel -m 0644 60-atrium-moderamend.toml /etc/atrium/services.d/
}
# A pile of crates in the big play (LUDUS_GATE_BIG_CRATES=N with
# LUDUS_GATE_BIG_PLAY) is one more check: a batch drawn on the GPU.
pile=0
case ${LUDUS_GATE_BIG_CRATES:-} in
'') ;;
*[!0-9]* | 0* | ??????*) gate_abort "LUDUS_GATE_BIG_CRATES takes 1 to 10000, not $LUDUS_GATE_BIG_CRATES" ;;
*)
    [ "$LUDUS_GATE_BIG_CRATES" -le 10000 ] || gate_abort "LUDUS_GATE_BIG_CRATES takes 1 to 10000, not $LUDUS_GATE_BIG_CRATES"
    [ "$igpu" = 1 ] && [ -n "${LUDUS_GATE_BIG_PLAY:-}" ] ||
        gate_abort "LUDUS_GATE_BIG_CRATES needs the iGPU stage and LUDUS_GATE_BIG_PLAY"
    pile=1
    ;;
esac
# The yard's waver, fountain and toon ball in the big play
# (LUDUS_GATE_BIG_FIGURE=1 with LUDUS_GATE_BIG_PLAY) are three more checks:
# a clip played on the GPU, particles drawn there, and a model drawn by
# the title's own surface stage there.
figure=0
case ${LUDUS_GATE_BIG_FIGURE:-0} in
0) ;;
1)
    [ "$igpu" = 1 ] && [ -n "${LUDUS_GATE_BIG_PLAY:-}" ] ||
        gate_abort "LUDUS_GATE_BIG_FIGURE needs the iGPU stage and LUDUS_GATE_BIG_PLAY"
    [ -f bundle-figure/scene.ludus ] || gate_abort "LUDUS_GATE_BIG_FIGURE needs the kit's bundle-figure"
    figure=3
    ;;
*) gate_abort "LUDUS_GATE_BIG_FIGURE takes 0 or 1, not $LUDUS_GATE_BIG_FIGURE" ;;
esac
# The same yard lit by its lamp and its spot that casts shadows, with its
# steel orb (LUDUS_GATE_BIG_LIT=1 with LUDUS_GATE_BIG_FIGURE=1), is one
# more check: lights sorted into cells and a spot's shadow map on the GPU.
lit=0
case ${LUDUS_GATE_BIG_LIT:-0} in
0) ;;
1)
    [ "$figure" = 3 ] || gate_abort "LUDUS_GATE_BIG_LIT needs LUDUS_GATE_BIG_FIGURE=1"
    lit=1
    figure=4
    ;;
*) gate_abort "LUDUS_GATE_BIG_LIT takes 0 or 1, not $LUDUS_GATE_BIG_LIT" ;;
esac
# The renderer's own device tests, each file's as a jailed app that draws
# on the GPU through its door (LUDUS_GATE_FIXTURES=1, iGPU stage): a check
# for each line of the kit's fixtures.txt, which names a file of tests and
# how many it has.
fixtures=0
case ${LUDUS_GATE_FIXTURES:-0} in
0) ;;
1)
    [ "$igpu" = 1 ] || gate_abort "LUDUS_GATE_FIXTURES needs the iGPU stage"
    [ -s fixtures.txt ] || gate_abort "LUDUS_GATE_FIXTURES needs the kit's fixtures.txt"
    while read -r name tests; do
        case "$name" in *[!a-z]* | '') gate_abort "fixtures.txt names '$name'" ;; esac
        case "$tests" in *[!0-9]* | '' | 0*) gate_abort "fixtures.txt gives $name '$tests' tests" ;; esac
        [ -x "bin/ludus-fixture-$name" ] || gate_abort "the kit lacks bin/ludus-fixture-$name"
        fixtures=$((fixtures + 1))
    done <fixtures.txt
    [ "$fixtures" -ge 1 ] && [ "$fixtures" -le 8 ] || gate_abort "fixtures.txt has $fixtures lines"
    ;;
*) gate_abort "LUDUS_GATE_FIXTURES takes 0 or 1, not $LUDUS_GATE_FIXTURES" ;;
esac
# Or only some of the reference tests, several times, for a comparison of
# two arms (LUDUS_GATE_ONLY_RUNS=N with the kit's only.txt, which names
# them): the one file's check expects every run of every test to pass
# (LUDUS_GATE_ONLY_EXPECT=pass) or every one to fail (fail, the arm that
# shows the fault is still there to be fixed), and one more check finds
# the executor's own word for which arm it ran.
only=0
case ${LUDUS_GATE_ONLY_RUNS:-0} in
0) ;;
[1-9] | 10)
    [ "$fixtures" = 1 ] && [ "$(cut -d' ' -f1 fixtures.txt)" = reference ] ||
        gate_abort "LUDUS_GATE_ONLY_RUNS needs fixtures.txt to name the reference tests alone"
    [ -s only.txt ] && [ -x bin/ludus-fixture-only ] || gate_abort "LUDUS_GATE_ONLY_RUNS needs the kit's only.txt and bin/ludus-fixture-only"
    [ "$(sed -n 2p only.txt)" = "$LUDUS_GATE_ONLY_RUNS" ] || gate_abort "only.txt and LUDUS_GATE_ONLY_RUNS differ"
    case ${LUDUS_GATE_ONLY_EXPECT:-} in pass | fail) ;; *) gate_abort "LUDUS_GATE_ONLY_EXPECT takes pass or fail" ;; esac
    only=$LUDUS_GATE_ONLY_RUNS
    ;;
*) gate_abort "LUDUS_GATE_ONLY_RUNS takes 0 to 10, not $LUDUS_GATE_ONLY_RUNS" ;;
esac
# The runner of some tests is an app's entry in that comparison alone: a
# kit that holds it or its list for any other run is refused.
[ "$only" != 0 ] || { [ ! -e only.txt ] && [ ! -e bin/ludus-fixture-only ]; } ||
    gate_abort "the kit holds only.txt or bin/ludus-fixture-only, and this run is no comparison"
# The arm with the driver's export for discarding shaders turned off, for
# that comparison alone (LUDUS_GATE_NO_KILL_EXPORT=1): never a setting of
# a run that is to pass.
case ${LUDUS_GATE_NO_KILL_EXPORT:-0} in
0) ;;
1) [ "$only" != 0 ] && [ "$LUDUS_GATE_ONLY_EXPECT" = fail ] || gate_abort "LUDUS_GATE_NO_KILL_EXPORT is for an arm that expects its tests to fail" ;;
*) gate_abort "LUDUS_GATE_NO_KILL_EXPORT takes 0 or 1" ;;
esac
gate_begin ludus-jails $((11 + 5 * show + 10 * launch + 16 * newgame + 23 * editor + 2 * sound + newgame * sound + 4 * own + own * launch + 20 * igpu + 4 * mode + pile + figure + fixtures + (only != 0)))
display=/var/run/ludus-gate
limen_uid=65022

# A disposable guest that has the jail stack but was never given a desktop
# seat lacks the accounts and the directories the gate uses. The host driver
# says the guest is disposable; nothing is created otherwise.
if [ "${LUDUS_GATE_DISPOSABLE:-0}" = 1 ] && [ "$(id -u)" = 0 ]; then
    id atriumdev >/dev/null 2>&1 || pw useradd atriumdev -m -s /bin/sh -w no
    for account in _frescod:65010 _fresco-render:65011 _limen:$limen_uid _lyra:65016 _choragus:65017; do
        name=${account%:*} uid=${account#*:}
        pw groupshow "$name" >/dev/null 2>&1 || pw groupadd "$name" -g "$uid"
        id "$name" >/dev/null 2>&1 || pw useradd "$name" -u "$uid" -g "$name" -d /nonexistent -s /usr/sbin/nologin -w no
    done
    install -d -o root -g wheel -m 0755 /etc/atrium /etc/atrium/publishers
    # The person's own policy directory, as a seat's commissioning makes it.
    install -d -o root -g wheel -m 0755 /var/db/atrium
    install -d -o atriumdev -g "$(id -gn atriumdev)" -m 0700 /var/db/atrium/atriumdev
    [ -e /etc/atrium/policy.toml ] || install -o root -g wheel -m 0644 /dev/null /etc/atrium/policy.toml
    if [ "$own" = 1 ]; then
        # The GPU broker's jail is shown the GPU's control node by a devfs
        # ruleset of its own, and each app jail mounts a door of its own,
        # which jaild ties to the jail's name. An image older than those
        # gets the tree's jaild, its policy (keeping this guest's resource
        # switches) and its devfs rules, as a deploy would give it.
        for part in bin/atrium-jaild bin/atrium-portcullisd-bootstrap bin/atrium-gpu-brokerd bin/gpu-doors-probe; do
            [ -x "$kit/$part" ] || gate_abort "the kit lacks $part"
        done
        for part in jaild.policy.toml jaild-policy-merge.sh atrium.devfs.rules "$broker_file"; do
            [ -f "$kit/$part" ] || gate_abort "the kit lacks $part"
        done
        jp=/etc/atrium/jaild.policy.toml
        cp "$jp" "$kit/jaild.policy.before"
        sh "$kit/jaild-policy-merge.sh" "$kit/jaild.policy.toml" "$kit/jaild.policy.before" >"$kit/jaild.policy.new" 2>"$kit/jaild-policy-merge.log" ||
            gate_abort "the tree's jaild policy could not be merged with this guest's"
        grep -q '^own_door_dirs = \[' "$kit/jaild.policy.new" && grep -q "^jail_name = \"$broker_jail\"\$" "$kit/jaild.policy.new" ||
            gate_abort "the merged jaild policy lacks the doors or the broker's ruleset"
        install -d -o root -g wheel -m 0755 /usr/local/etc/atrium
        install -o root -g wheel -m 0644 "$kit/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
        sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >"$kit/devfs-rules.log" 2>&1 || true
        # Asked of the kernel: an unloaded ruleset hides nothing.
        devfs rule -s 38 show >"$kit/devfs-ruleset-38.txt" 2>&1 || true
        grep -Fq 'atrium-gpu[0-9]*ctl' "$kit/devfs-ruleset-38.txt" ||
            gate_abort "devfs ruleset 38 is not loaded in the kernel (see devfs-rules.log)"
        jaild_bin=$(command -v atrium-jaild || echo /usr/local/bin/atrium-jaild)
        service atrium-jaild stop >"$kit/restart-jaild.log" 2>&1 || true
        install -S -o root -g wheel -m 0644 "$kit/jaild.policy.new" "$jp"
        install -S -o root -g wheel -m 0755 "$kit/bin/atrium-jaild" "$jaild_bin"
        sysrc -q atrium_jaild_enable=YES >/dev/null
        jaild_restarted=1
        service atrium-jaild start >>"$kit/restart-jaild.log" 2>&1 || true
        sleep 2
        service atrium-jaild status >/dev/null 2>&1 || {
            tail -20 "$kit/restart-jaild.log" /var/log/atrium/jaild.log 2>/dev/null || true
            gate_abort "the tree's jaild did not start on the merged policy"
        }
        # What this run's jaild is and is held to, kept with the evidence.
        echo "LUDUS_GATE jaild md5 $(md5 -q "$jaild_bin") policy md5 $(md5 -q "$jp") $(grep '^own_door_dirs' "$jp")"
    fi
    # Installed but not started at boot: start the stack in its order.
    for service in atrium-jaild atrium-volumes atrium-portcullisd-daemon; do
        [ -x "/usr/local/etc/rc.d/$service" ] || continue
        service "$service" status >/dev/null 2>&1 && continue
        sysrc -q "$(printf %s "$service" | tr - _)_enable=YES" >/dev/null
        service "$service" start >"$kit/start-$service.log" 2>&1 || true
        sleep 2
    done
    # For a display run, a headless compositor that draws the desktop to a
    # picture: its client socket where app jails mount it, the rest in a
    # root-only directory. Root stands in for Limen at its activation socket.
    if [ "$show" = 1 ] && ! pgrep -x frescod >/dev/null 2>&1; then
        # Root-only, but for limend's user when the launch stage runs: it
        # may pass through to the activation socket and to nothing else.
        install -d -o root -g wheel -m "$((700 + 11 * launch))" "$display"
        install -d -o root -g wheel -m 0755 /atrium /atrium/sockets /atrium/sockets/fresco
        rm -f /atrium/sockets/fresco/fresco.sock "$display"/*.sock "$display"/screen*.png
        install -d -o root -g wheel -m 0755 /var/run/atrium/fresco-gamemode
        # Each client has a renderer of its own, as an installed system's
        # do: numbers a client gives its textures are then its own.
        (cd "$display" && env FRESCOD_SPLIT=1 FRESCOD_RENDERER=compute \
            FRESCOD_RENDERER_LAUNCHER=unconfined FRESCOD_RENDERER_BIN="$kit/bin/fresco-renderer" \
            FRESCOD_HEADLESS_PNG="$display/screen" \
            FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK="$display/wm.sock" \
            FRESCOD_ACTIVATION_SOCK="$display/activation.sock" FRESCOD_INPUT_SOCK="$display/inject.sock" FRESCOD_DEV_CAPS=all \
            FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_SLOT_UIDS=0,$limen_uid FRESCOD_START_TRACE=1 \
            FRESCOD_GAMEMODE_SOCK=/var/run/atrium/fresco-gamemode/fresco-gamemode.sock FRESCOD_PEER_MODERAMEN_UID=65059 \
            FRESCOD_SEAT=/atrium/sockets/ostiarius/active-session \
            daemon -f -o "$display/frescod.log" "$kit/bin/frescod" </dev/null >/dev/null 2>&1 3>&-)
        started="$started frescod"
        waited=0
        while [ ! -S /atrium/sockets/fresco/fresco.sock ] && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        chmod 666 /atrium/sockets/fresco/fresco.sock 2>/dev/null || true
        [ "$launch" = 0 ] || chmod 666 "$display/activation.sock" 2>/dev/null || true
        PORTCULLISD_FRESCO_ACTIVATION="$display/activation.sock"
        export PORTCULLISD_FRESCO_ACTIVATION
    fi
    # The app launch broker, where a seat's commissioning would have it
    # running, with this guest's one person as the seat's session.
    install -d -o root -g wheel -m 0755 /atrium /atrium/sockets /atrium/sockets/portcullis \
        /atrium/sockets/forum-status /atrium/sockets/ostiarius /var/log/atrium
    printf 'atriumdev\n' >/atrium/sockets/ostiarius/active-session
    if ! pgrep -x portcullisd >/dev/null 2>&1; then
        rm -f /atrium/sockets/portcullis/portcullis.sock
        # Detached from this shell's descriptors, or the session that ran the
        # gate would not end while the broker lives.
        # The kit's own, when it brings one: a guest image older than a
        # worker rule's descriptors would refuse the executor its device.
        launch_broker=/usr/local/bin/portcullisd
        [ ! -x "$kit/bin/portcullisd" ] || launch_broker=$kit/bin/portcullisd
        daemon -f -o /var/log/atrium/portcullisd-ludus.log "$launch_broker" </dev/null >/dev/null 2>&1 3>&-
        started="$started portcullisd"
        waited=0
        while [ ! -S /atrium/sockets/portcullis/portcullis.sock ] && [ "$waited" -lt 20 ]; do
            sleep 1
            waited=$((waited + 1))
        done
    fi
fi

# What this guest has, before anything is required of it: one run on a
# guest that is not commissioned should still say everything it lacks.
lacks=
need() { if ! eval "$2" >/dev/null 2>&1; then lacks="$lacks $1"; fi; }
need root 'test "$(id -u)" = 0'
need portcullis 'command -v portcullis'
need opifex 'command -v opifex'
need portcullisd-daemon 'service atrium-portcullisd-daemon status'
need launch-broker 'test -S /atrium/sockets/portcullis/portcullis.sock && pgrep -x portcullisd'
need jaild 'service atrium-jaild status'
need volumes 'service atrium-volumes status'
need racct 'test "$(sysctl -n kern.racct.enable)" = 1'
need user-atriumdev 'id -u atriumdev'
need user-_frescod 'test "$(id -u _frescod)" = 65010'
need user-_fresco-render 'test "$(id -u _fresco-render)" = 65011'
need policy 'test -f /etc/atrium/policy.toml'
need publishers 'test -d /etc/atrium/publishers'
# Without it jaild refuses every jail that has a memory limit.
need allow_rctl "awk '/^\\[/ { on = \$0 == \"[resource_control]\" } on && /^allow_rctl *= *true/ { found = 1 } END { exit !found }' /etc/atrium/jaild.policy.toml"
need openssl 'command -v openssl'
need vulkan-loader 'test -f /usr/local/lib/libvulkan.so.1'
[ "$own" = 1 ] || need software-vulkan 'ls /usr/local/share/vulkan/icd.d/lvp_icd.*.json'
# frescod's "system-sans" (scripts/vm-fonts.sh, vm_install_ui_font).
[ "$show" = 0 ] || need interface-font 'ls /usr/local/share/fonts/ibm-plex/*.ttf || ls /usr/share/fonts/atrium/ibm-plex/*.ttf'
[ "$show" = 0 ] || need compositor 'test -S /atrium/sockets/fresco/fresco.sock && test -S "$display/activation.sock" && pgrep -x frescod'
for name in ludus-worker ludus-yard ludus-gate-host; do
    need "kit-$name" "file bin/$name | grep -E 'ELF 64-bit LSB.*FreeBSD'"
done
{ uname -a; freebsd-version -u; id; pgrep -lf 'portcullisd|jaild|frescod|volumes' || true
  for s in atrium-jaild atrium-volumes atrium-portcullisd-daemon; do service "$s" status 2>&1 || true; done
  df -h / 2>&1 || true; sysrc -a 2>&1 | grep -i atrium || true; tail -5 "$kit"/start-*.log 2>&1 || true
  ls -la /etc/atrium 2>&1 || true; ls /usr/local/bin 2>&1 | head -80; } >"$kit/inventory.txt" 2>&1 || true
[ -z "$lacks" ] || gate_abort "the guest is not ready for the jail gate; it lacks:$lacks (see $kit/inventory.txt)"
ok "commissioned guest: Portcullis, jaild, Opifex, RACCT, the users, a software Vulkan and the kit"

output=$(mktemp -d /root/ludus-jail-gate.XXXXXXXX)
# What the run's jaild was given, kept with the evidence.
for kept in jaild.policy.new devfs-ruleset-38.txt devfs-rules.log restart-jaild.log jaild-policy-merge.log; do
    [ ! -f "$kit/$kept" ] || cp "$kit/$kept" "$output/" 2>/dev/null || true
done
echo "LUDUS_JAIL_EVIDENCE=$output"
mkdir -m 700 "$output/install"
work=$(mktemp -d /root/ludus-jail-install.XXXXXXXX)
umask 022

# A development publisher that exists only on this disposable guest.
private_key=/root/atrium-ludus-gate-publisher.pem
publisher=/etc/atrium/publishers/atrium-ludus-gate.pem
test ! -L "$private_key" || gate_abort "private key symlink"
test ! -L "$publisher" || gate_abort "publisher symlink"
if [ ! -e "$private_key" ]; then
    test ! -e "$publisher" || gate_abort "publisher has no matching private key"
    (umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$work/publisher.key")
    install -m 0600 -o root -g wheel "$work/publisher.key" "$private_key"
fi
openssl ec -in "$private_key" -pubout -out "$work/public.pem" 2>/dev/null
[ -e "$publisher" ] || install -m 0644 -o root -g wheel "$work/public.pem" "$publisher"
cmp "$publisher" "$work/public.pem" || gate_abort "publisher does not match the private key"
ok "restricted signer and matching root-owned public key"

worker=org.atrium.ludus.worker
game_a=org.atrium.ludus.yard-a
game_b=org.atrium.ludus.yard-b

# rctl's pcpu limit does not slow a process over its share, it stops it for
# a second at a time. The packaged software driver draws on every processor
# inside the worker, so there the worker's share is the whole machine. With
# Atrium's driver the drawing is the executor's, which sizes its threads to
# the share its manifest states; the worker then needs one processor.
draw_cpu=${LUDUS_GATE_DRAW_CPU:-$(( $(sysctl -n hw.ncpu) * 100 ))}
executor_cpu=${LUDUS_GATE_EXECUTOR_CPU:-200}
[ "$own" = 0 ] || draw_cpu=${LUDUS_GATE_DRAW_CPU:-100}
manifest() { # tree id name entry memory [graphics]
    cat >"$1/atrium.toml" <<MANIFEST
[app]
id = "$2"
name = "$3"
version = "1"
entry = "bin/$4"

[resources]
memory = "$5"
cpu = ${7:-100}
MANIFEST
    [ -z "${6:-}" ] || printf '\n[capabilities]\ngraphics = "%s"\n' "$6" >>"$1/atrium.toml"
}
seal() { # tree id entry kit-binary
    portcullis launch --dry-run "$1" >"$output/install/$2-jail-config.txt"
    opifex pack "$1" --sign "$private_key" >"$output/install/$2-pack.txt" 2>&1
    opifex install "$1" >"$output/install/$2-install.txt" 2>&1 ||
        gate_abort "opifex would not install $2: $(tail -1 "$output/install/$2-install.txt")"
    test -s "/var/lib/atrium/apps/$2/content.index"
    cmp "/var/lib/atrium/apps/$2/bin/$3" "$kit/bin/$4"
}

# The worker's bundle: the program, its shaders, a scratch directory, and
# the software Vulkan with everything it loads from /usr/local, since the
# jail sees no /usr/local but its own.
tree=$work/$worker
install -d -m 0755 "$tree/bin" "$tree/shaders" "$tree/tmp" "$tree/lib" "$tree/usr/local/share/vulkan/icd.d"
install -m 0755 bin/ludus-worker "$tree/bin/ludus-worker"
install -m 0644 shaders/*.spv "$tree/shaders/"
# ludus-jail-gate.sh exercises the Road 2 Vulkan ICD (software / atrium-vk-icd)
# and Gate 1.2 ISA cache path; FreeBSD ludus-worker now defaults to native.
printf 'vulkan\n' >"$tree/backend"
# For a measurement only: the worker reads frames back both ways by turns
# and says how long each took.
[ "${LUDUS_GATE_READBACK_COMPARE:-0}" != 1 ] || : >"$tree/readback-compare"
# With LUDUS_GATE_DIRECT_MAP=1 (iGPU only) the worker maps host-visible
# memory from its executor's BO, and so does the executor's bundle below.
[ "${LUDUS_GATE_DIRECT_MAP:-0}" != 1 ] || : >"$tree/direct-map"
# For a measurement of where the scene pass's time goes
# (LUDUS_GATE_SCENE_PROBE=1, with a big play and LUDUS_GATE_READBACK_COMPARE=2):
# the big play's worker, known by its extent, draws with parts of its
# stages left out in turn and says each one's time. Its pictures are
# wrong on purpose; the other plays' workers draw as usual.
case ${LUDUS_GATE_SCENE_PROBE:-0} in
0) ;;
1)
    [ -n "${LUDUS_GATE_BIG_PLAY:-}" ] && [ "${LUDUS_GATE_READBACK_COMPARE:-0}" = 2 ] ||
        gate_abort "LUDUS_GATE_SCENE_PROBE needs LUDUS_GATE_BIG_PLAY and LUDUS_GATE_READBACK_COMPARE=2"
    case $LUDUS_GATE_BIG_PLAY in *[!0-9x]*) gate_abort "LUDUS_GATE_BIG_PLAY takes WIDTHxHEIGHT" ;; esac
    cp -R shaders/probe "$tree/shaders/probe" || gate_abort "the kit has no stages to probe with"
    echo "$LUDUS_GATE_BIG_PLAY" >"$tree/scene-probe"
    ;;
*) gate_abort "LUDUS_GATE_SCENE_PROBE takes 0 or 1" ;;
esac
# Or, with 2: frames read back as shown only, and the parts of handing each
# to the compositor timed (copies, the write, the wait for its answer).
[ "${LUDUS_GATE_READBACK_COMPARE:-0}" != 2 ] || echo hand-over >"$tree/readback-compare"
# And with LUDUS_GATE_SHADOW_SIDE=N beside it, a shadow map of N texels a
# side in place of the usual 4096.
case ${LUDUS_GATE_SHADOW_SIDE:-} in
'') ;;
512 | 1024 | 2048 | 4096)
    [ "${LUDUS_GATE_READBACK_COMPARE:-0}" = 2 ] || gate_abort "LUDUS_GATE_SHADOW_SIDE goes with LUDUS_GATE_READBACK_COMPARE=2"
    echo "hand-over $LUDUS_GATE_SHADOW_SIDE" >"$tree/readback-compare"
    ;;
*) gate_abort "LUDUS_GATE_SHADOW_SIDE is 512, 1024, 2048 or 4096" ;;
esac
if [ "$own" = 1 ]; then
    driver=$kit/lib/libatrium_vk_icd.so
    driver_name=atrium_icd.json
else
    driver_manifest=$(ls /usr/local/share/vulkan/icd.d/lvp_icd.*.json | head -1)
    driver=$(sed -n 's/.*"library_path"[^"]*"\([^"]*\)".*/\1/p' "$driver_manifest")
    case "$driver" in /*) ;; *) driver=/usr/local/lib/$(basename "$driver");; esac
    driver_name=lvp_icd.json
fi
test -f "$driver" || gate_abort "the Vulkan driver $driver is missing"
# What the driver needs at run time, kept for a run that cannot load it.
ldd "$driver" >"$output/install/driver-needs.txt" 2>&1 || true
install -m 0444 /usr/local/lib/libvulkan.so.1 "$driver" "$tree/lib/"
for lib in $(ldd -f '%p\n' /usr/local/lib/libvulkan.so.1 "$driver" | grep '^/usr/local/' | sort -u); do
    install -m 0444 "$lib" "$tree/lib/"
done
printf '{"file_format_version": "1.0.0", "ICD": {"library_path": "/lib/%s", "api_version": "1.3.0"}}\n' \
    "$(basename "$driver")" >"$tree/usr/local/share/vulkan/icd.d/$driver_name"
du -sk "$tree" >"$output/install/worker-bundle-size.txt"
ls -l "$tree/lib" >"$output/install/worker-bundle-libs.txt"
# On our own driver the worker's only way to a GPU is the driver's socket
# to the broker; with the software one it has no graphics capability at all.
worker_graphics=
[ "$own" = 0 ] || worker_graphics=vulkan-socket
manifest "$tree" "$worker" "Ludus scene worker" ludus-worker 2048M "$worker_graphics" "$draw_cpu"
seal "$tree" "$worker" ludus-worker ludus-worker

gpu=org.atrium.aqueduct.gpu
gpu_direct=org.atrium.aqueduct.gpu-direct
if [ "$own" = 1 ]; then
    # The executor each client of the broker gets: the driver's host
    # program under its worker name, with the shader compiler beside it.
    tree=$work/$gpu
    install -d -m 0755 "$tree/bin"
    install -m 0755 bin/aqueduct-gpu-host "$tree/bin/aqueduct-gpu-worker"
    install -m 0755 bin/atrium-spv-compile "$tree/bin/atrium-spv-compile"
    manifest "$tree" "$gpu" "GPU executor (one per app)" aqueduct-gpu-worker 1G "" "$executor_cpu"
    # Opifex installs no program a manifest does not name.
    awk '{ print } /^entry = / { print "commands = [\"bin/atrium-spv-compile\"]" }' "$tree/atrium.toml" >"$tree/atrium.toml.new" &&
        mv "$tree/atrium.toml.new" "$tree/atrium.toml"
    printf '\n[resources.pool]\nweight = 1.0\nfloor = "64M"\n' >>"$tree/atrium.toml"
    # The CPU executor starts its shader compiler as a child, which the
    # system call filter's default class refuses. Its own class,
    # gpu-executor, allows that and nothing else beyond a renderer's; it is
    # a restricted class, so the bundle needs the system's grant.
    filtered=0
    sysctl -n security.jail.sysfil_enabled >/dev/null 2>&1 && filtered=1
    kldstat -q -m sysfil 2>/dev/null && filtered=1
    [ "${LUDUS_GATE_DRIVER:-}" != igpu ] || filtered=1
    [ "$filtered" = 0 ] || grep -q '^\[sysfil\.profiles\.gpu-executor\]' /etc/atrium/jaild.policy.toml ||
        gate_abort "this guest's jaild policy has no gpu-executor class"
    [ "$filtered" = 0 ] || printf '\n[capabilities]\nsyscalls = "gpu-executor"\n' >>"$tree/atrium.toml"
    seal "$tree" "$gpu" aqueduct-gpu-worker aqueduct-gpu-host
    [ "$filtered" = 0 ] || portcullis policy grant --system "$gpu" </dev/null >"$output/install/$gpu-grant.txt" 2>&1 ||
        gate_abort "the system grant of $gpu failed: $(tail -1 "$output/install/$gpu-grant.txt")"
    cmp "/var/lib/atrium/apps/$gpu/bin/atrium-spv-compile" "$kit/bin/atrium-spv-compile" ||
        gate_abort "the installed shader compiler is not the kit's"
    if [ "${LUDUS_GATE_DISPOSABLE:-}" = 1 ]; then
        # An image older than gpu-brokerd has the same ids under the old
        # broker's name: renamed, as scripts/aqueduct-gpu-bundle.sh does.
        if pw groupshow _aqueduct-gpu >/dev/null 2>&1 && ! pw groupshow _gpu-broker >/dev/null 2>&1; then
            pw groupmod _aqueduct-gpu -n _gpu-broker
        fi
        pw groupshow _gpu-broker >/dev/null 2>&1 || pw groupadd _gpu-broker -g 65014
        if id _aqueduct-gpu >/dev/null 2>&1 && ! id _gpu-broker >/dev/null 2>&1; then
            pw usermod _aqueduct-gpu -l _gpu-broker -g _gpu-broker
        fi
        id _gpu-broker >/dev/null 2>&1 ||
            pw useradd _gpu-broker -u 65014 -g _gpu-broker -d /nonexistent -s /usr/sbin/nologin
        if id _aqueduct-gpu-app >/dev/null 2>&1; then
            pw usermod _aqueduct-gpu-app -g _gpu-broker
        else
            pw useradd _aqueduct-gpu-app -u 65015 -g _gpu-broker -d /nonexistent -s /usr/sbin/nologin
        fi
    fi
    if [ "$igpu" = 1 ]; then
        # The executor that drives the GPU: the same host program under the
        # name that takes its device at fd 3. It asks for no capability.
        tree=$work/$gpu_direct
        install -d -m 0755 "$tree/bin"
        install -m 0755 bin/aqueduct-gpu-host "$tree/bin/aqueduct-gpu-direct-worker"
        [ "${LUDUS_GATE_DIRECT_MAP:-0}" != 1 ] || : >"$tree/direct-map"
        [ "${LUDUS_GATE_NO_KILL_EXPORT:-0}" != 1 ] || : >"$tree/no-kill-export"
        manifest "$tree" "$gpu_direct" "GPU executor on the device (one per app)" aqueduct-gpu-direct-worker 1G "" 100
        printf '\n[resources.pool]\nweight = 1.0\nfloor = "64M"\n' >>"$tree/atrium.toml"
        # Its system call class: a renderer's, and the GPU client's ioctls.
        grep -q '^\[sysfil\.profiles\.gpu-device-executor\]' /etc/atrium/jaild.policy.toml ||
            gate_abort "this guest's jaild policy has no gpu-device-executor class"
        printf '\n[capabilities]\nsyscalls = "gpu-device-executor"\n' >>"$tree/atrium.toml"
        seal "$tree" "$gpu_direct" aqueduct-gpu-direct-worker aqueduct-gpu-host
        # A restricted class: the system's grant, for this bundle alone.
        portcullis policy grant --system "$gpu_direct" </dev/null >"$output/install/$gpu_direct-grant.txt" 2>&1 ||
            gate_abort "the system grant of $gpu_direct failed: $(tail -1 "$output/install/$gpu_direct-grant.txt")"
    fi
    [ "$(id -u _gpu-broker 2>/dev/null)" = 65014 ] && [ "$(id -u _aqueduct-gpu-app 2>/dev/null)" = 65015 ] ||
        gate_abort "the guest lacks the GPU broker's users"
fi

# Two games from the same cooked yard. A plays until it is killed; B holds
# right for a second and a half and stops after 300 frames.
for role in a b; do
    eval "id=\$game_$role"
    tree=$work/$id
    install -d -m 0755 "$tree/bin"
    install -m 0755 bin/ludus-yard "$tree/bin/yard"
    cp -R bundle/assets "$tree/assets"
    install -m 0644 bundle/scene.ludus "$tree/scene.ludus"
    graphics=
    if [ "$show" = 1 ]; then
        # Each game has a window of its own. Both hold at frame 120 for the
        # screen to be kept; no script presses a button, the supervisor's
        # key at the compositor is the only input.
        graphics=fresco-socket
        if [ "$role" = a ]; then
            printf '320 180 40 60\n' >"$tree/window"
            printf '0 hold\n120 hold\n100000000 end\n' >"$tree/autoplay"
        else
            printf '320 180 440 60\n' >"$tree/window"
            printf '0 hold\n120 hold\n299 hold\n300 end\n' >"$tree/autoplay"
        fi
    elif [ "$role" = a ]; then
        printf '0 hold\n100000000 end\n' >"$tree/autoplay"
    else
        printf '0 hold\n60 press right\n150 release right\n300 end\n' >"$tree/autoplay"
    fi
    manifest "$tree" "$id" "Ludus yard $role" yard 256M "$graphics"
    seal "$tree" "$id" yard ludus-yard
done
ok "signed worker and two signed games installed, entries matching the kit"

policy=/etc/atrium/policy.toml
test ! -L "$policy" || gate_abort "system policy symlink"
if ! grep -q "^\[workers\.\"$worker\"\]" "$policy"; then
    cp "$policy" "$work/policy"
    cat >>"$work/policy" <<POLICY

[workers."$worker"]
callers = ["_frescod"]
run_as = "_fresco-render"
concurrent = 2
POLICY
    install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
fi
if [ "$own" = 1 ]; then
    if ! grep -q "^\[workers\.\"$gpu\"\]" "$policy"; then
        cp "$policy" "$work/policy"
        cat >>"$work/policy" <<POLICY

[workers."$gpu"]
callers = ["_gpu-broker"]
run_as = "_aqueduct-gpu-app"
concurrent = 64
POLICY
        install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
    fi
    if [ "$igpu" = 1 ] && ! grep -q "^\[workers\.\"$gpu_direct\"\]" "$policy"; then
        cp "$policy" "$work/policy"
        cat >>"$work/policy" <<POLICY

[workers."$gpu_direct"]
callers = ["_gpu-broker"]
run_as = "_aqueduct-gpu-app"
concurrent = 64
descriptors = 2
POLICY
        install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
    fi
    # A rule that names another broker would refuse this one every executor.
    for rule in "$gpu" $([ "$igpu" = 0 ] || echo "$gpu_direct"); do
        awk -v rule="[workers.\"$rule\"]" '$0 == rule { on = 1; next } /^\[/ { on = 0 }
            on && /^[ \t]*callers[ \t]*=[ \t]*\["_gpu-broker"\]/ { found = 1 } END { exit !found }' "$policy" ||
            gate_abort "the worker rule of $rule does not name _gpu-broker as its caller"
    done
    # The broker, installed as scripts/aqueduct-gpu-bundle.sh does: the
    # program where its service file names it, its jail's mount points, the
    # directories of its control sockets, its store for shipped shaders.
    install -o root -g wheel -m 0755 bin/atrium-gpu-brokerd /usr/local/bin/atrium-gpu-brokerd
    install -o root -g wheel -m 0755 bin/gpu-doors-probe /usr/local/bin/atrium-gpu-doors-probe
    bj=/var/lib/atrium/jails/gpu-broker
    shader_cache=/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache
    install -d -o root -g wheel -m 0755 "$bj" "$bj/dev" "$bj/libexec" "$bj/lib" "$bj/usr" "$bj/usr/lib" "$bj/usr/local" \
        "$bj/usr/local/bin" "$bj/atrium" "$bj/atrium/sockets" "$bj/var" "$bj/var/cache" "$bj/var/cache/shaders" \
        "$bj/var/db" "$bj/var/db/atrium" "$bj/var/run" "$bj/var/run/atrium"
    for plane in compositor moderamen memfed status; do
        install -d -o root -g wheel -m 0755 "$bj/var/run/atrium/gpu-broker-$plane"
        install -d -o _gpu-broker -g _gpu-broker -m 0755 "/var/run/atrium/gpu-broker-$plane"
    done
    install -d -o root -g wheel -m 0755 /var/lib/atrium/storage /var/lib/atrium/storage/jails /var/lib/atrium/storage/jails/atrium-gpu-broker
    test ! -L "$shader_cache" || gate_abort "shader cache root is a symlink"
    install -d -o _gpu-broker -g _gpu-broker -m 0700 "$shader_cache"
    # portcullisd answers the broker who a door's jail belongs to only
    # because this manifest, where the system's services are, grants it.
    install -d -o root -g wheel -m 0755 /etc/atrium/services.d
    install -o root -g wheel -m 0644 "$kit/$broker_file" /etc/atrium/services.d/
    # The two games of the first stage draw at once, which the GPU's one
    # graphics queue does not take: for them the broker's jail is given the
    # plain jail ruleset, which shows it no GPU, and a broker that finds
    # none draws on the CPU executor. With no GPU in the guest the shipped
    # file gives the same, and is used as it is.
    if [ "$igpu" = 1 ]; then
        sed 's|^devfs_ruleset = 38 .*|devfs_ruleset = 4|' "$kit/$broker_file" >"$work/$broker_file"
        grep -q '^devfs_ruleset = 4$' "$work/$broker_file" || gate_abort "the service file's ruleset is not where the gate expects it"
    else
        cp "$kit/$broker_file" "$work/$broker_file"
    fi
    start_broker "$work/$broker_file"
    check "the GPU broker is a service in its own jail, as its own user, has the doors, and says it found no GPU" \
        "65014 1 1" "$(broker_uids) $(grep -c 'gpu-brokerd: subscribed to portcullis-doors (aqueduct-gpu, ' "$broker_log" | awk '{ print ($1 >= 1) }') $(grep -c '^gpu: proven_gpus=0 total_gpus=0 ' "$broker_status/drawing" 2>/dev/null || true)"
fi
if [ "$own" = 1 ]; then
    # A worker has nobody to prompt, so its one capability, the driver's
    # socket, is granted by the system, as an installer would for a
    # headless component.
    portcullis policy grant --system "$worker" </dev/null >"$output/install/$worker-grant.txt" 2>&1 ||
        gate_abort "the system grant of $worker failed: $(tail -1 "$output/install/$worker-grant.txt")"
fi
check "the worker is authorised once, for the compositor's user" 1 "$(grep -c "^\[workers\.\"$worker\"\]" "$policy")"
group=$(id -gn atriumdev)
for app in "$game_a" "$game_b"; do
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/portcullis policy grant "$app" </dev/null >"$output/install/$app-grant.txt" 2>&1 ||
        gate_abort "the person's grant of $app failed: $(tail -1 "$output/install/$app-grant.txt")"
done
ps -axo jid,uid,ruid,ucomm >"$output/processes-before.txt"
check "no scene worker runs before the gate" 0 "$(awk '$4 == "ludus-worker"' "$output/processes-before.txt" | wc -l | tr -d ' ')"

rc=0
if [ "$show" = 1 ]; then
    LUDUS_GATE_DISPLAY=$display
    export LUDUS_GATE_DISPLAY
fi
bin/ludus-gate-host "$output/run" >"$output/supervisor.txt" 2>"$output/supervisor.err" || rc=$?
cat "$output/supervisor.txt"
cp /var/log/atrium/portcullisd-ludus.log /var/log/atrium/jaild.log "$output/" 2>/dev/null || true
[ "$rc" = 0 ] || {
    tail -20 "$output/supervisor.err"
    tail -5 "$output"/run/*.log 2>/dev/null || true
    tail -30 /var/log/atrium/portcullisd-ludus.log 2>/dev/null || true
    tail -15 /var/log/atrium/jaild.log 2>/dev/null || true
    [ "$show" = 0 ] || tail -30 "$display/frescod.log" 2>/dev/null || true
}
[ "$show" = 0 ] || cp "$display/frescod.log" "$output/" 2>/dev/null || true
said() { grep -c "^LUDUS_GATE $1" "$output/supervisor.txt" || true; }
check "both workers started in jails and say what they draw with" 1 "$(said 'workers ready')"
check "four distinct jails, the expected users, a memory ceiling each" 1 "$(said 'four jails attested')"
check "the first game was killed in mid-game" 1 "$(said 'game a killed')"
check "the second game finished with the right result" 1 "$(said 'game b finished correctly')"
check "every jail is gone afterwards" 1 "$(said 'all four jails are gone')"
# A supervisor that stopped early has let go of its four jails without
# seeing them go. They go when portcullisd reaps them; any still here after
# a while is emptied, so that nothing of a failed first stage plays on
# under the stages that follow, and what was left is kept.
if [ "$(said 'all four jails are gone')" != 1 ]; then
    waited=0
    while jls name | grep -Eq 'org[-_.]atrium[-_.]ludus' && [ "$waited" -lt 30 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    jls jid name | awk '$2 ~ /org[-_.]atrium[-_.]ludus/' >"$output/jails-left.txt" 2>&1 || true
    while read -r jid name; do
        echo "  left behind by the first stage, emptied: $name"
        pkill -9 -j "$jid" || true
    done <"$output/jails-left.txt"
fi
if [ "$show" = 1 ]; then
    check "each scene was bound into its game's window" 1 "$(said 'both scenes bound')"
    check "a click in the second game's scene told it which crate, and the key after it came the same way" 1 "$(said 'the second game was told of a click in its scene')"
    check "a key was pressed at the compositor for the second game" 1 "$(said 'a key was pressed')"
    check "the screen was kept with both games showing" 1 "$(ls "$output/run/screen-both.png" 2>/dev/null | wc -l | tr -d ' ')"
    check "the screen was kept after one game was killed" 1 "$(ls "$output/run/screen-after.png" 2>/dev/null | wc -l | tr -d ' ')"
fi

# The ordinary way. No supervisor: limend, as its own user, starts the
# worker for a game the person launched, and the game asks it for its scene.
if [ "$igpu" = 1 ]; then
    # The rule that lets the broker pass the device (fd 3) and persistent shader
    # cache dirfd (fd 4): upgrade any stale descriptors line in place.
    if ! awk -v rule="[workers.\"$gpu_direct\"]" '$0 == rule { on = 1; next } /^\[/ { on = 0 } on && /^[ \t]*descriptors[ \t]*=[ \t]*2[ \t]*$/ { found = 1 } END { exit !found }' "$policy"; then
        awk -v rule="[workers.\"$gpu_direct\"]" '
            $0 == rule { on = 1; saw = 0; blanks = ""; print; next }
            on && /^\[/ { if (!saw) print "descriptors = 2"; printf "%s", blanks; blanks = ""; on = 0 }
            on && /^[ \t]*$/ { blanks = blanks $0 "\n"; next }
            on && /^[ \t]*descriptors[ \t]*=/ { printf "%s", blanks; blanks = ""; print "descriptors = 2"; saw = 1; next }
            on { printf "%s", blanks; blanks = ""; print; next }
            { print }
            END { if (on) { if (!saw) print "descriptors = 2"; printf "%s", blanks } }
        ' "$policy" >"$work/policy"
        install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
    fi
    awk -v rule="[workers.\"$gpu_direct\"]" '
        $0 == rule { on = 1; print; next }
        on && /^\[/ { exit }
        on { print }
    ' "$policy" >"$output/igpu-rule.txt"
    grep -Eq '^[ \t]*descriptors[ \t]*=[ \t]*2[ \t]*$' "$output/igpu-rule.txt" || gate_abort "the executor's worker rule does not allow the device and cache descriptors"
    # From here the driver's socket is served for the GPU, by the broker
    # as a system ships it: the service file unchanged, nothing set. It
    # finds the GPU itself, at the control node its jail's devfs ruleset
    # shows it; the host's node stays root's. It still starts every
    # executor as a jail through Portcullis, mints a device descriptor for
    # each client and passes it into the jail. No other jail has a GPU
    # node: not the game's, the worker's or the executor's.
    [ -c /dev/atrium-gpu0ctl ] || gate_abort "the GPU driver has no control node (/dev/atrium-gpu0ctl)"
    stop_broker
    cp "$broker_log" "$output/gpu-broker.log" 2>/dev/null || true
    # The checks that mint a descriptor themselves do it where the broker
    # does, as its user in its jail, which has no /usr/bin of its own.
    for probe in gpu-mint-exec si-privreg si-quota; do
        install -o root -g wheel -m 0755 "bin/$probe" "/usr/local/bin/ludus-gate-$probe"
    done
    install -o root -g wheel -m 0755 /usr/bin/true /usr/local/bin/ludus-gate-true
    igpu_broker_uid=65014
    start_broker "$kit/$broker_file"
    {
        echo "host: $(stat -f '%Su %Sg %Lp' /dev/atrium-gpu0ctl 2>&1)"
        echo "broker's jail: $(stat -f '%u %Lp' "$bj/dev/atrium-gpu0ctl" 2>&1)"
        echo "client node in the broker's jail: $(ls "$bj/dev" | grep -c '^atrium-gpu0$')"
        ls -l "$bj/dev"
    } >"$output/igpu-nodes.txt" 2>&1 || true
    check "the shipped service file, with nothing set but its log's level, put the broker on the GPU: in its jail, as its own user" \
        "same 65014 1 1" "$(if louder "$kit/$broker_file" | cmp -s - "$work/services/$broker_file"; then echo same; else echo differs; fi) $(broker_uids) $(grep -c 'gpu-brokerd: attached /dev/atrium-gpu0ctl .* proven=true' "$broker_log") $(grep -c '^gpu: unit=0 .* proven=true ' "$broker_status/drawing" 2>/dev/null || true)"
    check "the control node is the broker's in its own jail alone, and root's on the host" \
        "root wheel 600|65014 600|0" "$(sed -n 's/^host: //p' "$output/igpu-nodes.txt")|$(sed -n "s/^broker's jail: //p" "$output/igpu-nodes.txt")|$(sed -n "s/^client node in the broker's jail: //p" "$output/igpu-nodes.txt")"
    check "the broker's store for shipped shaders is 0700 for it alone, with the executor sharing its primary group" \
        "no 65014 65014 700 65014" \
        "$([ -L "$shader_cache" ] && echo yes || echo no) $(stat -f '%u %g %Lp' "$shader_cache" 2>&1) $(id -g _aqueduct-gpu-app 2>/dev/null || true)"

    # The doors. An app that has one and never uses it stays while the
    # gate looks: who may connect, who may have the doors, what a restarted
    # broker is given, and what is left when the app has gone.
    stop=org.atrium.ludus.doorstop
    tree=$work/$stop
    install -d -m 0755 "$tree/bin"
    install -m 0755 bin/gpu-doors-probe "$tree/bin/doorstop"
    manifest "$tree" "$stop" "Ludus door stop" doorstop 64M vulkan-socket
    seal "$tree" "$stop" doorstop gpu-doors-probe
    group=$(id -gn atriumdev)
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/portcullis policy grant "$stop" </dev/null >"$output/install/$stop-grant.txt" 2>&1 ||
        gate_abort "the person's grant of $stop failed: $(tail -1 "$output/install/$stop-grant.txt")"
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        timeout 280 /usr/local/bin/portcullis launch "$stop" </dev/null >"$output/doorstop.txt" 2>&1 3>&- &
    stopped=$!
    doors=/var/run/atrium-doors/aqueduct-gpu
    waited=0
    until grep -q '^doorstop: here' "$output/doorstop.txt" 2>/dev/null && grep -q 'gpu-brokerd: door of ' "$broker_log"; do
        waited=$((waited + 1))
        if [ "$waited" -ge 60 ] || ! kill -0 "$stopped" 2>/dev/null; then
            tail -5 "$output/doorstop.txt" "$broker_log" 2>/dev/null || true
            break
        fi
        sleep 1
    done
    door=$(ls -d "$doors"/* 2>/dev/null | head -1)
    djail=$(basename "${door:-none}")
    dpath=$(jls -j "$djail" path 2>/dev/null || true)
    {
        echo "door $door jail $djail path $dpath"
        ls -ln "$doors" "$door" 2>&1
        echo "socket: $(stat -f '%u %Lp' "$door/aqueduct-gpu.sock" 2>&1); jail runs as: $(ps -J "$(jls -j "$djail" jid 2>/dev/null)" -o uid= 2>/dev/null | sort -u | tr -d ' ' | tr '\n' ' ')"
        # Through the jail's own mount: there to connect to, not to change.
        mounted=$dpath/atrium/sockets/aqueduct-gpu
        echo "mounted socket: $(ls "$mounted" 2>&1 | tr '\n' ' ')"
        touch "$mounted/x" 2>&1; echo "create rc $?"
        rm -f "$mounted/aqueduct-gpu.sock" 2>&1; echo "unlink rc $?"
        echo "socket after: $(ls "$door" 2>&1 | tr '\n' ' ')"
        # Which jails' /dev show the control node.
        jls jid name path | while read -r jid name path; do
            seen=no
            [ ! -e "$path/dev/atrium-gpu0ctl" ] || seen=yes
            echo "ctl $seen $name"
        done
    } >"$output/igpu-doors.txt" 2>&1 || true
    owner=$(sed -n 's/^socket: \([0-9]*\) 600; jail runs as: \([0-9]*\) $/\1 \2/p' "$output/igpu-doors.txt")
    check "an app's jail got a door of its own: a socket of its uid alone, mounted where the driver looks, not to be changed from there" \
        "1 1 1 1 1" "$(printf '%s\n' "$owner" | awk 'NF == 2 && $1 == $2 && $1 >= 50000 { n = 1 } END { print n + 0 }') $(grep -c '^mounted socket: aqueduct-gpu.sock $' "$output/igpu-doors.txt") $(grep -c '^create rc [1-9]' "$output/igpu-doors.txt") $(grep -c '^unlink rc [1-9]' "$output/igpu-doors.txt") $(grep -c '^socket after: aqueduct-gpu.sock $' "$output/igpu-doors.txt")"
    check "only the broker's jail is shown the control node" "1 0" \
        "$(grep -c "^ctl yes $broker_jail\$" "$output/igpu-doors.txt") $(grep '^ctl yes ' "$output/igpu-doors.txt" | grep -vc " $broker_jail\$" || true)"
    # Someone at the door who is not the jail's uid: root, from the host.
    nc -U -w 3 "$door/aqueduct-gpu.sock" </dev/null >/dev/null 2>&1 || true
    sleep 1
    check "a caller at a door who is not that jail's uid is refused, and it is said whose door it was" 1 \
        "$(grep -c "REFUSED uid 0 at the door of $djail " "$broker_log" || true)"
    # The doors themselves: asked for by the broker's account on the host,
    # and by a second asker inside the broker's own jail.
    /usr/sbin/chroot -u _gpu-broker -g _gpu-broker -G _gpu-broker / /usr/local/bin/atrium-gpu-doors-probe \
        >"$output/igpu-doors-host.txt" 2>&1 || true
    in_broker /usr/local/bin/atrium-gpu-doors-probe >"$output/igpu-doors-second.txt" 2>&1 || true
    check "the doors are given only to the broker in its own jail, and to one asker at a time" "1 1" \
        "$(grep -c "^refused: .*only in the jail $broker_jail" "$output/igpu-doors-host.txt" || true) $(grep -c '^refused: aqueduct-gpu already has its doors' "$output/igpu-doors-second.txt" || true)"
    # jaild itself, asked by another caller than Portcullis for a jail
    # that mounts this door: a service of another name, from the supervisor.
    tj=/var/lib/atrium/jails/door-thief
    install -d -o root -g wheel -m 0755 "$tj" "$tj/atrium" "$tj/atrium/sockets" "$tj/atrium/sockets/aqueduct-gpu" "$work/thief"
    cat >"$work/thief/90-atrium-door-thief.toml" <<THIEF
enabled       = true
name          = "atrium-door-thief"
path          = "$tj"
children_max  = 0
devfs_ruleset = 0

[[mounts]]
source = "$door"
dest   = "atrium/sockets/aqueduct-gpu"
kind   = "ro_nullfs"

[exec]
path = "/usr/local/bin/atrium-gpu-doors-probe"
argv = ["atrium-gpu-doors-probe"]
uid  = 65014
gid  = 65014
THIEF
    timeout 60 "$kit/bin/atrium-portcullisd-bootstrap" --services-dir "$work/thief" --admin-socket "" --once \
        </dev/null >"$output/igpu-doors-thief.txt" 2>&1 3>&- || true
    check "jaild refuses a jail of another name that mounts this door" "1 0" \
        "$(grep -c 'mount.source.door' "$output/igpu-doors-thief.txt" || true) $(jls -j atrium-door-thief jid 2>/dev/null | wc -l | tr -d ' ')"
    [ "$GATE_FAILS" = 0 ] || tail -15 "$output/igpu-doors-thief.txt" 2>/dev/null || true
    # The broker dies and its service is started again: the new one is
    # sent the door of the jail that was already there, and serves it.
    # The first broker had no door when it asked (none existed yet), so a
    # set of one or more is the new broker's, whether the service's log
    # was started again or carried on.
    old_jid=$(jls -j "$broker_jail" jid 2>/dev/null || true)
    pkill -9 -j "$old_jid" >/dev/null 2>&1 || true
    waited=0
    while ! grep -q 'gpu-brokerd: subscribed to portcullis-doors (aqueduct-gpu, [1-9][0-9]* replay doors)' "$broker_log" 2>/dev/null && [ "$waited" -lt 90 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    echo "the restarted broker had its doors after $waited s; its jail was $old_jid and is $(jls -j "$broker_jail" jid 2>/dev/null || echo gone)" >>"$output/igpu-doors.txt"
    nc -U -w 3 "$door/aqueduct-gpu.sock" </dev/null >/dev/null 2>&1 || true
    sleep 1
    check "a restarted broker is sent the door of a jail that was already there, and serves it" "1 1 65014" \
        "$(grep -c "gpu-brokerd: door of $djail " "$broker_log" | awk '{ print ($1 >= 1) }') $(awk -v jail="$djail" '/gpu-brokerd: ready / { n = 0 } index($0, "REFUSED uid 0 at the door of " jail " ") { n = 1 } END { print n + 0 }' "$broker_log") $(broker_uids)"
    # The app goes: its door goes with it, on the host and at the broker.
    # Its program is ended in the jail: the launch command going away
    # does not end an app. The launch broker then removes the jail and,
    # before that, the door.
    pkill -9 -j "$(jls -j "$djail" jid 2>/dev/null || echo none)" >/dev/null 2>&1 || true
    waited=0
    echo "right after the kill: jail $(jls -j "$djail" jid 2>/dev/null || echo gone), processes in it $(pgrep -j "$djail" 2>/dev/null | wc -l | tr -d ' '), doors $(ls "$doors" 2>/dev/null | tr '\n' ' ')" >>"$output/igpu-doors.txt"
    while { [ -e "$door" ] || jls -j "$djail" jid >/dev/null 2>&1; } && [ "$waited" -lt 60 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    kill "$stopped" 2>/dev/null || true
    wait "$stopped" 2>/dev/null || true
    echo "after $waited s: jail $(jls -j "$djail" jid 2>/dev/null || echo gone), doors $(ls "$doors" 2>/dev/null | tr '\n' ' ')" >>"$output/igpu-doors.txt"
    ! jls -j "$djail" jid >/dev/null 2>&1 || echo "  the app's jail did not end within $waited s of its program being killed" 
    sleep 1
    nc -U -w 3 "$door/aqueduct-gpu.sock" </dev/null >/dev/null 2>&1 && echo "connected after the jail went" >>"$output/igpu-doors.txt"
    check "when the app's jail has gone its door is gone, and the broker has closed it" "gone 0 1 0" \
        "$(jls -j "$djail" jid 2>/dev/null || echo gone) $(ls -d "$door" 2>/dev/null | wc -l | tr -d ' ') $(grep -c "gpu-brokerd: $djail (jail [0-9]*) is gone: door closed" "$broker_log" || true) $(grep -c 'connected after the jail went' "$output/igpu-doors.txt" || true)"
    [ "$GATE_FAILS" = 0 ] || { cat "$output/igpu-doors.txt" "$output/igpu-doors-host.txt" "$output/igpu-doors-second.txt"; tail -30 "$broker_log"; tail -20 /var/log/atrium/portcullisd-ludus.log; } 2>/dev/null || true
    # What the broker refused in these controls is not counted against the plays.
    refused_before=$(grep -c 'REFUSED' "$broker_log" || true)
fi
if [ "$launch" = 1 ]; then
    game_c=org.atrium.ludus.yard-c
    tree=$work/$game_c
    install -d -m 0755 "$tree/bin"
    install -m 0755 bin/ludus-yard "$tree/bin/yard"
    cp -R bundle/assets "$tree/assets"
    install -m 0644 bundle/scene.ludus "$tree/scene.ludus"
    printf '320 180 40 320\n' >"$tree/window"
    # The same play as the jail gate's second game, standing still for the
    # screen to be kept just before it ends.
    printf '60 press right\n150 release right\n299 pause 8000\n300 end\n' >"$tree/autoplay"
    manifest "$tree" "$game_c" "Ludus yard c" yard 256M fresco-socket
    printf 'embeds = ["scene"]\n' >>"$tree/atrium.toml"
    # The launched game says it is one: the hint Game Mode reads. It grants
    # nothing by itself (game-mode.md §2.3).
    awk '{ print } $0 == "version = \"1\"" { print "category = \"game\"" }' "$tree/atrium.toml" >"$tree/atrium.toml.new" &&
        mv "$tree/atrium.toml.new" "$tree/atrium.toml"
    grep -q '^category = "game"$' "$tree/atrium.toml" || gate_abort "the game hint did not reach $game_c's manifest"
    [ "$sound" = 0 ] || printf 'audio = true\n' >>"$tree/atrium.toml"
    seal "$tree" "$game_c" yard ludus-yard
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/portcullis policy grant "$game_c" </dev/null >"$output/install/$game_c-grant.txt" 2>&1 ||
        gate_abort "the person's grant of $game_c failed: $(tail -1 "$output/install/$game_c-grant.txt")"

    if [ "$igpu" = 1 ]; then
        # The same game once more as a long play that never stands still:
        # the one a reset is caused under, so that it is still drawing
        # when the driver's five-second watchdog has fired and for the
        # minute after.
        game_r=org.atrium.ludus.yard-r
        tree=$work/$game_r
        install -d -m 0755 "$tree/bin"
        install -m 0755 bin/ludus-yard "$tree/bin/yard"
        cp -R bundle/assets "$tree/assets"
        install -m 0644 bundle/scene.ludus "$tree/scene.ludus"
        printf '320 180 40 320\n' >"$tree/window"
        # The game commits a frame only when something moved, and plays as
        # fast as its frames are drawn: the ball is kept rolling to and
        # fro for all its frames. Twelve thousand: half a minute at the
        # 2.5 ms a frame of a small shadow map, so that the reset, which
        # comes some seconds in, still finds it playing.
        reset_frames=12000
        awk -v frames="$reset_frames" 'BEGIN { for (f = 60; f + 240 <= frames; f += 240) {
                 print f, "press right"; print f + 120, "release right"
                 print f + 120, "press left"; print f + 240, "release left" }
             print frames, "end" }' >"$tree/autoplay"
        manifest "$tree" "$game_r" "Ludus yard r" yard 256M fresco-socket
        printf 'embeds = ["scene"]\n' >>"$tree/atrium.toml"
        seal "$tree" "$game_r" yard ludus-yard
        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            /usr/local/bin/portcullis policy grant "$game_r" </dev/null >"$output/install/$game_r-grant.txt" 2>&1 ||
            gate_abort "the person's grant of $game_r failed: $(tail -1 "$output/install/$game_r-grant.txt")"
    fi

    # For a measurement only (LUDUS_GATE_BIG_PLAY=WIDTHxHEIGHT): the same
    # game in a window of that size, moving for 600 frames, or for 1800
    # where its scene pass is probed, for at least four rounds of its
    # parts. Not a counted check, and nothing looks at its picture.
    big=${LUDUS_GATE_BIG_PLAY:-}
    if [ -n "$big" ]; then
        case $big in
        *[!0-9x]* | x* | *x | *x*x*) gate_abort "LUDUS_GATE_BIG_PLAY takes WIDTHxHEIGHT, not $big" ;;
        *x*) ;;
        *) gate_abort "LUDUS_GATE_BIG_PLAY takes WIDTHxHEIGHT, not $big" ;;
        esac
        # At most four digits each, so the tests below cannot overflow.
        case ${big%x*}/${big#*x} in
        ?????*/* | */?????*) gate_abort "LUDUS_GATE_BIG_PLAY: each side is 64 to 4096, not $big" ;;
        esac
        { [ "${big%x*}" -ge 64 ] && [ "${big%x*}" -le 4096 ] && [ "${big#*x}" -ge 64 ] && [ "${big#*x}" -le 4096 ]; } ||
            gate_abort "LUDUS_GATE_BIG_PLAY: each side is 64 to 4096, not $big"
        game_b=org.atrium.ludus.yard-big
        tree=$work/$game_b
        install -d -m 0755 "$tree/bin"
        install -m 0755 bin/ludus-yard "$tree/bin/yard"
        big_bundle=bundle
        [ "$figure" = 0 ] || big_bundle=bundle-figure
        cp -R "$big_bundle/assets" "$tree/assets"
        install -m 0644 "$big_bundle/scene.ludus" "$tree/scene.ludus"
        printf '%s %s 0 0\n' "${big%x*}" "${big#*x}" >"$tree/window"
        [ "$pile" = 0 ] || printf '%s\n' "$LUDUS_GATE_BIG_CRATES" >"$tree/crates"
        big_steps=600
        [ "${LUDUS_GATE_SCENE_PROBE:-0}" != 1 ] || big_steps=1800
        awk -v steps="$big_steps" 'BEGIN { for (f = 60; f + 240 <= steps; f += 240) {
                 print f, "press right"; print f + 120, "release right"
                 print f + 120, "press left"; print f + 240, "release left" }
             print steps, "end" }' >"$tree/autoplay"
        manifest "$tree" "$game_b" "Ludus yard big" yard 256M fresco-socket
        printf 'embeds = ["scene"]\n' >>"$tree/atrium.toml"
        seal "$tree" "$game_b" yard ludus-yard
        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            /usr/local/bin/portcullis policy grant "$game_b" </dev/null >"$output/install/$game_b-grant.txt" 2>&1 ||
            gate_abort "the person's grant of $game_b failed: $(tail -1 "$output/install/$game_b-grant.txt")"
    fi

    # The worker's rule becomes the one a seat has: limend starts it, as a
    # user of the game instance it serves.
    awk -v head="[workers.\"$worker\"]" '
        $0 == head { skip = 1; next }
        skip && (/^\[/ || /^$/) { skip = 0 }
        !skip' "$policy" >"$work/policy"
    cat >>"$work/policy" <<POLICY

[workers."$worker"]
callers = ["_limen"]
run_as = "_fresco-render"
per_instance = true
concurrent = 2
POLICY
    install -S -o root -g wheel -m 0644 "$work/policy" "$policy"

    # limend where its user can run it (the kit is under root's home).
    install -d -o root -g wheel -m 0755 /usr/local/libexec/ludus-gate
    install -o root -g wheel -m 0755 bin/limend /usr/local/libexec/ludus-gate/limend
    install -d -o _limen -g _limen -m 0755 /atrium/sockets/limen
    rm -f /atrium/sockets/limen/limend.sock
    started="$started limend"
    daemon -f -u _limen -o "$display/limend.log" /usr/bin/env \
        LIMEN_SOCKET=/atrium/sockets/limen/limend.sock LIMEN_FRESCOD_ACTIVATION="$display/activation.sock" \
        /usr/local/libexec/ludus-gate/limend </dev/null >/dev/null 2>&1 3>&-
    waited=0
    while [ ! -S /atrium/sockets/limen/limend.sock ] && [ "$waited" -lt 20 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    check "limend runs as its own user" "$limen_uid" "$(ps -axo uid,ucomm | awk '$2 == "limend" { print $1; exit }')"

    # The audio service, as a seat runs it: lyrad alone holds the device,
    # choragusd knows the game by its uid in the launch registry and lets
    # it play because this file grants its app `audio`.
    mix=/var/tmp/ludus-lyra-mix.raw
    if [ "$sound" = 1 ]; then
        kldload -n snd_hda || true
        waited=0
        while [ ! -e /dev/dsp0 ] && [ "$waited" -lt 10 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        [ -e /dev/dsp0 ] || gate_abort "the guest has no sound device (boot it with --hda none)"
        sysctl -q dev.pcm.0.bitperfect=1 >/dev/null 2>&1 || true
        chmod 666 /dev/dsp0
        install -o root -g wheel -m 0755 bin/lyrad bin/choragusd /usr/local/libexec/ludus-gate/
        install -d -o _lyra -g _choragus -m 0750 /atrium/sockets/lyrad
        install -d -o _choragus -g _choragus -m 0755 /atrium/sockets/audio
        install -d -o _choragus -g _choragus -m 0700 /var/db/choragus-ludus-gate
        printf '%s audio\n' "$game_c" dev.atriumdev.games.org.atrium.lamplighter >"$display/audio-grants"
        chmod 644 "$display/audio-grants"
        rm -f "$mix" /atrium/sockets/audio/audio.sock /atrium/sockets/lyrad/lyrad.sock
        install -o _lyra -g _lyra -m 0644 /dev/null "$mix"
        started="$started lyrad"
        daemon -f -u _lyra -o "$display/lyrad.log" /usr/bin/env LYRA_DUMP="$mix" \
            /usr/local/libexec/ludus-gate/lyrad --serve </dev/null >/dev/null 2>&1 3>&-
        # choragusd connects to lyrad as it starts, so lyrad's socket first.
        waited=0
        while [ ! -S /atrium/sockets/lyrad/lyrad.sock ] && [ "$waited" -lt 15 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        started="$started choragusd"
        daemon -f -u _choragus -o "$display/choragusd.log" /usr/local/libexec/ludus-gate/choragusd \
            --daemon /atrium/sockets/audio/audio.sock /atrium/sockets/lyrad/lyrad.sock \
            --grants "$display/audio-grants" --app-registry /var/run/atrium/app-registry \
            --state /var/db/choragus-ludus-gate </dev/null >/dev/null 2>&1 3>&-
        waited=0
        while [ ! -S /atrium/sockets/audio/audio.sock ] && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        # The device opens and the dump starts; what is in it before the
        # game is launched must be silence.
        sleep 4
        check "lyrad runs as its own user and choragusd as its own" "65016 65017" \
            "$(ps -axo uid,ucomm | awk '$2 == "lyrad" { l = $1 } $2 == "choragusd" { c = $1 } END { print l, c }')"
        stat -f %z "$mix" >"$output/sound-before-bytes.txt"
    fi

    : >"$output/launch.txt"
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/portcullis launch "$game_c" </dev/null >"$output/launch.txt" 2>&1 3>&- &
    launched=$!
    waited=0
    while ! grep -q '^pausing 299' "$output/launch.txt" && kill -0 "$launched" 2>/dev/null && [ "$waited" -lt 150 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    # While the game stands still: who is running, where, and the screen.
    ps -axo jid,uid,ucomm >"$output/processes-launch.txt"
    jls jid name >"$output/jails-launch.txt" 2>&1 || true
    if [ "$igpu" = 1 ]; then
        # What the executor's jail has under /dev while it draws.
        jls name path | awk '$1 ~ /aqueduct-gpu-direct/ { print $2 }' | while read -r root; do
            echo "jail $root"
            ls "$root/dev" 2>&1
        done >"$output/igpu-executor-dev.txt"
        # Inspect game and scene-worker jail roots and mount tables while live:
        # neither jail mounts or exposes the persistent shader cache.
        game_jid=$(awk '$3 == "yard" { print $1; exit }' "$output/processes-launch.txt")
        worker_jid=$(awk '$3 == "ludus-worker" { print $1; exit }' "$output/processes-launch.txt")
        worker_uid=$(awk '$3 == "ludus-worker" { print $2; exit }' "$output/processes-launch.txt")
        {
            for target_label in "game:$game_jid" "worker:$worker_jid"; do
                lbl=${target_label%:*} jid=${target_label#*:}
                jroot=$(jls -j "$jid" path 2>/dev/null || true)
                echo "$lbl jroot ${jroot:-missing}"
                if [ -n "$jroot" ] && [ ! -e "$jroot/var/cache/shaders" ]; then
                    echo "$lbl no-mountpoint ok"
                else
                    echo "$lbl no-mountpoint FAIL"
                fi
                if [ -n "$jroot" ] && [ "$(mount | awk -v p="$jroot" '$3 == p || index($3, p "/") == 1' | grep -Ec 'shader-cache|var/cache/shaders' || true)" = 0 ]; then
                    echo "$lbl no-mount ok"
                else
                    echo "$lbl no-mount FAIL"
                fi
            done
        } >"$output/igpu-cache-jail-isolation.txt" 2>&1 || true
    fi
    rctl >"$output/rctl-launch.txt" 2>&1 || true
    LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --keep "$output/run" launch >"$output/keep-launch.txt" 2>&1 || true
    launch_rc=0
    wait "$launched" || launch_rc=$?
    if [ "$igpu" = 1 ]; then
        # Wait for Play 1's direct GPU executor to finish flushing its isa-cache line
        # before starting Play 2, then snapshot cold stats and run negative host probes.
        waited=0
        while pgrep -f aqueduct-gpu-direct-worker >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        grep 'isa-cache:' "$broker_log" >"$output/igpu-cache-cold.txt" 2>/dev/null || true
        cold_cache_lines=$(wc -l < "$output/igpu-cache-cold.txt" | tr -d ' ')
        find "$shader_cache" -type f -name '*.bin' >"$output/igpu-cache-files-cold.txt" 2>/dev/null || true
        sample_bin=$(head -1 "$output/igpu-cache-files-cold.txt" 2>/dev/null || true)
        sample_bin=${sample_bin:-$shader_cache/none.bin}
        probe_denied() {
            who_lbl=$1 u_spec=$2 g_spec=$3 op_lbl=$4
            shift 4
            p_rc=0
            p_err=$(/usr/sbin/chroot -u "$u_spec" -g "$g_spec" -G "$g_spec" / "$@" 2>&1 >/dev/null) || p_rc=$?
            if printf '%s\n' "$p_err" | grep -q 'Permission denied'; then
                p_perm=1
            else
                p_perm=0
            fi
            echo "host $who_lbl $op_lbl rc $p_rc perm $p_perm"
        }
        {
            probe_denied atriumdev atriumdev "$group" ls /bin/ls "$shader_cache"
            probe_denied atriumdev atriumdev "$group" read /bin/cat "$sample_bin"
            probe_denied atriumdev atriumdev "$group" write /usr/bin/touch "$shader_cache/evil"
            probe_denied atriumdev atriumdev "$group" symlink /bin/ln -s /etc/passwd "$shader_cache/evil.bin"
            if [ -n "${worker_uid:-}" ] && [ "$worker_uid" -ge 50000 ] 2>/dev/null; then
                probe_denied worker "$worker_uid" "$worker_uid" ls /bin/ls "$shader_cache"
                probe_denied worker "$worker_uid" "$worker_uid" read /bin/cat "$sample_bin"
                probe_denied worker "$worker_uid" "$worker_uid" write /usr/bin/touch "$shader_cache/evil"
                probe_denied worker "$worker_uid" "$worker_uid" symlink /bin/ln -s /etc/passwd "$shader_cache/evil.bin"
            else
                echo "host worker uid FAIL (${worker_uid:-empty})"
            fi
            if [ ! -e "$shader_cache/evil" ] && [ ! -L "$shader_cache/evil.bin" ]; then
                echo "host clean ok"
            else
                echo "host clean FAIL"
            fi
        } >>"$output/igpu-cache-jail-isolation.txt" 2>&1 || true
    fi
    # Again: the game's own data outlives the play, so the second starts
    # the ball where the first left it.
    again_rc=0
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        timeout 150 /usr/local/bin/portcullis launch "$game_c" </dev/null >"$output/launch-again.txt" 2>&1 3>&- || again_rc=$?
    waited=0
    while pgrep -x ludus-worker >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    if [ "$newgame" = 1 ]; then
        # What a Run takes from a project, by portcullisd's own tests.
        tests_rc=0
        timeout 300 bin/portcullisd-tests dev::tests --test-threads=1 >"$output/portcullisd-tests.txt" 2>&1 3>&- || tests_rc=$?
        check "portcullisd takes a project's assets for a Run, and no link, pipe or excess" "0 3" \
            "$tests_rc $(grep -c '^test dev::tests::.* ok$' "$output/portcullisd-tests.txt" || true)"
        grep '^test dev::tests::' "$output/portcullisd-tests.txt" | sed 's/^/    /' || true
        # And frescod's of what counts as seen: a press in a scene under its
        # window counts for nothing that asks.
        tests_rc=0
        timeout 120 bin/frescod-tests credential::tests --test-threads=1 >"$output/frescod-tests.txt" 2>&1 3>&- || tests_rc=$?
        check "frescod takes no press on a covered slot, sheet, guard or scene for one on something seen" "0 4 1" \
            "$tests_rc $(grep -c '^test credential::tests::.* ok$' "$output/frescod-tests.txt" || true) $(grep -c '^test credential::tests::a_press_under_a_window_is_never_on_something_seen .* ok$' "$output/frescod-tests.txt" || true)"
        # As the person, from their own command line: no press is asked.
        person() {
            /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
                HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
                timeout 120 /usr/local/bin/portcullis "$@" </dev/null 3>&-
        }
        person workspace new games --network none >"$output/newgame-workspace.txt" 2>&1 || true
        games=/home/atriumdev/.atrium/workspaces/games/work
        if [ -d "$games" ]; then
            rm -rf "$games/new-game"
            cp -R new-game "$games/new-game"
            # Half of a cook that was cut short: it must not go along.
            mkdir -p "$games/new-game/assets/.level.new"
            echo half >"$games/new-game/assets/.level.new/scene.ludus"
            chown -R "$(stat -f %u:%g "$games")" "$games/new-game"
        fi
        person workspace run games new-game >"$output/newgame-run.txt" 2>&1 || true
        dev_id=dev.atriumdev.games.org.example.new-game
        check "a new project is Run from its workspace" 1 "$(grep -c "^$dev_id" "$output/newgame-run.txt" || true)"
        find "/var/lib/atrium/apps/$dev_id/assets" -exec ls -ld {} + >"$output/newgame-assets.txt" 2>&1 || true
        check "its bundle holds the cooked level, byte for byte and nobody's but root's, and nothing half cooked or for an editor alone" "same 0 0" \
            "$(diff -r -x .surfaces.toml new-game/assets "/var/lib/atrium/apps/$dev_id/assets" >"$output/newgame-diff.txt" 2>&1 && echo same) $(find "/var/lib/atrium/apps/$dev_id/assets" \( ! -user root -o -perm +022 \) 2>/dev/null | wc -l | tr -d ' ') $(find "/var/lib/atrium/apps/$dev_id/assets" -name '.*' 2>/dev/null | wc -l | tr -d ' ')"
        waited=0
        while ! { pgrep -x new-game && pgrep -x ludus-worker; } >/dev/null 2>&1 && [ "$waited" -lt 90 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        # The level opens and the ball comes to rest; how fast depends on
        # what draws, so the screen is judged later and by itself.
        sleep 20
        ps -axo jid,uid,ucomm >"$output/processes-newgame.txt"
        # Its title page first: Enter plays.
        LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --press "$output/run" enter >"$output/keep-newgame.txt" 2>&1 || true
        sleep 10
        LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --keep "$output/run" newgame >>"$output/keep-newgame.txt" 2>&1 || true
        LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --push "$output/run" newgame >>"$output/keep-newgame.txt" 2>&1 || true
        check "the game and the worker limend started for it are in jails of their own, as users of their own" ok "$(awk -v limen="$limen_uid" '
            $3 == "ludus-worker" { wj = $1; wu = $2; workers++ }
            $3 == "new-game" { gj = $1; gu = $2; games++ }
            END {
                if (workers == 1 && games == 1 && wj > 0 && gj > 0 && wj != gj && wu != gu && wu != 0 && gu != 0 && wu != limen)
                    print "ok"
                else
                    print "workers " workers " games " games " jails " wj " " gj " uids " wu " " gu
            }' "$output/processes-newgame.txt")"
        check "the screen was kept while it stood and while a key was held" "1 10" \
            "$(ls "$output/run/screen-newgame.png" 2>/dev/null | wc -l | tr -d ' ') $(ls "$output"/run/pushed-newgame-*.png 2>/dev/null | wc -l | tr -d ' ')"
        pkill -x new-game || true
        waited=0
        while pgrep -x 'ludus-worker|new-game' >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "with the game gone, its worker went too" 0 "$(pgrep -x 'ludus-worker|new-game' 2>/dev/null | wc -l | tr -d ' ')"

        # The tree's own whole game (ludus.md §9.48), run the same way.
        if [ -d "$games" ] && [ -d lamplighter ]; then
            rm -rf "$games/lamplighter"
            cp -R lamplighter "$games/lamplighter"
            chown -R "$(stat -f %u:%g "$games")" "$games/lamplighter"
        fi
        # It asks for sound. Where no audio service was started its jail
        # still has the place for one, and the game plays on in silence.
        [ -d /atrium/sockets/audio ] || install -d -o root -g wheel -m 0755 /atrium/sockets/audio
        [ "$sound" = 0 ] || quiet=$(stat -f %z "$mix")
        person workspace run games lamplighter >"$output/lamplighter-run.txt" 2>&1 || true
        check "Lamplighter is Run from its workspace" 1 "$(grep -c '^dev.atriumdev.games.org.atrium.lamplighter' "$output/lamplighter-run.txt" || true)"
        waited=0
        while ! { pgrep -x lamplighter && pgrep -x ludus-worker; } >/dev/null 2>&1 && [ "$waited" -lt 90 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        at_screen() { LUDUS_GATE_HOLD=${LUDUS_GATE_HOLD:-1} LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host "$1" "$output/run" "$2" >>"$output/keep-lamplighter.txt" 2>&1 || true; }
        # Until the title page is up the window is black, which is a small
        # picture (23 KB; with a scene in it 50 KB or more). A slow guest
        # takes a minute to get there.
        title_up() {
            tries=0
            at_screen --keep "$1"
            while [ "$(stat -f %z "$output/run/screen-$1.png" 2>/dev/null || echo 0)" -lt 40000 ] && [ "$tries" -lt 30 ]; do
                sleep 5
                tries=$((tries + 1))
                at_screen --keep "$1"
            done
        }
        sleep 15
        title_up lamplightertitle
        ps -axo jid,uid,ucomm >"$output/processes-lamplighter.txt"
        at_screen --press enter
        sleep 10
        at_screen --keep lamplighter
        LUDUS_GATE_HOLD=3 at_screen --push lamplighter
        # A pause, seen twice: nothing moves in it.
        at_screen --press escape
        sleep 10
        at_screen --keep lamplighterpause
        sleep 5
        at_screen --keep lamplighterstill
        if [ "$sound" = 1 ]; then
            # What the device was handed since the game was started that is not
            # silence.
            sleep 2
            heard=$(tail -c "+$((quiet + 1))" "$mix" | LC_ALL=C tr -d '\000' | wc -c | tr -d ' ')
            check "its steps reach the sound device" heard "$([ "$heard" -gt 1000 ] && echo heard || echo "$heard bytes")"
        fi
        check "it and its worker are in jails of their own" ok "$(awk '
            $3 == "ludus-worker" { wj = $1; wu = $2; workers++ }
            $3 == "lamplighter" { gj = $1; gu = $2; games++ }
            END {
                if (workers == 1 && games == 1 && wj > 0 && gj > 0 && wj != gj && wu != gu && wu != 0 && gu != 0) print "ok"
                else print "workers " workers " games " games " jails " wj " " gj " uids " wu " " gu
            }' "$output/processes-lamplighter.txt")"
        check "the screen was kept while its figure stood and while it walked" "1 10" \
            "$(ls "$output/run/screen-lamplighter.png" 2>/dev/null | wc -l | tr -d ' ') $(ls "$output"/run/pushed-lamplighter-*.png 2>/dev/null | wc -l | tr -d ' ')"
        # Up from the first line of its menu is the last: Quit.
        at_screen --press up
        at_screen --press enter
        waited=0
        while pgrep -x lamplighter >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "Quit in Lamplighter's menu ends it" 0 "$(pgrep -x lamplighter 2>/dev/null | wc -l | tr -d ' ')"
        pkill -x lamplighter || true
        waited=0
        while pgrep -x 'ludus-worker|lamplighter' >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "with Lamplighter gone, its worker went too" 0 "$(pgrep -x 'ludus-worker|lamplighter' 2>/dev/null | wc -l | tr -d ' ')"

        # Its first level with everything before the gate (§9.51): the up
        # arrow alone comes home, and the jump goes on to the next level.
        if [ -d "$games/lamplighter/assets/level" ] && [ -d lamplighter-near/level ]; then
            rm -rf "$games/lamplighter/assets/level"
            cp -R lamplighter-near/level "$games/lamplighter/assets/level"
            chown -R "$(stat -f %u:%g "$games")" "$games/lamplighter/assets/level"
        fi
        person workspace run games lamplighter >>"$output/lamplighter-run.txt" 2>&1 || true
        waited=0
        while ! { pgrep -x lamplighter && pgrep -x ludus-worker; } >/dev/null 2>&1 && [ "$waited" -lt 90 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        sleep 15
        title_up lamplighterneartitle
        at_screen --press enter
        sleep 10
        at_screen --keep lamplighterhome
        # A press in the scene: the scene that then has the keys is the one
        # that goes, and the game must still have them after.
        middle=$(awk -F '\t' '
            $1 == "surface" { x[$2] = $5 + $7 / 2; y[$2] = $6 + $8 / 2 }
            $1 == "embed" { parent = $3; embeds++ }
            END { if (embeds == 1 && parent in x) printf "%d %d", x[parent], y[parent] }' "$output/run/geometry-lamplighterhome.tsv" 2>/dev/null || true)
        check "the scene is pressed where it is" 1 "$(echo "$middle" | grep -c '^[0-9]* [0-9]*$')"
        printf 'MOVE %s\nBTN 1 1\nBTN 1 0\n' "$middle" | nc -N -U "$display/inject.sock" || true
        sleep 2
        # Until it is home the jump is a jump, and however slow the guest is,
        # the figure gets there. The next level has a worker of its own, and
        # once it is on the screen the last one's ends.
        workers() { pgrep -x ludus-worker | sort | tr '\n' ' '; }
        before=$(workers)
        now=$before
        walks=0
        while [ "$now" = "$before" ] && [ "$walks" -lt 12 ]; do
            LUDUS_GATE_HOLD=2 at_screen --push lamplighterhome
            at_screen --keep lamplighterhome
            at_screen --press space
            sleep 10
            walks=$((walks + 1))
            now=$(workers)
        done
        waited=0
        while [ "$(echo "$now" | wc -w | tr -d ' ')" != 1 ] && [ "$waited" -lt 90 ]; do
            sleep 1
            waited=$((waited + 1))
            now=$(workers)
        done
        echo "workers: $before then $now after $walks walks and $waited s" >>"$output/keep-lamplighter.txt"
        check "the next level has a worker of its own, and the last level's went" "1 1 another" \
            "$(echo "$before" | wc -w | tr -d ' ') $(echo "$now" | wc -w | tr -d ' ') $([ "$now" = "$before" ] && echo the same || echo another)"
        sleep 10
        at_screen --keep lamplighternext
        LUDUS_GATE_HOLD=3 at_screen --push lamplighternext
        check "the screen was kept in both levels" "2 10" \
            "$(ls "$output/run/screen-lamplighterhome.png" "$output/run/screen-lamplighternext.png" 2>/dev/null | wc -l | tr -d ' ') $(ls "$output"/run/pushed-lamplighternext-*.png 2>/dev/null | wc -l | tr -d ' ')"
        at_screen --press escape
        sleep 5
        at_screen --keep lamplighterlevels
        at_screen --press up
        at_screen --press enter
        waited=0
        while pgrep -x 'ludus-worker|lamplighter' >/dev/null 2>&1 && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "Quit in the next level ends the game and its worker" 0 "$(pgrep -x 'ludus-worker|lamplighter' 2>/dev/null | wc -l | tr -d ' ')"
        pkill -x 'ludus-worker|lamplighter' || true
        [ "$GATE_FAILS" = 0 ] || {
            tail -25 "$output/portcullisd-tests.txt" "$output/frescod-tests.txt"
            cat "$output/newgame-workspace.txt" "$output/newgame-run.txt" "$output/newgame-diff.txt" "$output/keep-newgame.txt" "$output/lamplighter-run.txt" "$output/keep-lamplighter.txt"
            tail -15 "$display/limend.log"
            tail -25 /var/log/atrium/portcullisd-ludus.log
        } 2>/dev/null || true
    fi
    if [ "$editor" = 1 ]; then
        # A game's level in Artifex (ludus.md §9.38), as its person opens
        # it: Artifex installed like any app, everything in it by the
        # pointer, but for one press this run does not cover: Allow, by
        # which a person gives Artifex a workspace. What portcullisd writes
        # on that press (ide.rs) is written here. The workspace has
        # no Rust here: its `cargo` only finds `cargo atrium`, which is the
        # tree's, with the tree's cooker beside it.
        ide=org.atrium.artifex
        tree=$work/$ide
        install -d -m 0755 "$tree/bin"
        install -m 0755 bin/artifex "$tree/bin/artifex"
        install -m 0644 artifex.toml "$tree/atrium.toml"
        : >"$tree/.trace"
        echo 0,0 >"$tree/.at"
        seal "$tree" "$ide" artifex artifex
        person policy grant "$ide" >"$output/install/$ide-grant.txt" 2>&1 ||
            gate_abort "the person's grant of $ide failed: $(tail -1 "$output/install/$ide-grant.txt")"
        # What jaild shows of the clipboard and the install sheet to an app
        # that asks for them: the services make these, and none runs here.
        install -d -o root -g wheel -m 0755 /atrium/sockets/clipboard /atrium/sockets/opifex-sheet
        person workspace new level --network none >"$output/editor-workspace.txt" 2>&1 || true
        ws=/home/atriumdev/.atrium/workspaces/level
        level=$ws/work/level.toml
        tools=$ws/.state/root/usr/local/bin
        install -d -m 0755 "$tools"
        install -m 0755 bin/cargo-atrium bin/ludus-cook "$tools/"
        printf '#!/bin/sh\nexec "cargo-$1" "$@"\n' >"$tools/cargo"
        chmod 0755 "$tools/cargo"
        cp -R new-game/atrium.toml new-game/level.toml new-game/art "$ws/work/"
        # Its program as `cargo atrium run` builds it there, a dev build,
        # and a Run that is all of that but the compiling.
        install -d "$ws/work/bin"
        install -m 0755 new-game/dev/new-game "$ws/work/bin/new-game"
        printf 'run:\n\tcargo atrium level\n\t/atrium/bin/atrium-run .\n' >"$ws/work/Makefile"
        chown -R "$(stat -f %u:%g "$ws/work")" "$ws/work"
        chmod -R g+rwX "$ws/work"
        (umask 077 && printf '%s\tlevel\n' "$ide" >/var/db/atrium/atriumdev/workspace-picks)
        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            timeout 2400 /usr/local/bin/portcullis launch --no-prompt "$ide" </dev/null >"$output/editor.txt" 2>&1 3>&- &
        ide_pid=$!
        # What Artifex last said of itself, and a wait for it to say more:
        # an extended regular expression, and seconds.
        said() { grep '^artifex: choose=' "$output/editor.txt" 2>/dev/null | tail -1; }
        says() {
            waited=0
            while ! said | grep -q -E "$1"; do
                [ "$waited" -lt "$2" ] && kill -0 "$ide_pid" 2>/dev/null || return 1
                sleep 1
                waited=$((waited + 1))
            done
        }
        # The seat's pointer, at a place on the screen; the window's corner
        # is the screen's.
        click() { printf 'MOVE %s %s\nBTN 1 1\nBTN 1 0\n' "$1" "$2" | nc -N -U "$display/inject.sock"; }
        keep() { LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --keep "$output/run" "$1" >>"$output/keep-editor.txt" 2>&1 || true; }
        # The keyboard to the widest window, Artifex, or to the game's.
        hands() { LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --focus "$output/run" "$1" >>"$output/keep-editor.txt" 2>&1 || true; }
        # The first mark makes the worker build a shader, which takes seconds
        # where the processor is emulated, and nothing here says that its
        # frame has come. So wait until the screen has stood still a while.
        still() {
            last='' same=0 waited=0
            while [ "$same" -lt 25 ] && [ "$waited" -lt 180 ]; do
                sleep 1
                waited=$((waited + 1))
                now=$(cksum <"$display/screen.png" 2>/dev/null || true)
                [ "$now" = "$last" ] && same=$((same + 1)) || same=0
                last=$now
            done
        }
        says 'strip=\[[^]]*Level' 120 || true
        # The view's button in the strip down the left: 42 points apart.
        nth=$(said | sed 's/.* strip=\[\([^]]*\)\].*/\1/' | tr ',' '\n' | grep -n '^Level$' | cut -d: -f1)
        check "Artifex offers the level of a game's project" 1 "$([ -n "$nth" ] && echo 1 || echo "no: $(said | tail -c 400)")"
        # Artifex speaks before its window is on the screen, so the pointer
        # goes there first and the press waits until the compositor names a
        # window under it.
        waited=0
        while [ "$waited" -lt 120 ]; do
            printf 'MOVE 24 60\n' | nc -N -U "$display/inject.sock"
            sleep 1
            waited=$((waited + 1))
            case $(grep 'inject MOVE' "$display/frescod.log" | tail -1) in *' -> window 0' | '') ;; *) break ;; esac
        done
        click 24 $((44 + 8 + 42 * (${nth:-1} - 1) + 18))
        # The project's workspace starts, cooks, and the scene opens.
        says 'level=Some\(\(5, false, Shown, None, None, None\)\)' 480 || true
        check "its level is cooked in the workspace and drawn by the system's scene worker" "5, false, Shown, None, None, None" \
            "$(said | sed -n 's/.*level=Some((\(.*\)))$/\1/p')"
        ps -axo jid,uid,ucomm >"$output/processes-editor.txt"
        check "Artifex and that worker are in jails of their own, as users of their own" ok "$(awk '
            $3 == "ludus-worker" { wj = $1; wu = $2; workers++ }
            $3 == "artifex" { aj = $1; au = $2; ides++ }
            END { print (workers == 1 && ides == 1 && wj > 0 && aj > 0 && wj != aj && wu != au && wu != 0 && au != 0) ? "ok" : "workers " workers " artifex " ides " jails " wj " " aj " uids " wu " " au }' "$output/processes-editor.txt")"
        still
        keep level
        # The ball, where the level's view has it in the picture, which
        # lies right of the strip and the list and under two bars.
        click $((348 + 466)) $((88 + 213))
        says 'Shown, Some\("ball"\), None, Some\("At 0, 2, 0"\)\)\)$' 60 || true
        check "a click on the ball in the picture chooses it" 'Some("ball")' \
            "$(said | sed -n 's/.*Shown, \(Some("[a-z]*")\), None, .*/\1/p')"
        still
        keep levelball
        # The ball dragged by the arrow over it, which stands from 2.5 to
        # 4.1 metres over the middle: from 3.2 to 3.95. The picture has the
        # keys since the click in it.
        cp "$level" "$work/level.toml"
        printf 'MOVE 814 222\nBTN 1 1\nMOVE 814 200\nMOVE 814 180\nMOVE 814 169\nBTN 1 0\n' | nc -N -U "$display/inject.sock"
        says 'Some\("At 0, 2\.75, 0"\)' 60 || true
        check "the ball dragged up by its arrow stands three steps higher in the text" 1 \
            "$(said | grep -c 'Shown, Some("ball"), None, Some("At 0, 2.75, 0")))$' || true)"
        still
        keep levelup
        # Ctrl with a key, as the seat sends it; then a wait for the file.
        ctrl() { printf 'KEY 0xe0 1 1\nKEY %s 1 1\nKEY %s 0 1\nKEY 0xe0 0 0\n' "$1" "$1" | nc -N -U "$display/inject.sock"; }
        changes() { diff "$work/level.toml" "$level" | grep '^[<>]' | tr '\n' ' '; }
        until_changes() {
            waited=0
            while [ "$(changes)" != "$1" ] && [ "$waited" -lt 60 ]; do
                sleep 1
                waited=$((waited + 1))
            done
        }
        ctrl 0x16
        until_changes '< at = [0, 2, 0] > at = [0, 2.75, 0] '
        check "saved by Ctrl+S, that number is all that changed in the file" '< at = [0, 2, 0] > at = [0, 2.75, 0] ' "$(changes)"
        ctrl 0x1d
        says 'Some\("At 0, 2, 0"\)' 60 || true
        ctrl 0x16
        until_changes ''
        check "undone and saved, the file is the same, byte for byte" same "$(cmp -s "$work/level.toml" "$level" && echo same || changes)"
        # The ball's colour in the panel: its row pressed, three numbers
        # typed over the ones that stand there, and Enter.
        down=$(said | sed -n 's/.*[[|]materials\.plain\.colour:0\.8, 0\.15, 0\.1:\([0-9]*\).*/\1/p')
        click 200 "${down:-0}"
        says '[[|]materials\.plain\.colour:typing:' 60 || true
        for key in 0x27 0x2c 0x27 0x2c 0x1e 0x28; do printf 'KEY %s 1 0\nKEY %s 0 0\n' "$key" "$key"; done | nc -N -U "$display/inject.sock"
        says '[[|]materials\.plain\.colour:0, 0, 1:' 60 || true
        still
        keep levelset
        ctrl 0x16
        painted='< materials.plain = { colour = [0.8, 0.15, 0.1], roughness = 0.35 } > materials.plain = { colour = [0, 0, 1], roughness = 0.35 } '
        until_changes "$painted"
        check "a colour typed in the panel and saved is all that changed in the file" "$painted" "$(changes)"
        ctrl 0x1d
        says '[[|]materials\.plain\.colour:0\.8, 0\.15, 0\.1:' 60 || true
        ctrl 0x16
        until_changes ''
        check "undone and saved, the file is the same again" same "$(cmp -s "$work/level.toml" "$level" && echo same || changes)"
        # Copied by Ctrl+D, set down by End: a second ball, a metre beside
        # the first and on the floor. Removed by Delete, the text is the old
        # one again, comments and all.
        key() { printf 'KEY %s 1 0\nKEY %s 0 0\n' "$1" "$1" | nc -N -U "$display/inject.sock"; }
        ctrl 0x07
        says 'level=Some\(\(6, false, Shown, Some\("ball-2"\), None, Some\("At 1, 2, 0"\)\)\)$' 60 || true
        key 0x4d
        says 'Some\("ball-2"\), None, Some\("At 1, 0\.5, 0"\)\)\)$' 60 || true
        still
        keep levelcopy
        ctrl 0x16
        # The piece's own lines again, with its name and place.
        awk '{ print }
            /^\[\[piece\]\]$/ { block = ""; ball = 0; inside = 1 }
            /^name = "ball"$/ { ball = 1; sub(/ball/, "ball-2") }
            /^at = / && ball { $0 = "at = [1, 0.5, 0]" }
            inside && /^$/ { if (ball) printf "%s\n", block; inside = 0 }
            inside { block = block $0 "\n" }' "$work/level.toml" >"$work/copied.toml"
        waited=0
        while ! cmp -s "$work/copied.toml" "$level" && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "a copy of the ball set down on the floor is that piece's lines once more in the file" "same differs" \
            "$(cmp -s "$work/copied.toml" "$level" && echo same || diff "$work/copied.toml" "$level") $(cmp -s "$work/copied.toml" "$work/level.toml" || echo differs)"
        key 0x4c
        says 'level=Some\(\(5, false, Shown, None, None, None\)\)$' 60 || true
        ctrl 0x16
        until_changes ''
        check "with the copy removed and saved, the file is the same again" same "$(cmp -s "$work/level.toml" "$level" && echo same || changes)"
        click $((348 + 466)) $((88 + 213))
        says 'Shown, Some\("ball"\), None, Some\("At 0, 2, 0"\)\)\)$' 60 || true
        # A piece whose node the art lacks, and the button Cook again.
        sed 's/node = "ball"/node = "bell"/' "$work/level.toml" >"$level"
        click 620 66
        says 'has no node' 120 || true
        check "a level gone wrong is told in the cooker's words, and the last picture stays" "Shown 1" \
            "$(said | sed -n 's/.*level=Some((5, false, \([A-Za-z]*\),.*/\1/p') $(said | grep -c 'art/pieces.gltf has no node' || true)"
        still
        keep levelwrong
        check "the screens were kept" 6 "$(ls "$output"/run/screen-levelcopy.png "$output"/run/screen-level.png "$output"/run/screen-levelset.png "$output"/run/screen-levelup.png "$output"/run/screen-levelball.png "$output"/run/screen-levelwrong.png 2>/dev/null | wc -l | tr -d ' ')"
        # The level right again, and its game Run from here (§9.41): a value
        # given in the panel is felt in the running game.
        cp "$work/level.toml" "$level"
        click 620 66
        says 'level=Some\(\(5, false, Shown, Some\("ball"\), None,' 180 || true
        # Escape in the picture chooses nothing: the panel is the level's.
        click 814 301
        printf 'KEY 0x29 1 0\nKEY 0x29 0 0\n' | nc -N -U "$display/inject.sock"
        says 'Shown, None, None, None\)\)$' 60 || true
        # Artifex's own window has the keys again, and Ctrl+R runs.
        click 200 700
        # A press that reaches the compositor late is refused: ask again.
        runs() {
            tries=0
            while [ "$tries" -lt 5 ] && ! pgrep -x new-game >/dev/null; do
                tries=$((tries + 1))
                ctrl 0x15
                says 'ask=Some\("[^"]*"\)' 120 || true
                still
                click 1120 548
                says 'note=Some\("(Running|Can.t Run)' 60 || true
                says 'running=None' 60 || true
                # Artifex's word may still be of the Run before.
                waited=0
                while ! pgrep -x new-game >/dev/null && [ "$waited" -lt 30 ]; do
                    sleep 1
                    waited=$((waited + 1))
                done
            done
            says 'lgame=Some\(false\)' 180 || true
        }
        runs
        check "Run in Artifex starts the game, which says it can be followed" "1 1 2" \
            "$(said | grep -c 'lgame=Some(false)' || true) $(pgrep -x new-game | wc -l | tr -d ' ') $(pgrep -x ludus-worker | wc -l | tr -d ' ')"
        # Run's output is put away, so that the panel has its height again.
        click 1258 514
        still
        keep levelrun
        click 1010 66
        says 'lgame=Some\(true\)' 60 || true
        still
        keep levelfollow
        click 1010 66
        says 'lgame=Some\(false\)' 60 || true
        # The value: the last row of the panel, which the wheel brings up.
        hands widest
        printf 'MOVE 200 420\nSCROLL 2000\n' | nc -N -U "$display/inject.sock"
        says '[[|]push:0\.05:' 60 || true
        down=$(said | sed -n 's/.*[[|]push:0\.05:\([0-9]*\).*/\1/p')
        click 200 "${down:-0}"
        says '[[|]push:typing:' 60 || true
        # -0.05: what pushed the ball away now pulls it near.
        for key in 0x2d 0x27 0x37 0x27 0x22 0x28; do printf 'KEY %s 1 0\nKEY %s 0 0\n' "$key" "$key"; done | nc -N -U "$display/inject.sock"
        says '[[|]push:-0\.05:' 60 || true
        check "a value given in the panel is taken by the running game, and nothing is saved" "1 0 same" \
            "$(said | grep -c '[[|]push:-0\.05:' || true) $(said | grep -c 'The running game keeps' || true) $(cmp -s "$work/level.toml" "$level" && echo same || changes)"
        # The game's window has the keys for the push.
        hands narrowest
        click 240 40
        LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --keep "$output/run" live >>"$output/keep-editor.txt" 2>&1 || true
        LUDUS_GATE_DISPLAY=$display bin/ludus-gate-host --push "$output/run" live >>"$output/keep-editor.txt" 2>&1 || true
        check "the screens were kept with the game running, before and after the change" "3 10" \
            "$(ls "$output"/run/screen-levelrun.png "$output"/run/screen-levelfollow.png "$output"/run/screen-live.png 2>/dev/null | wc -l | tr -d ' ') $(ls "$output"/run/pushed-live-*.png 2>/dev/null | wc -l | tr -d ' ')"
        pkill -x new-game || true
        says 'lgame=None' 60 || true
        check "with the game gone, Artifex says so and shows the level on" "1 1" \
            "$(said | grep -c 'lgame=None' || true) $(said | grep -c 'level=Some((5, false, Shown,' || true)"
        # A new level (§9.52): its name as it is offered, and Enter. Then all
        # of the art's one file, which no level has, and a cube out of it.
        # The game's window may still go: a press on it is not Artifex's.
        still
        tries=0
        while [ "$tries" -lt 3 ] && ! said | grep -q -E 'ladd=Some\(\("", [0-9]+, Some\(false\)'; do
            tries=$((tries + 1))
            click 318 70
            says 'ladd=Some\(\("", [0-9]+, Some\(false\)' 30 || true
        done
        grep inject "$display/frescod.log" | tail -4
        key 0x28
        says 'ladd=Some\(\("2-new".* level=Some\(\(0, false, Shown, None, None, None\)\)$' 240 || true
        made=$ws/work/levels/2-new.toml
        pieces() { grep -c '^\[\[piece\]\]$' "$1" 2>/dev/null || true; }
        check "a new level is made and shown with nothing in it, and has the first one's values" "1 0 1" \
            "$(said | grep -c 'ladd=Some(("2-new".* level=Some((0, false, Shown, None, None, None))$' || true) $(pieces "$made") $(grep -c '^push = ' "$made" 2>/dev/null || true)"
        click 200 112
        says 'ladd=Some\(\("2-new", 0, None, Some\(3\)' 120 || true
        click 150 149
        says 'level=Some\(\(1, false, Shown, Some\("pieces"\), None, Some\("At [^"]*"\)\)\)$' 240 || true
        still
        click 150 177
        says 'level=Some\(\(2, false, Shown, Some\("cube"\), None, Some\("At [^"]*"\)\)\)$' 120 || true
        still
        keep levelart
        check "pieces taken from the art are cooked and shown before anything is saved" "1 0" \
            "$(said | grep -c 'level=Some((2, false, Shown, Some("cube"), None, Some("At ' || true) $(pieces "$made")"
        click 200 112
        says 'ladd=Some\(\("2-new", 1, None, None' 60 || true
        ctrl 0x04
        says 'ladd=Some\(\("2-new", 2, ' 60 || true
        ctrl 0x07
        says 'ladd=Some\(\("2-new", 2, .* level=Some\(\(4, false, Shown, Some\("cube-2"\)' 60 || true
        ctrl 0x16
        waited=0
        while [ "$(pieces "$made")" != 4 ] && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        still
        keep levelnew
        check "both chosen and copied as one, the four are saved" "cube cube-2 pieces pieces-2 1" "$(sed -n 's/^name = "\(.*\)"$/\1/p' "$made" | sort | tr '\n' ' ')$(said | grep -c 'ladd=Some(("2-new", 2, ' || true)"
        # Back at the first, a copy of it, Run from there: the game begins
        # in that one, which Artifex says by following it.
        click 286 70
        says 'ladd=Some\(\("", .* level=Some\(\(5, false, Shown,' 240 || true
        click 254 70
        says 'ladd=Some\(\("", [0-9]+, Some\(false\)' 60 || true
        click 267 152
        says 'ladd=Some\(\("", [0-9]+, Some\(true\)' 60 || true
        click 298 112
        says 'ladd=Some\(\("3-new", .* level=Some\(\(5, false, Shown,' 240 || true
        click 200 700
        runs
        still
        keep levelthird
        check "a Run begins with the level on show, a copy of the first" "1 1 5" \
            "$(said | grep -c 'ladd=Some(("3-new", .*lgame=Some(false)' || true) $(pgrep -x new-game | wc -l | tr -d ' ') $(pieces "$ws/work/levels/3-new.toml")"
        check "the screens of the new levels were kept" 3 \
            "$(ls "$output"/run/screen-levelart.png "$output"/run/screen-levelnew.png "$output"/run/screen-levelthird.png 2>/dev/null | wc -l | tr -d ' ')"
        pkill -x new-game || true
        pkill -x artifex || true
        waited=0
        while pgrep -x 'ludus-worker|artifex' >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "with Artifex gone, its worker went too" 0 "$(pgrep -x 'ludus-worker|artifex' 2>/dev/null | wc -l | tr -d ' ')"
        wait "$ide_pid" 2>/dev/null || true
        person workspace stop level >>"$output/editor-workspace.txt" 2>&1 || true
        [ "$GATE_FAILS" = 0 ] || {
            cat "$output/editor-workspace.txt" "$output/keep-editor.txt"
            tail -c 6000 "$output/editor.txt"
            tail -15 "$display/limend.log"
            tail -25 /var/log/atrium/portcullisd-ludus.log
        } 2>/dev/null || true
    fi
    if [ "$igpu" = 1 ]; then
        waited=0
        while pgrep -f aqueduct-gpu-direct-worker >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        grep 'isa-cache:' "$broker_log" 2>/dev/null | tail -n +"$((cold_cache_lines + 1))" >"$output/igpu-cache-warm.txt" || true
    fi
    if [ "$mode" = 1 ]; then
        # Game Mode, switched on the way a person's desktop does it: the
        # window manager sees the game it trusts go full screen and asks
        # the Game Mode daemon for the lease. The game only carries a hint.
        pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
        pw usershow _moderamen >/dev/null 2>&1 ||
            pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
        install -d -o _moderamen -g _moderamen -m 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
        # moderamend takes a lease only from the person's window manager: a
        # session component in the launch registry under its own uid. A seat
        # gets that line from portcullisd when the session starts; this
        # guest has no session, so the gate stands in for that one step.
        [ "${LUDUS_GATE_DISPOSABLE:-0}" = 1 ] || gate_abort "the Game Mode stage writes a registry line: disposable guests only"
        pw groupshow ludus-wm >/dev/null 2>&1 || pw groupadd ludus-wm -g 49990
        pw usershow ludus-wm >/dev/null 2>&1 ||
            pw useradd ludus-wm -u 49990 -g 49990 -d /nonexistent -s /usr/sbin/nologin
        grep -q '^49990 ' /var/run/atrium/app-registry 2>/dev/null ||
            printf '49990 atriumdev org.atrium.forum-wm session\n' >>/var/run/atrium/app-registry
        install -d -o ludus-wm -g ludus-wm -m 0755 /atrium/sockets/forum-ctl "$display/wm-state"
        install -o root -g wheel -m 0755 bin/moderamend bin/forum-wm bin/forum-ctl /usr/local/libexec/ludus-gate/
        : >/atrium/sockets/ostiarius/session-locked
        chmod 0644 /atrium/sockets/ostiarius/session-locked
        mode_wm=/var/run/atrium/moderamen-wm/moderamend-wm.sock
        mode_status=/var/run/atrium/moderamen-status/moderamend-status.sock
        ctl=/atrium/sockets/forum-ctl/forum-ctl.sock
        forum=$display/wm-state/forum.toml
        printf 'game_mode_auto_detect = true\ngame_mode_consented_hints = ["%s"]\n' "$game_c" >"$forum"
        chown ludus-wm:ludus-wm "$forum"
        chmod 0666 "$display/wm.sock" 2>/dev/null || true
        rm -f "$mode_wm" "$mode_status" "$ctl"
        started="$started moderamend forum-wm"
        daemon -f -u _moderamen -o "$display/moderamend.log" /usr/bin/env \
            MODERAMEN_WM_SOCKET="$mode_wm" MODERAMEN_STATUS_SOCKET="$mode_status" \
            MODERAMEN_FRESCOD_SOCK=/var/run/atrium/fresco-gamemode/fresco-gamemode.sock \
            MODERAMEN_LAMINAR_CTL="$work/no-laminar" \
            /usr/local/libexec/ludus-gate/moderamend </dev/null >/dev/null 2>&1 3>&-
        waited=0
        while [ ! -S "$mode_wm" ] && [ "$waited" -lt 15 ]; do sleep 1; waited=$((waited + 1)); done
        daemon -f -u ludus-wm -o "$display/forum-wm.log" /usr/bin/env USER=atriumdev \
            FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET="$display/wm.sock" \
            FORUM_CTL_SOCKET="$ctl" DISPLAY_SETTINGS_SOCKET="$display/wm-state/display-settings.sock" \
            FORUM_STATUS_SOCKET="$display/wm-state/forum-status.sock" MODERAMEN_WM_SOCK="$mode_wm" \
            FORUM_WM_SEAT=/atrium/sockets/ostiarius/active-session FORUM_CONFIG="$forum" \
            FORUM_STATE="$display/wm-state/forum-spaces.state" \
            FORUM_DISPLAYS="$display/wm-state/forum-displays.state" \
            /usr/local/libexec/ludus-gate/forum-wm </dev/null >/dev/null 2>&1 3>&-
        ask() { FORUM_CTL_SOCKET=$ctl /usr/local/libexec/ludus-gate/forum-ctl "$@" 2>&1 || true; }
        waited=0
        while [ "$(ask game-mode status)" != "game-mode inactive" ] && [ "$waited" -lt 20 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        check "Game Mode is off with no game on the screen" "game-mode inactive" "$(ask game-mode status)"

        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            timeout 200 /usr/local/bin/portcullis launch "$game_c" </dev/null >"$output/launch-mode.txt" 2>&1 3>&- &
        played=$!
        # The game's window is the only one, so the window manager gives it
        # the focus; then it is made full screen as Super+F does.
        waited=0
        while ! grep -q '^scene [0-9][0-9]* on ' "$output/launch-mode.txt" && kill -0 "$played" 2>/dev/null &&
            [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        ask surfaces >"$output/mode-surfaces.txt"
        # What the window manager can know of the game: the launch registry
        # as its user reads it.
        { ls -l /var/run/atrium/app-registry
          /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /bin/cat /var/run/atrium/app-registry
          ps -axo jid,uid,ucomm | grep -E 'yard|forum-wm|moderamend'
          grep -n 'forum-wm' /var/run/atrium/app-registry
          cat /atrium/sockets/ostiarius/active-session; ls -l /atrium/sockets/ostiarius/
        } >"$output/mode-registry.txt" 2>&1 || true
        check "the window manager did not switch Game Mode on for a game in a window" "game-mode inactive" \
            "$(ask game-mode status)"
        ask zoom >"$output/mode-zoom.txt"
        said=
        waited=0
        while [ "$waited" -lt 20 ]; do
            said=$(ask game-mode status)
            case $said in "game-mode active (auto) "*) break ;; esac
            sleep 1
            waited=$((waited + 1))
        done
        printf '%s\n' "$said" >"$output/mode-on.txt"
        ask surfaces >"$output/mode-surfaces-full.txt"
        check "the game full screen switched Game Mode on by itself" "game-mode active (auto)" \
            "$(printf '%s\n' "$said" | cut -d' ' -f1-3)"
        wait "$played" || true
        said=
        waited=0
        while [ "$waited" -lt 20 ]; do
            said=$(ask game-mode status)
            [ "$said" != "game-mode inactive" ] || break
            sleep 1
            waited=$((waited + 1))
        done
        check "Game Mode went off when the game ended" "game-mode inactive" "$said"
        pkill -x forum-wm || true
        pkill -x moderamend || true
        cp "$display/moderamend.log" "$display/forum-wm.log" "$output/" 2>/dev/null || true
        grep -c 'uid=65059' /var/log/atrium/portcullisd-ludus.log >"$output/mode-asked-portcullisd.txt" 2>/dev/null || true
        [ "$GATE_FAILS" = 0 ] || {
            tail -20 "$output/forum-wm.log"
            tail -20 "$output/moderamend.log"
            cat "$output/mode-surfaces.txt" "$output/mode-surfaces-full.txt"
            tail -8 "$output/launch-mode.txt"
        } 2>/dev/null || true
    fi
    if [ "$igpu" = 1 ]; then
        # One more play, and in the middle of it a reset charged to the
        # game: a probe on a descriptor minted for the same jail and
        # person makes the driver reset the graphics engine. The driver
        # then holds that person back for a minute; the executor waits
        # that out and the play ends as a play does.
        minted_before=$(grep -c 'client minted for jail' "$broker_log" || true)
        reset_rc=0
        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            timeout 480 /usr/local/bin/portcullis launch "$game_r" </dev/null >"$output/launch-reset.txt" 2>&1 3>&- &
        played=$!
        waited=0
        while [ "$(grep -c 'client minted for jail' "$broker_log" || true)" -le "$minted_before" ] &&
            kill -0 "$played" 2>/dev/null && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        # The probe starts only once the game has its scene and is
        # committing frames to it.
        waited=0
        while ! grep -q '^scene [0-9][0-9]* on ' "$output/launch-reset.txt" && kill -0 "$played" 2>/dev/null && [ "$waited" -lt 60 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        account=$(sed -n 's/.*gpu-brokerd: uid \([0-9][0-9]*\): client minted for jail \([0-9][0-9]*\) on .*/\2:\1/p' "$broker_log" | tail -1)
        echo "account $account (mint lines before: $minted_before)" >"$output/igpu-reset.txt"
        # While the game, its worker and its executor are all there:
        # which jails' /dev show the GPU's control node.
        jls jid name path | while read -r jid name path; do
            seen=no
            [ ! -e "$path/dev/atrium-gpu0ctl" ] || seen=yes
            echo "ctl $seen $name"
        done >"$output/igpu-ctl-play.txt" 2>&1 || true
        # When the reset came, to the second: the kernel's log has no
        # clock of the wall, so its count of finished recoveries is watched.
        resets_before=$(dmesg | grep -c 'recover: done' || true)
        (
            waited=0
            while [ "$(dmesg | grep -c 'recover: done' || true)" -le "$resets_before" ] && [ "$waited" -lt 240 ]; do
                sleep 0.5
                waited=$((waited + 1))
            done
            # Was the game still playing, and its executor still there?
            alive=0
            ! kill -0 "$played" 2>/dev/null || alive=1
            echo "reset seen $(date -u +%T) (recoveries before: $resets_before); play alive $alive; executors $(pgrep -f aqueduct-gpu-direct-worker | wc -l | tr -d ' ')" >"$output/igpu-reset-time.txt"
        ) &
        watcher=$!
        echo "probe started $(date -u +%T)" >>"$output/igpu-reset.txt"
        case "$account" in
            [1-9]*:[1-9]*) in_broker /usr/local/bin/ludus-gate-gpu-mint-exec "$account" /usr/local/bin/ludus-gate-si-privreg >>"$output/igpu-reset.txt" 2>&1 || true ;;
        esac
        echo "probe ended $(date -u +%T)" >>"$output/igpu-reset.txt"
        # Evidence only: what the driver logged, and what a new client of
        # the same person and of another person is told right after.
        dmesg | grep -E 'recover|charged' >"$output/igpu-reset-dmesg.txt" 2>&1 || true
        case "$account" in
            [1-9]*:[1-9]*)
                { in_broker /usr/local/bin/ludus-gate-gpu-mint-exec "$account" /usr/local/bin/ludus-gate-true; echo "same person: rc $?"
                  in_broker /usr/local/bin/ludus-gate-gpu-mint-exec "5:49991" /usr/local/bin/ludus-gate-true; echo "another person, another jail: rc $?"; } >"$output/igpu-reset-mints.txt" 2>&1 || true ;;
        esac
        wait "$played" || reset_rc=$?
        echo "play ended $(date -u +%T) rc $reset_rc" >>"$output/igpu-reset.txt"
        # An executor whose game gave up is still in its bounded wait for
        # the driver: it ends by itself, and is given the time to.
        waited=0
        while pgrep -f aqueduct-gpu-direct-worker >/dev/null 2>&1 && [ "$waited" -lt 90 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        echo "executors gone after $waited s more" >>"$output/igpu-reset.txt"
        kill "$watcher" 2>/dev/null || true
        wait "$watcher" 2>/dev/null || true
        cat "$output/igpu-reset-time.txt" >>"$output/igpu-reset.txt" 2>/dev/null || echo "reset not seen" >>"$output/igpu-reset.txt"
        dmesg | grep -E 'recover|charged' >"$output/igpu-reset-dmesg-end.txt" 2>&1 || true
        waited=0
        while pgrep -x ludus-worker >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
    fi
    pkill -x limend || true
    if [ "$sound" = 1 ]; then
        sleep 1
        pkill -x choragusd || true
        pkill -x lyrad || true
        # The yard's part of it: what Lamplighter played after is judged above.
        head -c "${quiet:-268435456}" "$mix" >"$output/lyra-mix.raw" 2>/dev/null || true
        cp "$display/lyrad.log" "$display/choragusd.log" "$output/" 2>/dev/null || true
        check "the launched game opened its stream at the audio service and knocked" ok "$(awk '
            $0 == "sound system" { played = 1 }
            $1 == "knocks" { knocks = $2 }
            END { print (played && knocks > 0) ? "ok" : "played " played " knocks " knocks }' "$output/launch.txt")"
        [ "$GATE_FAILS" = 0 ] || { tail -8 "$output/choragusd.log"; tail -8 "$output/lyrad.log"; } 2>/dev/null || true
    fi
    cp "$display/limend.log" /var/log/atrium/portcullisd-ludus.log "$display/frescod.log" "$output/" 2>/dev/null || true

    check "the game, launched the ordinary way, was given its scene by the system" 1 \
        "$(grep -c '^scene [0-9][0-9]* on ' "$output/launch.txt" || true)"
    # One worker and one game, each in a jail of its own, and the worker as
    # a user that is not root, limend, the game or the compositor's renderer
    # account: the instance's own.
    check "the worker limend started is in its own jail, as a user of its own" ok "$(awk -v limen="$limen_uid" '
        $3 == "ludus-worker" { wj = $1; wu = $2; workers++ }
        $3 == "yard" { gj = $1; gu = $2; games++ }
        END {
            if (workers == 1 && games == 1 && wj > 0 && gj > 0 && wj != gj && wu != gu && wu != 0 && wu != limen && wu != 65011)
                print "ok"
            else
                print "workers " workers " games " games " jails " wj " " gj " uids " wu " " gu
        }' "$output/processes-launch.txt")"
    worker_jail=$(awk '$3 == "ludus-worker" { print $1; exit }' "$output/processes-launch.txt")
    worker_name=$(awk -v jid="$worker_jail" '$1 == jid { print $2 }' "$output/jails-launch.txt")
    check "that jail has a memory ceiling" 1 \
        "$(grep -c "^jail:$worker_name:memoryuse:sigkill=" "$output/rctl-launch.txt" || true)"
    check "the screen was kept while the launched game stood still" 1 "$(ls "$output/run/screen-launch.png" 2>/dev/null | wc -l | tr -d ' ')"
    # Right held from frame 60 to 150 takes the ball to x = 2.19; every
    # commit was shown.
    check "the launched game finished with the right result" "0 ok" "$launch_rc $(awk '
        $1 == "at" && $2 == "ball" && $3 > 2.15 && $3 < 2.25 { ball = 1 }
        $1 == "commits" { commits = $2 }
        $1 == "shown" { shown = $2 }
        END { print (ball && commits > 100 && commits == shown) ? "ok" : "ball " ball " commits " commits " shown " shown }' "$output/launch.txt")"
    saved=$(sed -n 's/^saved ball //p' "$output/launch.txt" | head -1)
    check "the first play found no save and left one" "1 1" \
        "$(grep -c '^save none' "$output/launch.txt" || true) $(grep -c '^saved ball ' "$output/launch.txt" || true)"
    check "the second play started the ball where the first left it" "0 ${saved:-no save}" \
        "$again_rc $(sed -n 's/^restored ball //p' "$output/launch-again.txt" | head -1)"
    check "both plays' frames went to the screen through shared memory" "ok" "$(awk '
        /frames go through shared memory/ { shared++ }
        /no shared memory for frames/ { refused++ }
        END { print (shared >= 2 && !refused) ? "ok" : "shared " shared + 0 " refused " refused + 0 }' "$output/limend.log")"
    check "neither limend nor the worker panicked, was refused or left a frame undrawn" 0 \
        "$(cat "$output/limend.log" "$output/launch.txt" "$output/launch-again.txt" 2>/dev/null | grep -c -E 'panicked|REFUSED|DENIED|a frame was not drawn' || true)"
    [ "$GATE_FAILS" = 0 ] || {
        tail -15 "$output/launch.txt"
        tail -8 "$output/launch-again.txt" 2>/dev/null || true
        tail -15 "$output/limend.log" 2>/dev/null || true
        tail -25 /var/log/atrium/portcullisd-ludus.log 2>/dev/null || true
        cat "$output/keep-launch.txt" 2>/dev/null || true
    }
fi
if [ "$own" = 1 ]; then
    # Every worker said which adapter it drew with: ours, and nothing else.
    # The supervised pair say it to the supervisor, the launched one to its
    # game, which prints it.
    said=$(cat "$output/run/adapters.txt" 2>/dev/null | awk '{ $1 = ""; print }')
    [ "$launch" = 0 ] || said="$said
$(sed -n 's/^scene [^ ]* on //p' "$output/launch.txt" "$output/launch-again.txt" "$output/launch-mode.txt" 2>/dev/null)"
    printf '%s\n' "$said" >"$output/adapters-said.txt"
    cpu_drawn=$((2 + (2 * launch + mode) * (1 - igpu)))
    if [ "$igpu" = 1 ]; then
        check "every worker of the launched game drew on the GPU" "$((2 + mode))" \
            "$(sed -n 's/^scene [^ ]* on //p' "$output/launch.txt" "$output/launch-again.txt" "$output/launch-mode.txt" 2>/dev/null |
                grep -c 'atrium-vk-icd (amd:' || true)"
        check "each GPU executor was a jail from the broker (uid $igpu_broker_uid), on a descriptor minted for the client's jail with limits" \
            "$igpu_broker_uid 1 $((3 + mode)) $((3 + mode)) 0" \
            "$(broker_uids) $(grep -c '^gpu: proven_gpus=1 ' "$broker_status/drawing" 2>/dev/null || true) $(grep -c -E "gpu-brokerd: uid [1-9][0-9]* in [^ ]+ \(jail [1-9][0-9]*\) -> $gpu_direct/gpu-w-[0-9]+\$" "$broker_log" || true) $(grep -c -E 'gpu-brokerd: uid [1-9][0-9]*: client minted for jail [1-9][0-9]* on gpu0 \(1073741824 bytes, 8 queues, 4 address spaces\)$' "$broker_log" || true) $(($(grep -c 'REFUSED' "$broker_log" || true) - refused_before))"
        check "the executor's jail had no GPU node while it drew" "1 0" \
            "$(grep -c '^jail ' "$output/igpu-executor-dev.txt" 2>/dev/null || true) $(grep -c 'atrium-gpu' "$output/igpu-executor-dev.txt" 2>/dev/null || true)"
        check "during a play, of the game's, the worker's, the executor's and the broker's jails only the broker's was shown the control node" "1 0 1" \
            "$(grep -c "^ctl yes $broker_jail\$" "$output/igpu-ctl-play.txt" 2>/dev/null || true) $(grep '^ctl yes ' "$output/igpu-ctl-play.txt" 2>/dev/null | grep -vc " $broker_jail\$" || true) $(grep -c '^ctl no ' "$output/igpu-ctl-play.txt" 2>/dev/null | awk '{ print ($1 >= 3) }')"
        parse_isa_cache() {
            awk '
                /isa-cache:/ {
                    lines++
                    for (i = 1; i <= NF; i++) {
                        if ($i ~ /^hits_disk=/) { sub(/^hits_disk=/, "", $i); d += $i + 0 }
                        else if ($i ~ /^compiles=/) { sub(/^compiles=/, "", $i); c += $i + 0 }
                        else if ($i ~ /^rejects=/) { sub(/^rejects=/, "", $i); r += $i + 0 }
                    }
                }
                END { printf "%d %d %d %d\n", lines + 0, c + 0, d + 0, r + 0 }
            ' "$1" 2>/dev/null || echo "0 0 0 0"
        }
        cold_sum=$(parse_isa_cache "$output/igpu-cache-cold.txt")
        warm_sum=$(parse_isa_cache "$output/igpu-cache-warm.txt")
        persisted_bins=$(wc -l < "$output/igpu-cache-files-cold.txt" 2>/dev/null | tr -d ' ' || echo 0)
        # An app's compiled shaders are kept only in its person's open key
        # group. This guest's person has none, so both plays compile and
        # neither leaves a file behind, in the broker's store or at home.
        # That a play with an open key group starts warm is checked by
        # scripts/gpu-brokerd-persona-cache-vm-check.sh.
        check "with no key group open, a cold and a warm play both compile their shaders and no compiled shader is kept on disk" \
            "1 1 1 1 1 1 1 0" \
            "$(printf '%s %s %s\n' "$cold_sum" "$persisted_bins" "$warm_sum" | awk '{
                printf "%d %d %d %d %d %d %d",
                    ($1 >= 1), ($2 > 0), ($3 == 0), ($5 == 0),
                    ($6 >= 1), ($7 > 0), ($8 == 0)
            }') $(find /home/atriumdev/.atrium -name .gpu-cache 2>/dev/null | wc -l | tr -d ' ')"
        check "app and scene-worker jails do not mount the broker's shader store and app users receive Permission denied on read/write/symlink" \
            "4 8 1" \
            "$(grep -Ec '^(game|worker) (no-mountpoint|no-mount) ok$' "$output/igpu-cache-jail-isolation.txt" 2>/dev/null || true) $(grep -Ec '^host (atriumdev|worker) (ls|read|write|symlink) rc [1-9][0-9]* perm 1$' "$output/igpu-cache-jail-isolation.txt" 2>/dev/null || true) $(grep -c '^host clean ok$' "$output/igpu-cache-jail-isolation.txt" 2>/dev/null || true)"
        [ "$GATE_FAILS" = 0 ] || {
            tail -30 "$broker_log" 2>/dev/null || true
            cat "$output/igpu-cache-cold.txt" "$output/igpu-cache-warm.txt" "$output/igpu-cache-jail-isolation.txt" 2>/dev/null || true
        }
        # The reset in the middle of the fourth play: it was caused on the
        # game's own account, the executor was held back and said so, and
        # the play still ended with every frame it committed on the screen.
        grep -q 'play alive 1' "$output/igpu-reset.txt" ||
            echo "  the play had ended before the reset came: the step below proves nothing about the executor"
        check "a reset charged to the game came while it was playing, and the executor was held back" "1 1 1 1" \
            "$(grep -c '^PASS: direct WRITE_DATA' "$output/igpu-reset.txt" || true) $(grep -c 'play alive 1' "$output/igpu-reset.txt" || true) $(grep -c "charged to jail ${account%%:*} .*uid ${account##*:}:" "$output/igpu-reset-dmesg-end.txt" || true) $(grep -c 'holding this client back' "$broker_log" | awk '{ print ($1 >= 1) }')"
        check "the executor waited the hold out, drew again, and the play ended with every frame shown" "0 1 1 1" \
            "$reset_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-reset.txt" || true) $(awk '$1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print (s != "" && s == c) }' "$output/launch-reset.txt") $(awk -v frames="$reset_frames" '$1 == "commits" { print ($2 >= frames) }' "$output/launch-reset.txt")"
        [ "$GATE_FAILS" = 0 ] || { cat "$output/igpu-reset.txt" "$output/igpu-reset-mints.txt" "$output/igpu-reset-dmesg.txt"; tail -12 "$output/launch-reset.txt"; } 2>/dev/null || true
        # A descriptor minted with limits (the probe's own) is held to them:
        # address spaces, queues and buffers each stop at the limit.
        quota_rc=0
        in_broker /usr/local/bin/ludus-gate-gpu-mint-exec 0 /usr/local/bin/ludus-gate-si-quota >"$output/igpu-quota.txt" 2>&1 || quota_rc=$?
        check "a minted descriptor stops at the limits it was minted with" "0 1 1 1" \
            "$quota_rc $(grep -c '^PASS: VMs: 2, then EDQUOT' "$output/igpu-quota.txt") $(grep -c '^PASS: queues: 4, then EDQUOT' "$output/igpu-quota.txt") $(grep -c '^PASS: 64 MiB BOs: 16, then EDQUOT' "$output/igpu-quota.txt")"
        # Last, because it costs a reset of the graphics engine: a client's
        # command buffer cannot write a privileged register. The driver
        # charges that reset to the client, so the probe's second case
        # (a nested buffer claiming privilege) finds itself held back at
        # its next queue, which is the other thing checked here; that case
        # runs in the driver's own check, on the client node.
        priv_rc=0
        in_broker /usr/local/bin/ludus-gate-gpu-mint-exec 0 /usr/local/bin/ludus-gate-si-privreg >"$output/igpu-privreg.txt" 2>&1 || priv_rc=$?
        check "a client's commands cannot write a privileged register, and the reset is charged to it" "2 1 0 1" \
            "$priv_rc $(grep -c '^PASS: direct WRITE_DATA' "$output/igpu-privreg.txt") $(grep -c '^FAIL' "$output/igpu-privreg.txt") $(grep -c '^QUEUE_CREATE: Device busy' "$output/igpu-privreg.txt")"
        [ "$GATE_FAILS" = 0 ] || cat "$output/igpu-quota.txt" "$output/igpu-privreg.txt" 2>/dev/null || true
    fi
    check "every worker drew with Atrium's own driver" "$((2 + 2 * launch + mode)) 0" \
        "$(printf '%s\n' "$said" | grep -c 'atrium-vk-icd' || true) $(printf '%s\n' "$said" | grep -v '^ *$' | grep -vc 'atrium-vk-icd' || true)"
    # The CPU broker's log: set aside when the GPU's broker took over, or
    # still the service's own.
    [ "$igpu" = 1 ] || cp "$broker_log" "$output/gpu-broker.log" 2>/dev/null || true
    [ "$igpu" = 0 ] || cp "$broker_log" "$output/gpu-broker-igpu.log" 2>/dev/null || true
    # And each had an executor jail of its own from the broker.
    check "each worker on the CPU backend had an executor jail of its own" "$cpu_drawn" \
        "$(grep -c -E "gpu-brokerd: uid [1-9][0-9]* in [^ ]+ \(jail [1-9][0-9]*\) -> $gpu/gpu-w-[0-9]+\$" "$output/gpu-broker.log" || true)"
    # Each executor read its share from its own manifest and drew within it.
    check "every executor sized its threads to its share" "$cpu_drawn" \
        "$(grep -c "cpu share ${executor_cpu}%: drawing with $((executor_cpu / 100)) thread(s)" "$output/gpu-broker.log" || true)"
    # A process stopped by its limit shows as a frame of a second or more.
    if [ "$launch" = 1 ]; then
        longest=$(cat "$output/launch.txt" "$output/launch-again.txt" 2>/dev/null |
            awk '$1 == "frame-us" { n++; if ($6 + 0 > m) m = $6 + 0 } END { print n + 0, (m < 1000000) ? "under-1s" : m }')
        check "no frame of the launched game stood still" "2 under-1s" "$longest"
    fi
    if [ -n "${big:-}" ]; then
        # After every counted play, so that none of them shares the screen
        # or the driver with it.
        # A reset that came after its play had ended leaves the driver
        # holding the worker's user back for a minute from then.
        if grep -q 'play alive 0' "$output/igpu-reset.txt" 2>/dev/null; then
            echo "LUDUS_GATE big-play: waiting 65 s for the driver's hold to end"
            sleep 65
        fi
        # The counted plays' limend has been stopped; this play has its own.
        rm -f /atrium/sockets/limen/limend.sock
        daemon -f -u _limen -o "$display/limend-big.log" /usr/bin/env \
            LIMEN_SOCKET=/atrium/sockets/limen/limend.sock LIMEN_FRESCOD_ACTIVATION="$display/activation.sock" \
            /usr/local/libexec/ludus-gate/limend </dev/null >/dev/null 2>&1 3>&-
        waited=0
        while [ ! -S /atrium/sockets/limen/limend.sock ] && [ "$waited" -lt 20 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        # How often the driver wiped the shader cores at a change of owner,
        # and its longest wipe, before the play and after it: a wipe a
        # frame would show here as a count near the frames drawn.
        cleans() {
            echo "LUDUS_GATE big-play cleans $1: $(sysctl -n dev.atrium_gpu_amd_rdna2.0.cleans 2>/dev/null || echo unread) longest-ms $(sysctl -n dev.atrium_gpu_amd_rdna2.0.clean_ms_max 2>/dev/null || echo unread)"
        }
        cleans before | tee "$output/big-play-cleans.txt"
        big_rc=0
        /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
            HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
            timeout 300 /usr/local/bin/portcullis launch "$game_b" </dev/null >"$output/launch-big.txt" 2>&1 3>&- || big_rc=$?
        cleans after | tee -a "$output/big-play-cleans.txt"
        echo "LUDUS_GATE big-play $big: exit $big_rc, $(grep -c '' "$output/launch-big.txt") lines"
        grep -E '^(frame-us|draw-us|show-us|scene |presented|shown|adapter|crates|rows|commits|waver|joints|fountain|sprays|looks|lights|shadowed)' "$output/launch-big.txt" | sed 's/^/LUDUS_GATE big-play /'
        if [ "$figure" != 0 ]; then
            # The fountain sprayed on the GPU: its emitter sent every step
            # of the play, each frame blended and shown.
            # The ball drawn by the yard's own stage, which the worker
            # admitted and the GPU's compiler took: every frame shown.
            check "the yard's ball is drawn by the yard's own surface stage on the GPU" "0 1 1 1" \
                "$big_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-big.txt" || true) $(awk '$1 == "looks" { l = $2 } $1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print l + 0, (s != "" && s == c) + 0 }' "$output/launch-big.txt")"
            # The lamp, and the spot with its shadow map, where the big
            # play is lit: both in the level and every frame shown.
            [ "$lit" = 0 ] || check "the yard's lamp and its spot that casts shadows light it on the GPU" "0 1 2 1 1" \
                "$big_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-big.txt" || true) $(awk '$1 == "lights" { l = $2 } $1 == "shadowed" { d = $2 } $1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print l + 0, d + 0, (s != "" && s == c) + 0 }' "$output/launch-big.txt")"
            check "the yard's fountain sprays on the GPU" "0 1 1 $big_steps 1" \
                "$big_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-big.txt" || true) $(awk '$1 == "fountain" { f = $2 } $1 == "sprays" { n = $2 } $1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print f + 0, n + 0, (s != "" && s == c) + 0 }' "$output/launch-big.txt")"
            # The waver swayed by its cooked clip, on the GPU: two joints
            # of its three sent every step of the play, and the last
            # version committed was shown.
            check "the yard's waver sways by its clip on the GPU" "0 1 1 $((2 * big_steps)) 1" \
                "$big_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-big.txt" || true) $(awk '$1 == "waver" { w = $2 } $1 == "joints" { j = $2 } $1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print w + 0, j + 0, (s != "" && s == c) + 0 }' "$output/launch-big.txt")"
        fi
        if [ "$pile" = 1 ]; then
            # The pile fell as rows of one batch, on the GPU, and the last
            # version committed was shown: every crate's row was sent again
            # at least ten times while it fell.
            check "a pile of $LUDUS_GATE_BIG_CRATES crates is drawn as one batch on the GPU" "0 1 $LUDUS_GATE_BIG_CRATES 1 1" \
                "$big_rc $(grep -c '^scene [0-9][0-9]* on atrium-vk-icd (amd:' "$output/launch-big.txt" || true) $(awk -v want="$LUDUS_GATE_BIG_CRATES" '$1 == "crates" { n = $2 } $1 == "rows" { r = $2 } $1 == "shown" { s = $2 } $1 == "commits" { c = $2 } END { print n + 0, (r >= 10 * want) + 0, (s != "" && s == c) + 0 }' "$output/launch-big.txt")"
        fi
        # Its worker says its timings as it ends, in limend's log.
        waited=0
        while pgrep -x ludus-worker >/dev/null 2>&1 && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        pkill -x limend || true
        cp "$display/limend-big.log" "$output/limend-big.log" 2>/dev/null || true
        # What the broker and its executor said during this play.
        cp "$broker_log" "$output/gpu-broker-big.log" 2>/dev/null || true
        [ "$big_rc" = 0 ] || tail -8 "$output/limend-big.log" | sed 's/^/LUDUS_GATE big-play limend said: /'
        [ "$big_rc" = 0 ] || tail -5 "$output/launch-big.txt" | sed 's/^/LUDUS_GATE big-play said: /'
    fi
    if [ "$fixtures" != 0 ]; then
        # Each file of the renderer's device tests is an app of its own:
        # the test program, the shaders, and the worker's driver. It is
        # launched by a person like any app, and its only way to the GPU
        # is its door. Its tests run one at a time and say which adapter
        # they drew on.
        fixture_seconds=${LUDUS_GATE_FIXTURE_SECONDS:-1500}
        while read -r name tests; do
            fix=org.atrium.ludus.fixture-$name
            tree=$work/$fix
            install -d -m 0755 "$tree/bin" "$tree/shaders" "$tree/tmp" "$tree/usr/local/share/vulkan/icd.d"
            install -m 0755 "bin/ludus-fixture-$name" "$tree/bin/fixture-$name"
            install -m 0644 shaders/*.spv "$tree/shaders/"
            cp -R shaders/probe "$tree/shaders/probe" || gate_abort "the kit lacks the stages the probe's test needs"
            cp -R "$work/$worker/lib" "$tree/lib"
            cp "$work/$worker/usr/local/share/vulkan/icd.d/"*.json "$tree/usr/local/share/vulkan/icd.d/"
            if [ "$only" = 0 ]; then
                manifest "$tree" "$fix" "Ludus renderer tests ($name)" "fixture-$name" 2048M vulkan-socket 400
                seal "$tree" "$fix" "fixture-$name" "ludus-fixture-$name"
            else
                # The entry runs the named tests of the program beside it.
                install -m 0755 bin/ludus-fixture-only "$tree/bin/fixture-only"
                install -m 0644 only.txt "$tree/only.txt"
                manifest "$tree" "$fix" "Ludus renderer tests ($name, some)" fixture-only 2048M vulkan-socket 400
                awk -v c="bin/fixture-$name" '{ print } /^entry = / { print "commands = [\"" c "\"]" }' "$tree/atrium.toml" >"$tree/atrium.toml.new" &&
                    mv "$tree/atrium.toml.new" "$tree/atrium.toml"
                seal "$tree" "$fix" fixture-only ludus-fixture-only
            fi
            /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
                HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
                /usr/local/bin/portcullis policy grant "$fix" </dev/null >"$output/install/$fix-grant.txt" 2>&1 ||
                gate_abort "the person's grant of $fix failed: $(tail -1 "$output/install/$fix-grant.txt")"
            fix_rc=0
            /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
                HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
                timeout "$fixture_seconds" /usr/local/bin/portcullis launch "$fix" </dev/null >"$output/fixture-$name.txt" 2>&1 3>&- || fix_rc=$?
            echo "LUDUS_GATE fixture-$name: exit $fix_rc, $(grep -c '' "$output/fixture-$name.txt") lines"
            grep -E '^(adapter:|test result:|test .* (ok|FAILED)$|fountain aged|cloud:|sprayed-us|a batch of|10,000 crates)|panicked at' "$output/fixture-$name.txt" |
                sort -u | head -60 | sed "s/^/LUDUS_GATE fixture-$name /"
            if [ "$only" = 0 ]; then
                check "the renderer's $name tests pass on the GPU in a jail" "0 $tests 0 1" \
                    "$fix_rc $(sed -n 's/^test result: ok\. \([0-9]*\) passed; \([0-9]*\) failed.*/\1 \2/p' "$output/fixture-$name.txt" | head -1) $(grep -c '^adapter: atrium-vk-icd (amd:' "$output/fixture-$name.txt" | awk '{ print ($1 >= 1) + 0 }')"
            else
                # Every run's own count, added up: runs made, tests passed,
                # tests failed, and that each run drew on the GPU.
                said="$fix_rc $(grep -c '^fixture-only: run [0-9]* ended' "$output/fixture-$name.txt") $(awk '/^test result: / { for (i = 1; i < NF; i++) { if ($(i + 1) == "passed;") p += $i; if ($(i + 1) == "failed;") f += $i } } END { print p + 0, f + 0 }' "$output/fixture-$name.txt") $(grep -c '^adapter: atrium-vk-icd (amd:' "$output/fixture-$name.txt")"
                if [ "$LUDUS_GATE_ONLY_EXPECT" = pass ]; then
                    check "$tests of the renderer's $name tests pass $only times over on the GPU" "0 $only $((only * tests)) 0 $only" "$said"
                else
                    check "$tests of the renderer's $name tests fail $only times over on the GPU, as they must in this arm" "0 $only 0 $((only * tests)) $only" "$said"
                fi
            fi
            [ "$fix_rc" = 0 ] || tail -12 "$output/fixture-$name.txt" | sed "s/^/LUDUS_GATE fixture-$name said: /"
        done <fixtures.txt
        # Their executors end with them.
        waited=0
        while ps -axo ucomm | grep -q -E '^(aqueduct-gpu-worker|aqueduct-gpu-direct)' && [ "$waited" -lt 30 ]; do
            sleep 1
            waited=$((waited + 1))
        done
        cp "$broker_log" "$output/gpu-broker-fixtures.log" 2>/dev/null || true
        if [ "$only" != 0 ]; then
            # Which arm the executor itself says it ran: its word, not the
            # gate's switch.
            grep -h 'rdna2 kill export' "$broker_log" /var/log/atrium/*.log 2>/dev/null | sort | uniq -c | sed 's/^/LUDUS_GATE executor said: /'
            arm=on
            [ "${LUDUS_GATE_NO_KILL_EXPORT:-0}" != 1 ] || arm=off
            check "the executor says its export for discarding shaders is $arm, and never the other" "$arm" \
                "$(grep -h 'rdna2 kill export: ' "$broker_log" /var/log/atrium/*.log 2>/dev/null | sed -n -e 's/.*rdna2 kill export: on$/on/p' -e 's/.*rdna2 kill export: OFF (test only)$/off/p' | sort -u | tr '\n' ' ' | sed 's/ $//')"
        fi
    fi
    stop_broker
    cp "$output/gpu-supervisor.log" "$output/gpu-supervisor-end.log" 2>/dev/null || true
    [ "$GATE_FAILS" = 0 ] || tail -40 "$output/gpu-broker.log"
fi
ps -axo jid,uid,ruid,ucomm >"$output/processes-after.txt"
check "no scene worker, executor or game is left" 0 "$(awk '$4 == "ludus-worker" || $4 == "yard" || $4 == "aqueduct-gpu-worker" || $4 ~ /^aqueduct-gpu-direct/' "$output/processes-after.txt" | wc -l | tr -d ' ')"
if [ "${LUDUS_GATE_READBACK_COMPARE:-0}" != 0 ]; then
    # Count and median microseconds of a frame's drawing, read back for a
    # check and as shown, one line a worker. Not a counted check.
    grep -h -E 'readback-us|hand-over-us|parts-us|shadow-map|shown-frame|longest-draws' "$output/limend.log" "$output"/run/*.log 2>/dev/null >"$output/readback-compare.txt" || true
    sed 's/^/LUDUS_GATE /' "$output/readback-compare.txt"
    [ ! -s "$output/limend-big.log" ] ||
        grep -h -E 'readback-us|hand-over-us|parts-us|probe-run|probing|shadow-map|shown-frame|longest-draws' "$output/limend-big.log" | sed 's/^/LUDUS_GATE big-play /'
    [ -s "$output/readback-compare.txt" ] || echo "LUDUS_GATE readback-us: no worker reported"
fi
cp "$kit/inventory.txt" "$output/" 2>/dev/null || true
ended=1
gate_end
