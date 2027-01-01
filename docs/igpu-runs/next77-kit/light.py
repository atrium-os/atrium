#!/usr/bin/env python3
"""light.py POWER.LOG NEXT.TXT CLOCK CPU.LOG: what GFXOFF costs an app that draws each 500 ms, off (a) and on (b); the rule was fixed before the run.
Windows, what is dropped and the A/A pairs are power.py's (next75), with 5 rounds. Two figures, both b less a, each the plain mean of an arm's windows:
 1. package less cores;  2. the whole package, cores with it: what the wakes cost the CPU is in this one only. power.py's correction for the cores' watts is
 left out: here the arms can differ in them because of GFXOFF itself, and that must not be taken away.
Each figure: NO RESULT unless all 5 rounds and all 3 A/A pairs count, the guest's clock fits and the median of the three A/A differences (their sizes) is under
0.25 W. Then COSTS if the median is over 0.5 W or more than one round is, else PASSES.
Together: COSTS if either does, else NO RESULT if either has none, else PASSES. COSTS does not block the default: it is reported, and the owner decides."""
import sys, bisect, statistics as st
WIN, OTHER, PROG, NEED, ROUNDS, COST, AA = 10, .5, .25, 6, 5, .5, .25
t, p, c = [], [], []; mx = None; op = oc = 0; rp = rc = None
for l in open(sys.argv[1]):
    f = l.split()
    if l.startswith('# max'): mx = int(f[2]), int(f[3]); continue
    if len(f) != 3: continue
    a, b, d = float(f[0]), int(f[1]), int(f[2])
    if rp is not None: op += (mx[0] + 1) * (b < rp); oc += (mx[1] + 1) * (d < rc)
    rp, rc = b, d; t.append(a); p.append(b + op); c.append(d + oc)
U, loud, busy, nb = [], [], {}, 0
for l in open(sys.argv[4]):
    f = l.split(None, 2)
    if l.startswith('# ') and len(f) == 3:
        nb += 1; top = 0
        for q in f[2].strip().split(', '):
            n, _, v = q.rpartition(' '); busy[n.split('[')[0]] = busy.get(n.split('[')[0], 0) + float(v); top = max(top, float(v))
        if top > PROG: loud.append(float(f[1]))
    elif len(f) == 3 and l[0] != '#': U.append((float(f[0]), float(f[1]) - float(f[2])))
ut = [u[0] for u in U]
O = [int(f[1]) + .5 - (float(f[0]) + float(f[2])) / 2 for f in map(str.split, open(sys.argv[3])) if len(f) == 3]
clock = len(O) == 2 and abs(O[0] - O[1]) <= 2; OFF = st.mean(O) if O else 0
print("the guest's clock less the host's: " + ', '.join(f'{o:+.1f}' for o in O) + ' s' + ('' if clock else ': NOT USABLE'))
def window(lo):
    """(cores' watts, package less cores), or None if it is not to be used."""
    i, j = bisect.bisect_left(t, lo), bisect.bisect_right(t, lo + WIN) - 1; k, m = bisect.bisect_left(ut, lo), bisect.bisect_right(ut, lo + WIN)
    if j <= i or t[i] - lo > 1 or lo + WIN - t[j] > 1 or m - k < WIN - 2: return None
    if st.mean(u[1] for u in U[k:m]) > OTHER or any(lo < w < lo + WIN + 10 for w in loud): return None	# a program's line covers the 10 s before it
    s = t[j] - t[i]; co = (c[j] - c[i]) / 1e6 / s; return co, (p[j] - p[i]) / 1e6 / s - co
R, info = {}, {}
for l in open(sys.argv[2], errors='replace'):
    if not l.startswith('ARM q '): continue
    _, _, x, r, t0, t1 = l.split()[:6]; lo, hi = int(t0) - OFF + 30, int(t1) - OFF - 2; w = []
    while lo + WIN <= hi: w.append(window(lo)); lo += WIN
    R.setdefault(r, {})[x] = [v for i, v in enumerate(w) if None not in w[max(0, i - 1):i + 2]]; info[x + r] = len(w), ' '.join(l.split()[6:])
def fit(arms, raw):
    """{arm: watts}: package less cores, or (raw) the whole package"""
    return {x: st.mean(v[1] + (v[0] if raw else 0) for v in w) for x, w in arms.items()}
def rounds(x, y, raw):
    """watts of x less y, each round in which both count"""
    d = []
    for r in sorted(R):
        arms = {z: w for z, w in R[r].items() if len(w) >= NEED}
        if x not in arms or y not in arms: continue
        v = fit(arms, raw); d.append(v[x] - v[y])
        print(f'round {r}: ' + ', '.join(f'{z} {v[z]:.2f} W ({len(arms[z])} of {info[z + r][0]} windows)' for z in arms) + f'; {x} less {y} {d[-1]:+.2f}')
    return d
def verdict(raw, what):
    print(what + ':'); aa = rounds('x', 'y', raw); v = rounds('b', 'a', raw); m = st.median(v) if v else 0; over = sum(q > COST for q in v); s = sorted(map(abs, aa))
    if v: print(f'on less off, {what}: median {m:+.2f} W over {len(v)} rounds ({min(v):+.2f} to {max(v):+.2f}), {over} over {COST} W')
    print('A/A pairs, off less off: ' + (', '.join(f'{q:+.2f}' for q in aa) or 'none') + ' W')
    if len(v) < ROUNDS or len(s) < 3 or not clock: return f'NO RESULT: {len(v)} of {ROUNDS} rounds and {len(s)} of 3 A/A pairs usable' + ('' if clock else ', the clock not')
    if s[1] >= AA: return f'NO RESULT: too noisy, the middle A/A difference is {s[1]:.2f} W'
    return 'COSTS' if m > COST or over > 1 else 'PASSES'
for x, i in sorted(info.items(), key=lambda q: q[0][::-1]): print(f'arm {x}: {i[1]}')
print('busiest programs, mean cores: ' + ', '.join(f'{k} {v / max(1, nb):.2f}' for k, v in sorted(busy.items(), key=lambda q: -q[1])[:6]))
V = [verdict(False, 'package less cores'), verdict(True, 'whole package')]
w = next((q for q in ('COSTS', 'NO RESULT', 'PASSES') if any(z.startswith(q) for z in V)))
print(f'LIGHT: {w} (package less cores: {V[0]}; whole package: {V[1]})')
