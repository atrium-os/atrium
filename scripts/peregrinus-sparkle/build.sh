#!/bin/sh
# Build sparkle.exe into a folder: build.sh <folder>. Needs clang, lld-link and llvm-dlltool.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"; out="${1:?a folder}"; t="$(mktemp -d)"
trap 'rm -rf "$t"' EXIT
{ echo "LIBRARY kernel32.dll"; echo EXPORTS; for f in GetStdHandle WriteFile ExitProcess GetCommandLineA LoadLibraryA \
    GetProcAddress CreateEventA SetEvent WaitForSingleObject; do echo $f; done; } > "$t/k.def"
"${LLVM_DLLTOOL:-llvm-dlltool}" -m i386:x86-64 -d "$t/k.def" -l "$t/k.lib"
clang --target=x86_64-pc-windows-msvc -O2 -fno-stack-protector -mno-stack-arg-probe -fno-builtin -Wall \
    -c "$here/sparkle.c" -o "$t/s.obj"
lld-link /entry:mainCRTStartup /subsystem:console /nodefaultlib /dynamicbase "$t/s.obj" "$t/k.lib" /out:"$out/sparkle.exe"
