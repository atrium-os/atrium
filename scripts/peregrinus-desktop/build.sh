#!/bin/sh
# build.sh OUT.exe: winmenu.c with clang and lld-link, no Windows SDK.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
bin="${LLVM:+$LLVM/}"
w="$(mktemp -d)"; trap 'rm -rf "$w"' EXIT
def() { lib="$1"; shift; { echo "LIBRARY $lib.dll"; echo EXPORTS; printf '%s\n' "$@"; } > "$w/$lib.def"
        "${bin}llvm-dlltool" -m i386:x86-64 -d "$w/$lib.def" -l "$w/$lib.lib"; }
def kernel32 GetStdHandle WriteFile ExitProcess
def user32 RegisterClassExW CreateWindowExW ShowWindow GetMessageW TranslateMessage DispatchMessageW \
    DefWindowProcW DestroyWindow PostQuitMessage CreateMenu CreatePopupMenu AppendMenuW GetSysColor
"${bin}clang" --target=x86_64-pc-windows-msvc -ffreestanding -fno-builtin -fno-stack-protector \
    -mno-stack-arg-probe -O2 -Wall -Werror -c "$here/winmenu.c" -o "$w/o.obj"
"${bin}lld-link" /subsystem:windows /entry:mainCRTStartup /nodefaultlib "$w/o.obj" "$w/kernel32.lib" "$w/user32.lib" "/out:$1"
