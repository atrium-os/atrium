#!/usr/bin/env python3
"""power.py POWER.LOG NEXT.TXT CLOCK CPU.LOG [explore]: idle watts with GFXOFF off (a) and on (b); the rule was fixed before the run (README).
Figure: package less cores. An arm is cut into 10 s windows from 30 s after its start to 2 s before its end. A window is dropped, with its two neighbours, if
other programs used over 0.5 core in all or one of them over 0.25, or the logs have a hole. Nothing else is dropped, however far out it lies.
Model: one straight line per round, watts = arm + k * cores' watts, least squares over the windows of all its arms, k the same for them; each arm is read at the
round's median cores' watts. An arm counts with 6 windows or more, a round with both arms.
A/A: rounds 0, 8 and 9 are two arms side by side, both off (x, y), at the start, in the middle and at the end, read by the same model.
Verdict: NO RESULT unless all 7 rounds and all 3 A/A pairs count, the guest's clock fits, the median of the three A/A differences (their sizes) is under 0.25 W, and
the saving's median is at least twice the largest of them. Then SAVES if that median is 0.5 W or more with at most one round under 0.5 W, else NO SAVING."""
import sys, bisect, statistics as st
WIN, OTHER, PROG, NEED, ROUNDS, SAVE, AA = 10, .5, .25, 6, 7, .5, .25
EXP = len(sys.argv) > 5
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
    if not l.startswith('ARM i '): continue
    _, _, x, r, t0, t1 = l.split()[:6]; lo, hi = int(t0) - OFF + 30, int(t1) - OFF - 2; w = []
    while lo + WIN <= hi: w.append(window(lo)); lo += WIN
    R.setdefault(r, {})[x] = [v for i, v in enumerate(w) if None not in w[max(0, i - 1):i + 2]]; info[x + r] = len(w), ' '.join(l.split()[6:])
def fit(arms):
    """{arm: watts at the round's median cores' watts}, k"""
    M = {x: (st.mean(v[0] for v in w), st.mean(v[1] for v in w)) for x, w in arms.items()}
    xx = sum((v[0] - M[x][0]) ** 2 for x, w in arms.items() for v in w); xy = sum((v[0] - M[x][0]) * (v[1] - M[x][1]) for x, w in arms.items() for v in w)
    k = xy / xx if xx > 0 else 0.; ref = st.median(v[0] for w in arms.values() for v in w); return {x: m[1] + k * (ref - m[0]) for x, m in M.items()}, k
def rounds(x, y):
    """watts of x less y, each round in which both count"""
    d = {}
    for r in sorted(R):
        arms = {z: w for z, w in R[r].items() if len(w) >= NEED}
        if x not in arms or y not in arms: continue
        v, k = fit(arms); d[r] = v[x] - v[y]
        print(f'round {r}: ' + ', '.join(f'{z} {v[z]:.2f} W ({len(arms[z])} of {info[z + r][0]} windows, cores {st.mean(q[0] for q in arms[z]):.2f})' for z in arms) + f'; {k:.1f} W a W of cores; {x} less {y} {d[r]:+.2f}')
    return d
def verdict(d, what, aa):
    v = list(d.values()); m = st.median(v) if v else 0; under = sum(q < SAVE for q in v)
    if v: print(f'{what}: median {m:+.2f} W over {len(v)} rounds ({min(v):+.2f} to {max(v):+.2f}), {under} under {SAVE} W')
    s = sorted(map(abs, aa)); print('A/A pairs, off less off: ' + (', '.join(f'{q:+.2f}' for q in aa) or 'none') + ' W')
    if len(v) < ROUNDS or len(s) < 3 or not clock: r = f'NO RESULT: {len(v)} of {ROUNDS} rounds and {len(s)} of 3 A/A pairs usable' + ('' if clock else ', the clock not')
    elif s[1] >= AA: r = f'NO RESULT: too noisy, the middle A/A difference is {s[1]:.2f} W'
    elif m >= SAVE and under <= 1: r = 'SAVES' if m >= 2 * s[-1] else f'NO RESULT: too noisy, the saving is under twice the largest A/A difference, {s[-1]:.2f} W'
    else: r = 'NO SAVING: the default stays off'
    print('POWER: ' + r)
if EXP:	# next73's logs, the exploration. No A/A arms there: off arms of neighbouring rounds, 5 to 11 minutes apart, stand in, those at the start, middle and end
    aa = {}
    for r in '123456':
        n = str(int(r) + 1); arms = {'x': R[r]['a'], 'y': R[n]['a']}
        if min(map(len, arms.values())) >= NEED: v, k = fit(arms); aa[r] = v['x'] - v['y']; print(f'off {r} less off {n}: {aa[r]:+.2f} W')
    h = []	# how far apart two neighbouring minutes of one arm are, with the round's own k
    for r in R:
        k = fit({x: w for x, w in R[r].items() if len(w) >= NEED})[1]
        for x, w in R[r].items():
            if len(w) >= 10: a, b = ([st.mean(q[1] - k * q[0] for q in z) for z in (w[:5], w[-5:])]); h.append(abs(a - b))
    print(f'two halves of one arm, {len(h)} arms: apart by {st.median(h):.2f} W (median), {max(h):.2f} at most, {sum(q < AA for q in h)} under {AA}')
    for y, t_ in ('b', 'as shipped then'), ('c', 'gating never set'): verdict(rounds('a', y), 'off less on, ' + t_, [aa[r] for r in '146' if r in aa])
    sys.exit()
for x, i in sorted(info.items(), key=lambda q: q[0][::-1]): print(f'arm {x}: {i[1]}')
print('busiest programs, mean cores: ' + ', '.join(f'{k} {v / max(1, nb):.2f}' for k, v in sorted(busy.items(), key=lambda q: -q[1])[:6]))
aa = list(rounds('x', 'y').values()); verdict(rounds('a', 'b'), 'off less on', aa)
