#!/bin/sh
# The Vulkan loader opens the ICD with dlopen. A PIE's startup code cannot
# resolve the application's main in this context, even if its ELF type is DYN.
set -eu
elf=$("${LLVM_READELF:-/opt/homebrew/opt/llvm/bin/llvm-readelf}" -Whl --dyn-syms "$1")
if ! printf '%s\n' "$elf" | awk '
    $1 == "Type:" && $2 == "DYN" { shared = 1 }
    $1 == "Entry" && $2 == "point" && $3 == "address:" && $4 == "0x0" { noentry = 1 }
    $1 == "INTERP" || ($7 == "UND" && $8 ~ /^(main|__libc_start1)(@|$)/) { startup = 1 }
    $7 != "UND" && $8 == "vk_icdGetInstanceProcAddr" { lookup = 1 }
    $7 != "UND" && $8 == "vk_icdNegotiateLoaderICDInterfaceVersion" { negotiate = 1 }
    END { exit !(shared && noentry && !startup && lookup && negotiate) }
'; then
    echo "expected a Vulkan ICD with loader exports and no executable startup: $1" >&2
    exit 1
fi
