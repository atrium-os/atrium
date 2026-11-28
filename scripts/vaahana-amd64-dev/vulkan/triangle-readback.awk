# Extract the one tightly packed RGBA8 frame and independently check its colors.
$1 == "RGBA8" {
    frames++
    if (NF != 3 || $2 != "8x8" || length($3) != 512 || $3 ~ /[^0-9a-f]/) { malformed = 1; next }
    for (i = 0; i < 64; i++) {
        color = substr($3, i * 8 + 1, 8)
        if (color == "ff3333ff") red++
        if (color == "0000ffff") blue++
        if ((i == 27 && color != "ff3333ff") || (i == 0 && color != "0000ffff")) malformed = 1
    }
    digits = "0123456789abcdef"
    for (i = 1; i <= 512; i += 2)
        printf "%c", (index(digits, substr($3, i, 1)) - 1) * 16 + index(digits, substr($3, i + 1, 1)) - 1
}
END { if (frames != 1 || malformed || red != 8 || blue != 56) exit 1 }
