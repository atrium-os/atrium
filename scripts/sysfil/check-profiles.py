"""Check the [sysfil] profiles and [sysfil_class_modes] in a jaild policy
against a kernel's syscall table, so a misspelt name fails here instead of at
jail creation (the kernel refuses a filter that names an unknown system call).

usage: check-profiles.py <jaild.policy.toml> <freebsd-src>/sys/kern/syscalls.c
"""
import re, sys, tomllib

VALID_FAMILIES = {
    'unix', 'local', 'inet', 'inet6', 'route', 'key', 'netlink',
    'divert', 'netgraph', 'bluetooth', 'hyperv', 'inet_sdp', 'inet6_sdp',
}

doc = tomllib.load(open(sys.argv[1], 'rb'))
prof = doc['sysfil']['profiles']
class_modes = doc.get('sysfil_class_modes', {})
names = set(re.findall(r'^\s*"([^"]+)",\s*/\* \d+ =', open(sys.argv[2]).read(), re.M))
bad = 0
for pname, p in prof.items():
    for inc in p.get('include', []):
        if inc not in prof:
            print(f'{pname}: includes unknown profile {inc}'); bad += 1
    for s in p.get('syscalls', []):
        if s not in names:
            print(f'{pname}: unknown system call {s}'); bad += 1
    for i in p.get('ioctls', []):
        if not re.fullmatch(r'0x[0-9a-f]+', i):
            print(f'{pname}: ioctl {i} is not lower-case hex'); bad += 1
    for o in p.get('sockopts', []):
        if not re.fullmatch(r'(0x[0-9a-f]+|\d+):\d+', o):
            print(f'{pname}: sockopt {o} is not level:name'); bad += 1
    for f in p.get('families', []):
        if f not in VALID_FAMILIES and not re.fullmatch(r'\d+', f):
            print(f'{pname}: unknown address family {f}'); bad += 1
for cname, mode in class_modes.items():
    if cname not in prof:
        print(f'sysfil_class_modes: unknown profile {cname}'); bad += 1
    if not isinstance(mode, int) or isinstance(mode, bool) or mode not in (1, 2, 3):
        print(f'sysfil_class_modes: {cname} mode {mode!r} is not 1, 2 or 3'); bad += 1
print(f'{len(prof)} profiles, {len(class_modes)} class_modes, {bad} problems')
sys.exit(1 if bad else 0)
