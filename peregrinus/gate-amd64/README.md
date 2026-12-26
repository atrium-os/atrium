# Windows programs in a jail on x86-64: first run (2026-12-26)

Step R3 of [peregrinus.md §10.9](../../docs/spec/peregrinus.md), first part: an
unmodified `7za.exe` (7-Zip 24.09) under `vaahana-x86` (Vaahana PR 164, the
Windows runtime on FreeBSD x86-64) in a jail that jaild made from
`95-atrium-peregrinus-7z.toml`, as uid 1001.

Run in a cloud FreeBSD 16 amd64 guest (`ARCH=amd64 scripts/cloud-vm.sh setup`,
Vaahana with PR 165):

- bundle in `/usr/local/share/atrium/apps/pg7z/`: `vaahana-x86`, `7za.exe`,
  `run.sh`, `src/` (25 files), `bin/` (hard links to `/rescue/rescue`: sh, id,
  sysctl, md5, tail, sed, nc);
- `atrium-portcullisd-bootstrap --services-dir <dir with the manifest> --admin-socket ""`;
- output in `/var/log/atrium/atrium-peregrinus-7z.log`.

Result: add, test and extract succeed, 0 of 25 extracted files differ, the
bundle is read-only, the host's `/etc` and `/root` are not there, and the jail
has no network. jaild's policy refused the first three manifests (a `/bin`
mount, a bundle outside the allowed read-only paths, an exec path outside the
allowed prefixes) before this one.

Not yet, so this is not the gate:

- **No system-call filter.** The guest ran FreeBSD's GENERIC kernel, which has
  no sysfil. The gate needs `kernel.atrium` for amd64 and the `app` profile
  enforcing, with invariants I1 to I6 checked.
- The devfs ruleset is 20 (`atrium_governor`: the basic set plus `pressure`),
  chosen because the manifest needs a number; the gate uses the app ruleset.
- No window program: that needs frescod in the guest and the Peregrinus bridge
  moved to the current Vaahana.
- It is a service manifest, not a signed bundle launched through portcullisd.
