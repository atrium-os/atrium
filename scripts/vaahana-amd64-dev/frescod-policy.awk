# Extend only the daily guest's [env].allowed_keys, retaining its other policy.
/^\[/ { env_section = ($0 == "[env]"); in_keys = 0 }
env_section && /^allowed_keys = \[$/ {
    ++arrays
    in_keys = 1
    print
    print "    \"FRESCOD_HEADLESS_PNG\","
    print "    \"FRESCOD_HEADLESS_OUTPUTS\","
    print "    \"FRESCOD_HEADLESS_SEAT\","
    next
}
in_keys && /^\]/ { in_keys = 0 }
in_keys && /^[[:space:]]*"FRESCOD_HEADLESS_(PNG|OUTPUTS|SEAT)",[[:space:]]*$/ { next }
{ print }
END { if (arrays != 1) exit 1 }
