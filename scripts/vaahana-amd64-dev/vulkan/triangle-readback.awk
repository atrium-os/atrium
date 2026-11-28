# Barycentric numerators at Vulkan pixel centers for (2,2), (6,2), (4,6).
# All vertex color deltas are multiples of the denominator, 16.
function expected(x, y,   a,b,c) {
    c = 4*y - 6
    b = 4*x - 2*y - 3
    a = 16-b-c
    if (a <= 0 || b <= 0 || c <= 0) return "0000ffff"
    if (workload != "vertex-color") return "ff3333ff"
    return sprintf("%02x%02x%02x%02x", (224*a+32*b+96*c)/16, (32*a+208*b+64*c)/16, \
                   (64*a+96*b+224*c)/16, (48*a+176*b+240*c)/16)
}
# Extract the one tightly packed RGBA8 frame and independently check its colors.
$1 == "RGBA8" {
    frames++
    if (NF != 3 || $2 != "8x8" || length($3) != 512 || $3 ~ /[^0-9a-f]/) { malformed = 1; next }
    for (i = 0; i < 64; i++) {
        color = substr($3, i * 8 + 1, 8)
        if (color != expected(i % 8, int(i/8))) malformed = 1
    }
    digits = "0123456789abcdef"
    for (i = 1; i <= 512; i += 2)
        printf "%c", (index(digits, substr($3, i, 1)) - 1) * 16 + index(digits, substr($3, i + 1, 1)) - 1
}
END { if (frames != 1 || malformed) exit 1 }
