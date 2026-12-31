#!/usr/bin/env python3
"""power.py POWER.LOG NEXT.TXT CLOCK CPU.LOG: idle watts of a (gfxoff 0), b (as shipped), c (gating never armed), only over quiet time. Decided before the run; see README."""
import sys, bisect, statistics as st
WIN, CORE_W, OTHER, PROG, NEED, ROUNDS, TOTAL = 10, .12, .5, .25, 3, 5, 30
t, p, c = [], [], []; mx = None; op = oc = 0; rp = rc = None
for l in open(sys.argv[1]):
    f = l.split()
    if l.startswith('# max'): mx = int(f[2]), int(f[3]); continue
    if len(f) != 3: continue
    a, b, d = float(f[0]), int(f[1]), int(f[2])
    if rp is not None: op += (mx[0] + 1) * (b < rp); oc += (mx[1] + 1) * (d < rc)
    rp, rc = b, d; t.append(a); p.append(b + op); c.append(d + oc)
U, who = [], []
for l in open(sys.argv[4]):
    f = l.split(None, 2)
    if l.startswith('# ') and len(f) == 3: who.append((float(f[1]), f[2].strip()))
    elif len(f) == 3 and l[0] != '#': U.append((float(f[0]), float(f[1]) - float(f[2])))
ut = [u[0] for u in U]; loud = [w for w, s in who if any(float(q.rpartition(' ')[2]) > PROG for q in s.split(', ') if q)]
O = [int(f[1]) + .5 - (float(f[0]) + float(f[2])) / 2 for f in map(str.split, open(sys.argv[3])) if len(f) == 3]
clock = len(O) == 2 and abs(O[0] - O[1]) <= 2; OFF = st.mean(O) if O else 0
print("the guest's clock less the host's: " + ', '.join(f'{o:+.1f}' for o in O) + ' s' + ('' if clock else ': NOT USABLE'))
def window(lo):
    """(package less cores, cores) in W, and why it is not quiet, if so."""
    i, j = bisect.bisect_left(t, lo), bisect.bisect_right(t, lo + WIN) - 1; k, m = bisect.bisect_left(ut, lo), bisect.bisect_right(ut, lo + WIN)
    if j <= i or t[i] - lo > 1 or lo + WIN - t[j] > 1 or m - k < WIN - 2: return None, 'no log'
    s = t[j] - t[i]; pk, co = (p[j] - p[i]) / 1e6 / s, (c[j] - c[i]) / 1e6 / s; ot = st.mean(u[1] for u in U[k:m])
    return (pk - co, co), 'cores' if co > CORE_W else 'others' if ot > OTHER else 'a program' if any(lo < w < lo + WIN + 10 for w in loud) else ''
A = {}; lost = {}; n = 0; Q = dict.fromkeys('abc', 0); B = {}
for l in open(sys.argv[2], errors='replace'):
    if not l.startswith('ARM i '): continue
    _, _, x, r, t0, t1 = l.split()[:6]; lo, hi = int(t0) - OFF + 30, int(t1) - OFF - 2; w = []
    while lo + WIN <= hi: w.append((lo,) + window(lo)); lo += WIN
    # A disturbed window takes its neighbours with it: the package needs seconds to settle.
    bad = {i for i, v in enumerate(w) if v[2]}; ok = [v[1][0] for i, v in enumerate(w) if not {i - 1, i, i + 1} & bad]
    n += len(w); al = [v[1][0] for v in w if v[1]]
    for v in w:
        if v[2]:
            lost[v[2]] = lost.get(v[2], 0) + 1
    Q[x] += len(ok)
    for v in w:
        if v[1]: B.setdefault((sum(v[1][1] >= e for e in (.12, .2, .3, .5)), x), []).append(v[1][0])
    if len(ok) >= NEED: A[x, r] = st.median(ok)
    print(f'arm {x}{r}: {len(ok)} of {len(w)} windows quiet' + (f', {st.median(ok):.2f} W' if len(ok) >= NEED else ': NOT USED') + (f' (all of it {st.median(al):.2f})' if al else '') + '; ' + ' '.join(l.split()[6:]))
print(f'{n} windows of {WIN} s; not quiet: ' + (', '.join(f'{k} {v}' for k, v in sorted(lost.items())) or 'none') + ', and their neighbours')
print('by the cores\' watts, every window, not used for the verdict:')
for k, e in enumerate(('under 0.12', '0.12 to 0.2', '0.2 to 0.3', '0.3 to 0.5', '0.5 and up')):
    print(f'  {e} W: ' + ', '.join(f'{x} {st.median(B[k, x]):.2f} ({len(B[k, x])})' if (k, x) in B else f'{x} none' for x in 'abc'))
print('quiet windows: ' + ', '.join(f'{x} {q}' for x, q in Q.items()))
busy = {}
for _, s in who:
    for q in s.split(', '):
        name, _, v = q.rpartition(' '); name = name.split('[')[0]
        if name: busy[name] = busy.get(name, 0) + float(v)
print('busiest programs, mean cores: ' + ', '.join(f'{k} {v / max(1, len(who)):.2f}' for k, v in sorted(busy.items(), key=lambda q: -q[1])[:6]))
def saves(x, y, what):
    d = [A[y, r] - A[x, r] for r in '1234567' if (x, r) in A and (y, r) in A]
    if not clock or len(d) < ROUNDS or min(Q[x], Q[y]) < TOTAL: print(f'{what}: TOO FEW QUIET WINDOWS ({Q[y]} and {Q[x]}, {TOTAL} needed each; {len(d)} usable rounds of 7, {ROUNDS} needed)'); return None
    m, neg = st.median(d), sum(v < .5 for v in d); v = neg == 0
    print(f'{what}: median saving {m:+.2f} W over {len(d)} rounds ({min(d):+.2f} to {max(d):+.2f}), {neg} under 0.5 W: ' + ('SAVES' if v else 'NO SAVING SHOWN')); return v
b, c_ = saves('b', 'a', 'GFXOFF as shipped'), saves('c', 'a', 'GFXOFF, gating never armed'); saves('c', 'b', 'never armed against as shipped (no verdict)')
print('POWER: ' + ('NEVER-ARMED SAVES: go on with it' if c_ else 'TOO FEW QUIET WINDOWS: the default stays off, measure again on a quiet machine' if b is None or c_ is None else 'ONLY WITH GATING ARMED: the long-lived ring is needed' if b else 'NO SAVING: the default stays off'))
