# Windows programs in an app jail on x86-64 (2026-12-26)

Step R3 of [peregrinus.md §10.9](../../docs/spec/peregrinus.md), the
command-line half: an unmodified `7za.exe` (7-Zip 24.09) under Vaahana's
Windows runtime, as an ordinary signed app.

`sh scripts/peregrinus-7z-vm-check.sh` (its header says what it needs) signs
the bundle (`atrium.toml` here, entry `pg7z-gate/`), installs it with opifex
and launches it four times with `portcullis launch`. Nothing in portcullisd,
jaild or the policy was changed for it: the manifest asks for no network and
gets the `app` system call class.

Result on a cloud FreeBSD 16 amd64 guest, kernel `ATRIUM-NODEBUG`
(atrium-os/freebsd-src 0f17f096a), Vaahana main a76c8d6 plus PR 166: 14 of 14.
Add, test and extract succeed and the 25 extracted files match; inside the
jail a child process and a socket are refused, the runtime cannot be
overwritten, the host's password file, `/root` and other bundles are absent;
the signed tree is unchanged; the app ran as uid 50000.

What the filter refused, from the kernel log: `rfork` and the `inet` family
(the entry's own probes) and `extattr_get_file` from the runtime, which keeps
Windows' hidden and system bits in an extended attribute. The runtime now
goes without them (Vaahana PR 166); before that 7-Zip's extract wrote every
file but reported "Cannot set file attribute" for each.

What this says about the design:

- The Windows runtime needs nothing beyond the `app` class for a
  single-process console program. No profile was widened.
- **One launch is one process.** The `app` class has no fork, so the entry
  replaces itself with the runtime. A Windows program that starts another
  (`CreateProcess`) will need a class with fork, which is a consent item like
  `terminal`; that class does not exist yet.
- FreeBSD's GENERIC kernel is not a test bed for app launches: its unionfs
  panicked (`refcount wraparound` in `unionfs_noderem`) on the first launch
  and left the disk needing fsck. Use `kernel.atrium`.

Not covered: the Hospes trap hook for raw system calls from guest code (R2),
a window program (needs frescod in the guest and the bridge on current
Vaahana), and `peregrinus-launch`/`libperegrinus` instead of the gate's own
entry program.
