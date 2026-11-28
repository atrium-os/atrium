#!/bin/sh
set -eu
W=$(cd "$1" && pwd)
B=$(cd "$2" && pwd)
D=$(cd "$3" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
case "${4:-}" in
    '') folder=atrium-daily; archive=atrium-amd64-daily.tar.gz;;
    --compositor-only) folder=atrium-compositor; archive=atrium-amd64-compositor.tar.gz;;
    *) echo "unknown package option: $4" >&2; exit 2;;
esac
P=$D/$folder
mkdir "$P"
mkdir "$P/runtime"
for b in atrium-portcullisd-bootstrap portcullisd frescod; do
    file "$B/$b" | grep -q 'ELF 64-bit.*x86-64.*FreeBSD'
    install -m 0755 "$B/$b" "$P/runtime/$b"
done
cat "$W/frescod/etc/services.d/40-atrium-frescod.toml" "$here/headless-profile.toml" > "$P/40-atrium-frescod.toml"
cp "$here/install-compositor.sh" "$here/desktop.sh" "$here/frescod-policy.awk" "$here/atrium-dev-check" "$here/atrium-dev-desktop" "$P/"
sh "$here/stage-session-bar.sh" "$W" "$B" "$P"
git -C "$W" rev-parse HEAD >"$P/ATRIUM-REVISION"
if [ "$folder" = atrium-daily ]; then
    mkdir -p "$P/scripts" "$P/fenestrad/etc/rc.d" "$P/bin"
    for b in atrium-paint atrium-sheets officina-convert fenestrad fenestra-shell fenestra-session; do
        file "$B/$b" | grep -q 'ELF 64-bit.*x86-64.*FreeBSD'
        cp "$B/$b" "$P/bin/"
    done
    cp "$here/daily.sh" "$here/paint.toml" "$P/"
    cp "$W/atrium-sheets/atrium.toml" "$P/sheets.toml"
    cp "$W/etc/atrium.pf" "$P/"
    cp "$W/scripts/fenestra-service.sh" "$P/scripts/"
    cp "$W/fenestrad/etc/rc.d/atrium_fenestrad" "$P/fenestrad/etc/rc.d/"
    git -C "$W" diff HEAD -- atrium-paint/Cargo.lock atrium-sheets/Cargo.lock officina-convert/Cargo.lock fenestrad/Cargo.lock fenestra-session/Cargo.lock >"$P/lockfile.patch"
fi
(cd "$P" && shasum -a 256 sesstest runtime/*) >"$P/SHA256-BINARIES"
if [ -d "$P/bin" ]; then (cd "$P" && shasum -a 256 bin/*) >>"$P/SHA256-BINARIES"; fi
COPYFILE_DISABLE=1 tar --format ustar --no-xattrs --no-acls --no-fflags --no-mac-metadata -C "$D" -czf "$D/$archive" "$folder"
shasum -a 256 "$D/$archive"
