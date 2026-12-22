#!/usr/bin/env python3
"""Host test for the workspace's /atrium/bin/arca-pass (passwords.md §12).

Runs portcullis/portcullisd/src/ws-bin/arca-pass under a real pty and plays
the Terminal: reads the OSC 7770 request, checks that the pty reads quietly
(ECHO off, ICANON on) when it asks, answers with frames in arca_pass's
format (`ESC ] 7770 ; ok ; status ; left ; token ; base64 BEL CR`: a first
frame with no data, then a data frame for each `more <token>`), and checks
what the script prints and its exit status. The last check (review
PW3c-M1) kills arca-pass while the answer is on its way and puts a quiet
`read` in its place: it must get the first frame only, with no data. Needs only sh and base64 (b64decode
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


TOKEN = b"5a" * 16


def frames(status, body):
    """As arca_pass::frames."""
    parts = [body[i:i + CHUNK] for i in range(0, len(body), CHUNK)]
    n = len(parts)
    f = lambda left, p: b"\x1b]7770;ok;%d;%d;%s;%s\x07\r" % (status, left, TOKEN, base64.b64encode(p))
    return [f(n, b"")] + [f(n - 1 - i, p) for i, p in enumerate(parts)]


def terminal(fs):
    """The Terminal's rule: the first frame for the ask, each data frame
    only for `more <token>`."""
    queue = list(fs)

    def answer(words, quiet):
        if not quiet or not queue:
            return None
        if words.startswith("more ") and words != "more " + TOKEN.decode():
            return None
        return queue.pop(0)
    return answer


def run(args, answer, stdout_pipe=False, argv=None):
    """Run arca-pass ARGS; `answer(words, quiet)` gives the bytes to type
    back (None: answer nothing more). Returns (requests, output, status)."""
    r, w = os.pipe()
    pid, fd = pty.fork()
    if pid == 0:
        if stdout_pipe:
            os.dup2(w, 1)
        os.close(r)
        os.execv("/bin/sh", argv or ["sh", SCRIPT] + args)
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
reqs, out, st = run(["list"], terminal(fs), stdout_pipe=True)
check("list asks once, then more with the token", [w for w, _ in reqs] == ["list"] + ["more " + TOKEN.decode()] * (len(fs) - 1), reqs)
check("asks only while quiet", reqs and all(q for _, q in reqs), reqs)
check("list prints the rows", out == body, (len(out), len(body)))
check("list exits 0", st == 0, st)
check("an answer is more than one frame", len(fs) >= 4, len(fs))

# 2. list --json, and a status from Arca; a list cut at one answer.
reqs, out, st = run(["list", "--json"], terminal(frames(2, b"Arca is locked\n")), stdout_pipe=True)
check("--json words", reqs[:1] == [("list-json", True)], reqs)
check("a refusal exits with Arca's status", st == 2, st)
check("a refusal prints nothing on stdout", out == b"", out)
reqs, seen, st = run(["list"], terminal(frames(100, b"a\tb\n")))
check("a cut list exits 100 and says so", st == 100 and b"a\tb" in seen and b"open Passwords to see them all" in seen, (st, seen[-300:]))

# 3. new: the site is spelled as arcad spells it.
reqs, _, st = run(["new", "Shop.Example.com:443/", "me@x.org"], terminal(frames(0, b"00" * 16 + b"\n")))
check("new canonicalises the site", reqs[:1] == [("new https://shop.example.com me@x.org", True)], reqs)
reqs, _, st = run(["new", "app:" + "ab" * 32 + "/org.Example.App", "me"], terminal(frames(0, b"\n")))
check("an app site keeps its case", reqs[:1] == [("new app:" + "ab" * 32 + "/org.Example.App me", True)], reqs)

# 4. Cancel.
reqs, seen, st = run(["delete", "00" * 16], lambda w, q: b"\x1b]7770;cancel\x07\r")
check("cancel exits 1", st == 1, st)
check("cancel says so", b"arca-pass: cancelled" in seen, seen[-200:])

# 5. Refused before asking: control characters, a `;`, wrong counts.
for args in (["new", "a.example", "me\x1b[2J"], ["new", "a.example", "a;b"], ["list", "x"], ["show"], ["reveal", "00"]):
    reqs, _, st = run(args, lambda w, q: None)
    check(f"refused {args!r}", reqs == [] and st == 64, (reqs, st))

# 6. An odd answer is refused, and the modes are put back.
reqs, seen, st = run(["list"], lambda w, q: b"\x1b]7770;ok;x;0;%s;\x07\r" % TOKEN)
check("an odd status is refused", st == 1 and b"an odd answer" in seen, (st, seen[-200:]))

# 7. A terminal that answers nothing it knows.
reqs, seen, st = run(["list"], lambda w, q: b"hello\r")
check("no 7770 answer is refused", st == 1 and b"can't ask" in seen, (st, seen[-200:]))

# 8. PW3c-M1: arca-pass is killed while arcad answers, and a quiet reader
# of the same process group takes the pty. It gets the first frame, which
# has no data, and never a data frame: it doesn't send `more <token>`.
outer = ("sh %s list & p=$!; sleep 0.5; kill $p; wait $p; stty -echo icanon; "
         "IFS= read -r x; stty echo; printf 'GOT[%%s]\\n' \"$x\"" % SCRIPT)
fs = frames(0, b"secret-row\tx\n")
term = terminal(fs)
asks = []

def late(words, quiet):
    asks.append(words)
    if words == "list":
        time.sleep(1.0)  # the person's press and arcad: arca-pass is gone by now
    return term(words, quiet)

reqs, seen, st = run([], late, argv=["sh", "-c", outer])
got = re.search(rb"GOT\[(.*?)\]\r?\n", seen, re.S)
check("the reader after arca-pass gets no data", got is not None and b"7770;ok;0;1;" in got.group(1)
      and base64.b64encode(b"secret-row") not in seen
      and asks == ["list"], (asks, seen[-300:]))

print(f"{ran - failures}/{ran} checks passed")
if ran != 21:
    print(f"FAIL expected 21 checks, ran {ran}")
    sys.exit(1)
sys.exit(1 if failures else 0)
