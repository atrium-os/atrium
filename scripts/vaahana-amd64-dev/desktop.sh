#!/bin/sh
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
r=/var/run/atrium/dev-desktop
f=$r/frames
wait_path() {
    count=0
    until test "$1" "$2"; do
        count=$((count+1))
        if [ "$count" -ge 120 ]; then echo "timed out waiting for $2" >&2; return 1; fi
        sleep 1
    done
}
wait_path -S /atrium/sockets/portcullis/portcullis.sock
wait_path -S /var/run/atrium/jaild.sock
owner=root
if [ -r /etc/atrium/vaahana-desktop-owner ]; then
    owner=$(cat /etc/atrium/vaahana-desktop-owner)
    test "$owner" = atriumdev
    f=/var/lib/atrium/jails/frescod/frames
    for app in org.atrium.forum-wm org.atrium.forum-dock org.atrium.paint org.atrium.sheets; do
        su -l atriumdev -c "/usr/local/bin/portcullis policy grant $app"
    done
else
    cd "$f"
    daemon -f -u _frescod -o /var/log/atrium/dev-fresco.log env FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock FRESCOD_RENDERER=compute FRESCOD_SPLIT=1 FRESCOD_HEADLESS_SEAT=1 FRESCOD_HEADLESS_OUTPUTS=800x600 FRESCOD_HEADLESS_PNG="$f/screen" FRESCO_COMPUTE_CACHE=/usr/local/share/atrium/fresco-kernels /usr/local/bin/frescod
fi
wait_path -s "$f/screen.png"
sha256 -q "$f/screen.png" >"$r/baseline.sha256"
launch() {
    daemon -f -u "$owner" -o "/var/log/atrium/dev-$1.log" /usr/local/bin/portcullis launch --no-prompt "org.atrium.$1"
}
launch forum-wm
# Portcullis assigns the signed WM a uid. Only that uid may bind its sockets.
i=0
while [ "$i" -lt 120 ]; do
    uid=$(awk -v owner="$owner" '$2==owner && $3=="org.atrium.forum-wm" && $1 ~ /^[0-9]+$/ && $1>=50000 && $1<65000 {print $1; exit}' /var/run/atrium/app-registry)
    [ -z "$uid" ] || break
    i=$((i+1))
    sleep 0.1
done
test -n "$uid"
for dir in forum-ctl display-settings forum-status; do chown "$uid" "/atrium/sockets/$dir"; done
# If mount/exec completed before ownership was provisioned, retry the WM.
sleep 2
if ! pgrep -x forum-wm >/dev/null && [ ! -S /atrium/sockets/forum-ctl/forum-ctl.sock ]; then launch forum-wm; fi
wait_path -S /atrium/sockets/forum-ctl/forum-ctl.sock
if [ "$owner" = atriumdev ]; then
    # The authenticated, declared session component owns Chrome.
    answer=$(timeout 30 chroot -u _ostiarius -g _ostiarius -G _ostiarius / /usr/local/libexec/atrium/dev-session-client /atrium/sockets/portcullis/portcullis.sock launch app-org-atrium-forum-bar atriumdev)
    echo "$answer"
    # Its jail has the uid it runs as at the end of its name.
    launched=$(printf '%s\n' "$answer" | sed -nE 's/^SessionComponentLaunched \{ pid: ([1-9][0-9]*), jid: [0-9]+, jail_name: "(app-org-atrium-forum-bar-[0-9]+)" \}$/\1 \2/p')
    bar_pid=${launched% *} bar_jail=${launched#* }
    test -n "$bar_pid"
    # Exec jails report a zero JID sentinel. Resolve the jail and session owner
    # from the kernel and broker before starting the next desktop component.
    bar_ready() {
        bar_jid=$(jls -j "$bar_jail" jid 2>/dev/null) || return 1
        [ "$bar_jid" -gt 0 ] || return 1
        ps -p "$bar_pid" -o jid= -o uid= -o ruid= -o ucomm= | awk -v j="$bar_jid" '
            NR==FNR {if ($2=="atriumdev" && $3=="org.atrium.forum-bar" && $4=="session") marked[$1]=1; next}
            $1==j && $2==$3 && marked[$2] && $4=="forum-bar" {found=1}
            END {exit !found}' /var/run/atrium/app-registry -
    }
    attempt=0
    until bar_ready; do
        attempt=$((attempt+1))
        if [ "$attempt" -ge 30 ]; then echo 'Registered Forum bar process unavailable' >&2; exit 1; fi
        sleep 1
    done
else
    launch forum-bar
fi
launch forum-dock
