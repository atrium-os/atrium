#!/bin/sh
# Build the maker of Tessera volumes for the tests: sh build.sh OUT
# With the C core's own list of files (atrium-tessera/core/Makefile), and
# nothing but a C compiler.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
CORE="$(cd "$HERE/../../../../atrium-tessera/core" && pwd)"
SOURCES=$(sed -n '/^SRCS=/,/[^\\]$/p' "$CORE/Makefile" | tr -d '\\' |
    sed 's/^SRCS=//' | tr -s ' \t\n' '\n' | grep '\.c$' | sed "s|^|$CORE/src/|")
[ -n "$SOURCES" ] || { echo "no SRCS in $CORE/Makefile" >&2; exit 1; }
# shellcheck disable=SC2086
"${CC:-cc}" -O2 -g -fno-strict-aliasing -w -I"$HERE" -I"$CORE/include" \
    -I"$CORE/src" -o "$1.$$" "$HERE/volume.c" $SOURCES
mv "$1.$$" "$1"
