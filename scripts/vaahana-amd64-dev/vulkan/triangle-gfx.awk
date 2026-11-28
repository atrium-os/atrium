# Correlate the new physical graphics queue, its completed fence and its teardown.
{
    slot = ""
    for (i = 1; i <= NF; i++)
        if ($i ~ /^uq[0-9]+:?$/) { slot = $i; sub(/:$/, "", slot); break }
}
slot != "" && /added \(gfx\):/ { added[slot] = 1; retired[slot] = 0 }
slot != "" && added[slot] && /removed \(seq [1-9][0-9]*, fence [1-9][0-9]*\)/ { retired[slot] = 1 }
slot != "" && retired[slot] && /closed: [1-9][0-9]* submits;/ && /queues lost to faults 0, hangs 0;/ { passed = 1 }
END { exit !passed }
