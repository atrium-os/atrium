# Gather only the shipped compositor keys needed by this daily profile.
NR==FNR {
    if ($0 ~ /^key[[:space:]]*=[[:space:]]*"FRESCOD_(PEER_[A-Z_]+|HEADLESS_(PNG|OUTPUTS|SEAT))"[[:space:]]*$/) {
        split($0,parts,"\""); key=parts[2]
        if (key in required) bad=1
        required[key]=1; ordered[++count]=key
    }
    next
}
/^\[/ { env_section=($0=="[env]"); in_keys=0 }
env_section && /^allowed_keys = \[$/ { arrays++; in_keys=1; print; next }
in_keys && /^\]/ {
    for (i=1;i<=count;i++) if (!(ordered[i] in present)) print "    \"" ordered[i] "\","
    in_keys=0
}
in_keys && /^[[:space:]]*"/ { split($0,parts,"\""); present[parts[2]]=1 }
{ print }
END { if (bad || arrays!=1 || count!=13 || in_keys) exit 1 }
