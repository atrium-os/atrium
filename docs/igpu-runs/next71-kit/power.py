#!/usr/bin/env python3
"""power.py LOG NEXT.TXT CLOCK: mean watts of each arm (its first 30 s dropped) from powerlog.sh's counters, and the verdict decided before the run."""
import sys, os, re, bisect, statistics as st
t, p, c = [], [], []; mx = None; op = oc = 0
for l in open(sys.argv[1]):
    f = l.split()
    if l.startswith('# max'): mx = int(f[2]), int(f[3]); continue
    if len(f) != 3: continue
    a, b, d = float(f[0]), int(f[1]), int(f[2])
    if t:
        if b + op < p[-1]: op += mx[0] + 1
        if d + oc < c[-1]: oc += mx[1] + 1
    t.append(a); p.append(b + op); c.append(d + oc)
def smu(w, x, r):
    # The SMU's own SOC and VDD rails, W, the middle sample; VDD is the cores' too.
    d = os.path.dirname(os.path.abspath(sys.argv[2])); f = f'{d}/l{x}{r}.smu' if w == 'l' else f'{d}/{w}{x}{r}.dmesg'
    m = re.findall(r'smu: metrics .*?VDD \d+ mV \d+ mA (\d+) mW, SOC \d+ mV \d+ mA (\d+) mW', open(f, errors='replace').read()) if os.path.exists(f) else []
    return (st.median(int(b) for a, b in m) / 1e3, st.median(int(a) for a, b in m) / 1e3) if m else (float('nan'),) * 2
# Guest less host seconds (a whole-second reading, so half a second is added), before and after; the arms' times are put on the host's clock.
O = [int(f[1]) + .5 - (float(f[0]) + float(f[2])) / 2 for f in map(str.split, open(sys.argv[3])) if len(f) == 3]
clock = len(O) == 2 and abs(O[0] - O[1]) <= 2; OFF = st.mean(O) if O else 0
print("the guest's clock less the host's: " + ', '.join(f'{o:+.1f}' for o in O) + ' s' + ('' if clock else ': NOT USABLE'))
def gfx(x, r):
    # The SMU's GFX clock, MHz, and GFX busy, %, in the load's arms, the middle sample. It has no power figure for GFX alone.
    m = re.findall(r'smu: metrics .*?gfx (\d+) MHz busy (\d+\.\d+)%', (lambda f: open(f, errors='replace').read() if os.path.exists(f) else '')(f'{DIR}/l{x}{r}.smu'))
    return (st.median(int(a) for a, b in m), st.median(float(b) for a, b in m)) if m else (float('nan'),) * 2
def jobs(r):
    f = f'{DIR}/load{r}.gl'; m = re.search(r'RESULT: gpuload: (.*)', open(f, errors='replace').read()) if os.path.exists(f) else None
    return m.group(1) if m else 'no result'
DIR = os.path.dirname(os.path.abspath(sys.argv[2])); W = {}
for l in open(sys.argv[2], errors='replace'):
    if not l.startswith('ARM '): continue
    _, w, x, r, t0, t1 = l.split()[:6]; lo, hi = int(t0) - OFF + (8 if w == 'l' else 30), int(t1) - OFF - 5
    i, j = bisect.bisect_left(t, lo), bisect.bisect_right(t, hi) - 1
    ok = j > i and t[i] - lo < 2 and hi - t[j] < 2 and max(b - a for a, b in zip(t[i:j], t[i + 1:j + 1])) < 3
    if not ok: print(f'arm {w}{x}{r}: THE LOG DOES NOT COVER IT'); continue
    s = t[j] - t[i]; pk = (p[j] - p[i]) / 1e6 / s; co = (c[j] - c[i]) / 1e6 / s
    so, vd = smu(w, x, r); W.setdefault((w, x), []).append((pk - co, so, vd, pk, co)); print(f'arm {w}{x}{r}: {s:.0f} s, package {pk:.2f} W, cores {co:.2f}, package less cores {pk - co:.2f}; {" ".join(l.split()[6:])}')
NAMES = 'package less cores', "SMU's SOC rail", "SMU's VDD rail (the cores' too)", 'package', 'cores'
# Which figure sees this GPU: the first that the load raises by 2 W or more every time, and by twice what the cores moved.
A, B = W.get(('l', 'a'), []), W.get(('l', 'b'), []); M = None
if len(A) == len(B) == 3:
    core = max(abs(b[4] - a[4]) for a, b in zip(A, B))
    for k in range(5): print(f'the load, {NAMES[k]}: ' + ', '.join(f'{b[k] - a[k]:+.2f}' for a, b in zip(A, B)) + ' W')
    for k in range(3):
        if M is None and all(b[k] - a[k] >= max(2, 2 * core) for a, b in zip(A, B)): M = k
up = []
for n in 1, 2, 3:
    a, b = gfx('a', n), gfx('b', n); up.append(b[0] - a[0] >= 200 or b[1] - a[1] >= 20)
    print(f'the load, try {n}: {jobs(n)}; GFX {a[0]:.0f} to {b[0]:.0f} MHz, busy {a[1]:.0f} to {b[1]:.0f} %')
LOADED = all(up)	# GFX's clock up by 200 MHz or its busy figure by 20 points, each time
print('main figure: ' + (NAMES[M] if M is not None else 'NONE: the GPU was busy and no figure here saw it' if LOADED else 'NONE, and GFX did not look busy: the load failed')); good = M is not None and clock
for w, name in (('i', 'idle'), ('p', 'a job each 16 ms')):
    A, B = W.get((w, 'a'), []), W.get((w, 'b'), [])
    if len(A) != 3 or len(B) != 3: print(f'{name}: not 3 arms each'); good = False; continue
    for k in range(5):
        a, b = [v[k] for v in A], [v[k] for v in B]
        print(f'{name}, {NAMES[k]}: off {st.median(a):.2f} ({min(a):.2f} to {max(a):.2f}), on {st.median(b):.2f} ({min(b):.2f} to {max(b):.2f}), saving {st.median(a) - st.median(b):+.2f} W, apart: {"yes" if max(b) < min(a) else "no"}')
        if k == M: good &= (st.median(a) - st.median(b) >= 0.5 and max(b) < min(a)) if w == 'i' else st.median(b) - st.median(a) <= 0.5
print('POWER: ' + ('INCONCLUSIVE: the load failed, so nothing is known about the meter; fix gpuload and measure again' if M is None and not LOADED else 'PASS: a saving at idle, no real cost at 16 ms' if good else 'NO: the default stays off'))
