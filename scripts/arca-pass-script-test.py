#!/usr/bin/env python3
"""Host test for the workspace's /atrium/bin/arca-pass (passwords.md §12).

Runs portcullis/portcullisd/src/ws-bin/arca-pass under a real pty and plays
the Terminal: reads the OSC 7770 request, checks that the pty reads quietly
(ECHO off, ICANON on) when it asks, answers with frames in arca_pass's
format (`ESC ] 7770 ; ok ; status ; left ; base64 BEL CR`), and checks what
the script prints and its exit status. Needs only sh and base64 (b64decode
on FreeBSD).

    python3 scripts/arca-pass-script-test.py
"""
import base64
import os
import pty
import re
import select
import sys
import termios
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCRIPT = os.path.join(ROOT, "portcullis/portcullisd/src/ws-bin/arca-pass")
CHUNK = 768
REQ = re.compile(rb"\x1b\]7770;pass;([^\x07]*)\x07")
failures = 0
ran = 0


def frames(status, body):
    parts = [body[i:i + CHUNK] for i in range(0, len(body), CHUNK)] or [b""]
    n = len(parts)
    return [b"\x1b]7770;ok;%d;%d;%s\x07\r" % (status, n - 1 - i, base64.b64encode(p)) for i, p in enumerate(parts)]


def run(args, answer, stdout_pipe=False):
    """Run arca-pass ARGS; `answer(words, quiet)` gives the bytes to type
    back (None: answer nothing more). Returns (requests, output, status)."""
    r, w = os.pipe()
    pid, fd = pty.fork()
    if pid == 0:
        if stdout_pipe:
            os.dup2(w, 1)
        os.close(r)
        os.execv("/bin/sh", ["sh", SCRIPT] + args)
    os.close(w)
    seen, reqs, out = b"", [], b""
    deadline = time.time() + 10
    status = None
    while time.time() < deadline:
        rl, _, _ = select.select([fd, r], [], [], 0.2)
        if fd in rl:
            try:
                b = os.read(fd, 65536)
            except OSError:
                b = b""
            seen += b
            m = REQ.search(seen)
            while m:
                lflag = termios.tcgetattr(fd)[3]
                quiet = not (lflag & termios.ECHO) and bool(lflag & termios.ICANON)
                words = m.group(1).decode()
                reqs.append((words, quiet))
                seen = seen[m.end():]
                a = answer(words, quiet)
                if a is not None:
                    os.write(fd, a)
                m = REQ.search(seen)
        if r in rl:
            b = os.read(r, 65536)
            out += b
        done, st = os.waitpid(pid, os.WNOHANG)
        if done:
            status = os.waitstatus_to_exitcode(st)
            break
    else:
        os.kill(pid, 9)
        os.waitpid(pid, 0)
    # What the pty showed (stdout when it is the pty, plus stderr).
    while True:
        try:
            rl, _, _ = select.select([fd], [], [], 0.1)
            if not rl:
                break
            b = os.read(fd, 65536)
            if not b:
                break
            seen += b
        except OSError:
            break
    if stdout_pipe:
        while True:
            rl, _, _ = select.select([r], [], [], 0.1)
            if not rl:
                break
            b = os.read(r, 65536)
            if not b:
                break
            out += b
    os.close(r)
    os.close(fd)
    return reqs, out if stdout_pipe else seen, status


def check(name, cond, detail=""):
    global failures, ran
    ran += 1
    if cond:
        print(f"ok   {name}")
    else:
        failures += 1
        print(f"FAIL {name} {detail}")


# 1. list: one press, three frames fetched with `more`, printed to a pipe.
body = b"".join(b"%032x\thttps://s%d.example\tme%d\t-\n" % (i, i, i) for i in range(40))
fs = frames(0, body)
queue = list(fs)
reqs, out, st = run(["list"], lambda w, q: queue.pop(0) if queue else None, stdout_pipe=True)
check("list asks once, then more", [w for w, _ in reqs] == ["list"] + ["more"] * (len(fs) - 1), reqs)
check("asks only while quiet", reqs and all(q for _, q in reqs), reqs)
check("list prints the rows", out == body, (len(out), len(body)))
check("list exits 0", st == 0, st)
check("an answer is more than one frame", len(fs) >= 3, len(fs))

# 2. list --json, and a status from Arca.
reqs, out, st = run(["list", "--json"], lambda w, q: frames(2, b"Arca is locked\n")[0], stdout_pipe=True)
check("--json words", [w for w, _ in reqs] == ["list-json"], reqs)
check("a refusal exits with Arca's status", st == 2, st)
check("a refusal prints nothing on stdout", out == b"", out)

# 3. new: the site is spelled as arcad spells it.
reqs, _, st = run(["new", "Shop.Example.com:443/", "me@x.org"], lambda w, q: frames(0, b"00" * 16 + b"\n")[0])
check("new canonicalises the site", [w for w, _ in reqs] == ["new https://shop.example.com me@x.org"], reqs)
reqs, _, st = run(["new", "app:" + "ab" * 32 + "/org.Example.App", "me"], lambda w, q: frames(0, b"\n")[0])
check("an app site keeps its case", [w for w, _ in reqs] == ["new app:" + "ab" * 32 + "/org.Example.App me"], reqs)

# 4. Cancel.
reqs, seen, st = run(["delete", "00" * 16], lambda w, q: b"\x1b]7770;cancel\x07\r")
check("cancel exits 1", st == 1, st)
check("cancel says so", b"arca-pass: cancelled" in seen, seen[-200:])

# 5. Refused before asking: control characters, a `;`, wrong counts.
for args in (["new", "a.example", "me\x1b[2J"], ["new", "a.example", "a;b"], ["list", "x"], ["show"], ["reveal", "00"]):
    reqs, _, st = run(args, lambda w, q: None)
    check(f"refused {args!r}", reqs == [] and st == 64, (reqs, st))

# 6. An odd answer is refused, and the modes are put back.
reqs, seen, st = run(["list"], lambda w, q: b"\x1b]7770;ok;x;0;\x07\r")
check("an odd status is refused", st == 1 and b"an odd answer" in seen, (st, seen[-200:]))

# 7. A terminal that answers nothing it knows.
reqs, seen, st = run(["list"], lambda w, q: b"hello\r")
check("no 7770 answer is refused", st == 1 and b"can't ask" in seen, (st, seen[-200:]))

print(f"{ran - failures}/{ran} checks passed")
if ran != 19:
    print(f"FAIL expected 19 checks, ran {ran}")
    sys.exit(1)
sys.exit(1 if failures else 0)
