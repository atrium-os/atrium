#!/usr/bin/env python3
"""The two circles of functions in columen-core keep their own bound.

`clear_leaf`, `detach`, `detach_thread`, `detach_handler` (the last
capability to a thread or an interrupt handler empties its own slots) and `destroy_step`, `slot_step`,
`revoke_step` (a revoke that meets a destruction) each pass a count
round and answer Corrupt when it is spent. A test shows that the count
is needed and enough; it cannot show a function of a circle starting
the count again. This reads the source and refuses:

- the circle's constant named inside one of the circle's functions;
- a call of one of them whose count is not that constant (outside the
  circle) or what the caller was given, `rounds`, or one less, `fewer`
  (inside it): no number, no other name;
- one of the six functions missing, or without a `rounds: u8`.

Usage: columen-rounds.py <columen/core/src> [--planted inside|literal|other]
"""
import pathlib
import re
import sys

CIRCLES = [
    ("LEAF_ROUNDS", ["clear_leaf", "detach", "detach_thread", "detach_handler"]),
    ("STEP_ROUNDS", ["destroy_step", "slot_step", "revoke_step"]),
]
HEAD = re.compile(r"^    (?:pub(?:\([a-z]+\))? )?fn ([a-z_0-9]+)\b")


def functions(text):
    """(name, body) of each method at the usual depth of an impl."""
    out, name, lines = [], None, []
    for line in text.splitlines():
        m = HEAD.match(line)
        if m:
            if name:
                out.append((name, "\n".join(lines)))
            name, lines = m.group(1), [line]
        elif name:
            lines.append(line)
            if line == "    }":
                out.append((name, "\n".join(lines)))
                name, lines = None, []
    return out


def calls(body, member):
    """The last argument of each call of `member` in `body`."""
    found = []
    for m in re.finditer(r"\.%s\(" % member, body):
        depth, i = 1, m.end()
        while i < len(body) and depth:
            depth += {"(": 1, ")": -1}.get(body[i], 0)
            i += 1
        inside = body[m.end():i - 1]
        # Split at commas that are not inside brackets.
        parts, level, start = [], 0, 0
        for j, c in enumerate(inside):
            level += {"(": 1, "[": 1, "{": 1, ")": -1, "]": -1, "}": -1}.get(c, 0)
            if c == "," and level == 0:
                parts.append(inside[start:j])
                start = j + 1
        parts.append(inside[start:])
        parts = [p.strip() for p in parts if p.strip()]
        found.append(parts[-1] if parts else "")
    return found


def check(sources):
    wrong = []
    all_functions = []
    for path, text in sources:
        # Tests at the end of a file are no kernel code.
        text = text.split("#[cfg(test)]")[0]
        all_functions += [(path, n, b) for n, b in functions(text)]
    for constant, members in CIRCLES:
        for member in members:
            mine = [(p, b) for p, n, b in all_functions if n == member]
            if len(mine) != 1:
                wrong.append(f"{member}: {len(mine)} functions of that name, not one")
                continue
            head = mine[0][1].split("{")[0]
            if not re.search(r"\brounds: u8\b", head):
                wrong.append(f"{member}: takes no `rounds: u8`")
            if re.search(r"\b%s\b" % constant, mine[0][1]):
                wrong.append(f"{member}: names {constant}, which starts the count again")
        for path, name, body in all_functions:
            inside = name in members
            for member in members:
                for last in calls(body, member):
                    allowed = ("rounds", "fewer") if inside else (constant,)
                    if last not in allowed:
                        wrong.append(
                            f"{path}: {name} calls {member} with `{last}`, not "
                            + " or ".join(allowed)
                        )
    return wrong


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    root = pathlib.Path(sys.argv[1])
    sources = [(p.name, p.read_text()) for p in sorted(root.glob("*.rs"))]
    if not sources:
        sys.exit(f"no sources in {root}")
    if "--planted" in sys.argv:
        kind = sys.argv[sys.argv.index("--planted") + 1]
        swaps = {
            # A function of the circle starts the count again.
            "inside": ("threads.rs", "self.clear_leaf(space, fewer)", "self.clear_leaf(space, LEAF_ROUNDS)"),
            # A caller from outside passes a number.
            "literal": ("kernel.rs", "self.revoke_step(node, None, STEP_ROUNDS)", "self.revoke_step(node, None, 3)"),
            # A function of one circle passes its own count to the other.
            "other": ("kernel.rs", "self.clear_leaf(child, LEAF_ROUNDS)", "self.clear_leaf(child, rounds)"),
        }
        name, old, new = swaps[kind]
        changed = []
        for n, text in sources:
            if n == name:
                if text.count(old) != 1:
                    sys.exit(f"the planted fault `{kind}` has nowhere to go in {name}")
                text = text.replace(old, new)
            changed.append((n, text))
        sources = changed
    wrong = check(sources)
    for line in wrong:
        print(line)
    if wrong:
        sys.exit(1)
    count = sum(len(m) for _, m in CIRCLES)
    print(f"{count} functions in {len(CIRCLES)} circles pass their count on")


if __name__ == "__main__":
    main()
