#!/usr/bin/env python3
"""cpulog.py once SECS CORES: exit 0 if the host's CPUs used at most CORES cores over SECS; names the busiest programs.
cpulog.py busy FILE: exit 0 if in the last 10 min of that log more than half of the 10 s stretches had over 0.5 core in use outside the guest.
cpulog.py log FILE DIR: each second "time all guest" in cores (guest: DIR/N/pid, the newest), and each 10 s a "# time" line with the busiest programs."""
import sys, os, time, glob
HZ = os.sysconf('SC_CLK_TCK')
def total():
    a = list(map(int, open('/proc/stat').readline().split()[1:9])); return sum(a) - a[3] - a[4]
def one(pid):
    try:
        s = open(f'/proc/{pid}/stat').read(); n = s[s.index('(') + 1:s.rindex(')')]; f = s[s.rindex(')') + 2:].split(); return n, int(f[11]) + int(f[12])
    except (OSError, ValueError, IndexError): return '', 0
def procs(): return {p: one(p) for p in os.listdir('/proc') if p.isdigit()}
def top(a, b, dt, skip=()):
    d = sorted(((b[p][1] - a.get(p, ('', 0))[1], b[p][0], p) for p in b if p not in skip), reverse=True)[:4]
    return ', '.join(f'{n}[{p}] {t / HZ / dt:.2f}' for t, n, p in d if t > 0)
if sys.argv[1] == 'once':
    dt = float(sys.argv[2]); a, x, t = procs(), total(), time.time(); time.sleep(dt); y, b = total(), procs(); dt = time.time() - t; u = (y - x) / HZ / dt
    print(f'{u:.2f} cores in use over {dt:.0f} s: {top(a, b, dt)}'); sys.exit(u > float(sys.argv[3]))
if sys.argv[1] == 'busy':
    v = [float(f[1]) - float(f[2]) for f in map(str.split, open(sys.argv[2])) if len(f) == 3 and f[0] != '#'][-600:]
    w = [sum(v[i:i + 10]) / 10 for i in range(0, len(v) - 9, 10)]; print(f'{sum(x > .5 for x in w)} of {len(w)} stretches busy'); sys.exit(not (len(w) >= 60 and sum(x > .5 for x in w) * 2 > len(w)))
def guest():
    g = sorted(glob.glob(sys.argv[3] + '/[0-9]/pid')); return open(g[-1]).read().strip() if g else ''
with open(sys.argv[2], 'w', buffering=1) as o:
    t, x, n = time.time(), total(), 0; g = guest(); gx = one(g)[1] if g else 0; pa, pt = procs(), t
    while True:
        time.sleep(1); u, y = time.time(), total(); h = guest(); gy = one(h)[1] if h else 0
        o.write(f'{u:.3f} {(y - x) / HZ / (u - t):.3f} {(gy - gx) / HZ / (u - t) if h == g and gy >= gx else 0:.3f}\n'); t, x, g, gx = u, y, h, gy; n += 1
        if n % 10 == 0: pb = procs(); o.write(f'# {u:.3f} {top(pa, pb, u - pt, (g,))}\n'); pa, pt = pb, u
