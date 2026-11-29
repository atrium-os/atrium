# Merge the Aqueduct client and F6 entries into the commissioned guest's existing policy.
/^\[/ { section = $0; array = "" }
section == "[mount_sources]" && /^ro_paths = \[$/ {
    array = "mount"; mounts++; print
    print "    \"/atrium/sockets/aqueduct-gpu\","
    print "    \"/atrium/sockets/fresco-gpu\","
    next
}
section == "[env]" && /^allowed_keys = \[$/ {
    array = "env"; envs++; print
    print "    \"FRESCOD_GPU_SOCK\","
    next
}
/^\]/ { array = "" }
array == "mount" && /^[[:space:]]*"\/atrium\/sockets\/(aqueduct-gpu|fresco-gpu)",[[:space:]]*(#.*)?$/ { next }
array == "env" && /^[[:space:]]*"FRESCOD_GPU_SOCK",[[:space:]]*(#.*)?$/ { next }
{ print }
END { if (mounts != 1 || envs != 1) exit 1 }
