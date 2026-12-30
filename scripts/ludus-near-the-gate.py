#!/usr/bin/env python3
"""Lamplighter's first level for a test: `ludus-near-the-gate.py LEVEL.toml OUT`.

The same level with its lamplighter and its lanterns before the gate, so that
a gate which only holds a key down comes home, and on to the next level.
"""
import re
import sys

level, out = sys.argv[1:]
text = open(level, encoding="utf-8").read()


def put(name, at):
    global text
    text, n = re.subn(rf'(name = "{name}"\n(?:(?!\[\[)[^\n]*\n)*?at = )\[[^]\n]*\]', rf"\g<1>[{', '.join(map(str, at))}]", text)
    if n != 1:
        sys.exit(f"{level}: {n} pieces called {name}")


gate = re.search(r'name = "bars"\n(?:(?!\[\[)[^\n]*\n)*?at = \[([^]\n]*)\]', text)
if gate is None:
    sys.exit(f"{level}: no gate")
_, y, z = (float(x) for x in gate[1].split(","))
put("lamplighter", [0, y, z + 4])
lanterns = len(re.findall(r'name = "lantern-\d+"', text))
for n in range(1, lanterns + 1):
    side = 2 if n % 2 else -2
    put(f"lantern-{n}", [side, y, z + 2.5 + n / 2])
    put(f"flame-{n}", [side, y + 1.64, z + 2.5 + n / 2])
text, n = re.subn(r"(?m)^reach = .*$", "reach = 6", text)
if n != 1 or not lanterns:
    sys.exit(f"{level}: {lanterns} lanterns, {n} values called reach")
open(out, "w", encoding="utf-8").write(text)
