#!/bin/sh
# Run a CLI as the commissioned desktop owner without acquiring its console.
set -eu
group=$(id -gn atriumdev)
exec /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
    HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin "$@"
