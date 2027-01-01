#!/bin/bash
# bash start77.sh   Shankar starts the iGPU test kit next77 with this, in a terminal of their own.
# Cold boot 3 of 3. It starts the power logger (sudo), quits the Claude app, submits the kit to the box queue and shows how it goes.
# Nothing is submitted unless every check before it passed. The kit itself is not changed.
set -u
T=${T:-$HOME/atrium-vm-amd64/igpu-tools}; KIT=$T/next77; BOX=${BOX:-/data/booking/box}
APPS='claude-desktop|antigravity-app|language_server|firefox|chrome|UnrealEditor|steam|heroic|code'	# as in the kit's run.sh
no() { echo; echo "NOT STARTED: $*"; exit 1; }
cd "$KIT" || no "the kit's folder is missing"
md5sum -c --quiet MANIFEST.md5 || no "the kit's files have changed"
bash capture.sh status | grep -q '^CAPTURE ON' || no "crash recording is off. Run: sudo bash $KIT/capture.sh on"
[ ! -e "$T/POWER-CYCLE-OWED" ] || [ "$(head -1 "$T/POWER-CYCLE-OWED")" != "$(cat /proc/sys/kernel/random/boot_id)" ] || no "the machine has to be powered off fully first"
[ "$(head -1 "$T/POWERED-OFF" 2>/dev/null)" = "$(cat /proc/sys/kernel/random/boot_id)" ] || no "the machine was started again since Claude noted the power-off. Tell Claude"
s=$("$BOX" status) && [ "$(grep -cx '  none' <<< "$(sed '/^Reservations/,$d' <<< "$s")")" = 2 ] || no "another job is running or waiting on this machine"
[ "$(grep -cE '\.lock: free$' <<< "$s")" = 2 ] || no "another job holds the machine"
# A logger runs 3 h and a run needs up to 2 h of it: a young one is kept, an old one has to go first.
old=$(pgrep -of '^bash powerlog.sh' | xargs -r ps -o etimes= -p | tr -d ' ')
[ -z "$old" ] || [ "$old" -lt 3000 ] || no "the power logger from before is still running. Press Ctrl-C in its terminal, or wait until $(date -d "+$((10810 - old)) seconds" +%H:%M) when it ends by itself. Then start this again"
echo "Quitting the Claude app."
pkill -x claude-desktop
for i in $(seq 1 30); do a=$(ps -eo comm= | grep -xE "$APPS" | sort -u | tr '\n' ' '); [ -n "$a" ] || break; sleep 1; done
[ -z "$a" ] || no "still open: $a. Close it and start this again"
echo "The Claude app is closed."
if [ -z "$old" ]; then echo "Starting the power logger. It needs your password."; sudo -b bash powerlog.sh > power.log || no "the power logger did not start"; sleep 3; fi
[ $(($(date +%s) - $(stat -c %Y power.log))) -lt 5 ] && grep -q '^# max' power.log && [ "$(wc -l < power.log)" -ge 4 ] || no "the power logger is not recording"
n=$(wc -l < STATUS 2>/dev/null || echo 0)
"$BOX" submit --who atrium-igpu --mem 14 -q alone --gpu --time 3h -- bash "$KIT/run.sh" 3 || no "the queue refused the run"
echo; echo "STARTED at $(date +%H:%M). It takes about 1 hour. Keep this window open, and Claude, Antigravity and Firefox closed."
m=$n; while :; do t=$(wc -l < STATUS); if [ "$t" -gt "$m" ]; then sed -n "$((m + 1)),${t}p" STATUS; m=$t; fi
  tail -n +$((n + 1)) STATUS | grep -qE ' (FINISHED|ENDED)' && break; sleep "${EVERY:-5}"; done
echo; echo "THE RUN IS OVER. Open the Claude app and write \"done\". Please don't power off yet."
