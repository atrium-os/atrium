# App, workspace and console jails through jaild

**Accepted 2026-11-25 (review H3, option (a)). J0–J2 are built.** §§1–2
describe the pre-J2 launch path. See [§4.2](#42-as-built-j2) for the deployed
path and [§4.3](#43-j2-integration-gates) for its application gates.

## 1. Why

[portcullis.md](portcullis.md) §2 says jaild is the only caller of
`jail_set`/`jail_remove`, and that portcullisd, the large policy
interpreter, only asks it. In practice portcullisd writes a jail.conf and
runs `jail -c` as host root for every app, workspace and console. jail(8)
runs that file's `exec.prestart`/`exec.created` strings as host root
through `sh -c`. So the strict validator in `jaild/src/validator.rs` gates
system services, components and the one-shot lane, but not ordinary apps.
Review finding C1 was a manifest entry that reached `exec.prestart`.

The goal is that every jail on the machine is created by jaild from a typed
request that its validator checks. portcullisd keeps its other root work
(overlay mounts, `pw`, registries) for now; that is M3.

## 2. What portcullisd does today

| Site | What it does | jaild today |
|---|---|---|
| `launch.rs` `run_one_jail_inner` (apps, setup and run phases, workers, debug) | `jail -c -f conf name` with the caller's stdio, waits for exit, then `jail -r` | `CreateJail` with `ExecSpec { stdio: true }` returns a procdesc; portcullisd already uses this for session components (`main.rs` `launch_session_component`) |
| `launch.rs` `create_persistent` (workspaces `workspace.rs`, console jails `console.rs`, empty consoles `empty.rs`) | `jail -c` with `persist`, entry `true` | `CreateJail` with `exec: None` |
| `remove_persistent`, `full_teardown`, the sweep in `launch.rs:2265`, `egress.rs`, `main.rs:1408` | `jail -r NAME` | `RemoveJail` |
| `console.rs:320`, `ide.rs:249/337`, `egress.rs:57` | `fork` + `jail_attach` + drop privileges in portcullisd | `ExecInJail` (pty only) |
| `jls` in `launch.rs`, `empty.rs`, `workspace.rs`, `console.rs` | parse text output for jid, path, persist | nothing: jaild's state has it but no query |

What the rendered jail.conf carries, and its jaild equivalent:

| jail.conf | Set by | jaild |
|---|---|---|
| `path`, `host.hostname/hostid/hostuuid`, `children.max` | `portcullis-jail` `build` | fields exist |
| `mount` lines (nullfs, tmpfs, sockets by capability) | capabilities, workspaces | `mounts: Vec<MountSpec>`, sources checked against `mount_sources` |
| `mount.devfs`, `devfs_ruleset` | `build` | `devfs_ruleset` |
| `exec.prestart = devfs -m … rule apply …` (capability devices: audio, input, …) | `build` | `devfs_grants` by name, applied by jaild; **mapping from capability to grant name needed** |
| `vnet = new` + `exec.created` ifconfig/route strings (loopback, full) | capabilities, `attach_routed_net` | `NetworkConfig::Loopback`, `Routed { mac, grants, fib }`: jaild builds the epair itself, so the shell strings go away |
| `exec.start = /<entry>`, `exec.jail_user` (host passwd), `exec.clean` | `build` | `ExecSpec { path, argv, env, uid, gid }`; **no supplementary groups** (jaild sets exactly `{gid}`) |
| `sysfil.*` | `app_sysfil` resolves the class in portcullisd | `syscall_profile`: jaild resolves the class from its own policy |
| `allow.unprivileged_proc_debug`, `allow.mount/raw_sockets/chflags/set_hostname = false`, `enforce_statfs = 2` | workspaces | **missing**: no `allow.*` fields |
| exec as the jail's root (`exec.jail_user = root`) | workspaces, consoles | **refused today** unless a service class allows it |
| `copies` (`/etc/localtime`) | `build` | not a jail parameter: portcullisd writes it into the overlay before the request, as now |

## 3. Changes to jaild

1. **An `app` class in the validator**, with the same shape as the
   service classes in `service_instance`. Policy gives an apps root
   pattern (for example `/var/lib/atrium/apps/*/*`), the app uid range,
   and the mount sources an app may get. jaild also reads the launch
   registry read-only and refuses an exec uid that is not registered for
   the jail's app and owner. This is an independent check, so a confused
   portcullisd cannot run an app as another app's uid.
2. **Supplementary groups** in `ExecSpec` (`groups: Vec<u32>`, at most
   16). Today apps get their groups from `initgroups` when jail(8) starts
   them: `home.rs` `grant_group`/`grant_persona_group` add the app's
   account to `files-<person>` and the persona groups. jaild refuses any
   group other than the exec gid and those two kinds for the jail's
   owner, and the privilege drop checks itself afterwards (`getgroups`
   equals the list).
3. **Named device grants for capabilities.** `jaild.policy.toml` maps each
   capability's device set (audio: `dsp*`, `mixer*`; input:
   `input/event*`; …) to a grant name. portcullisd sends names, never
   devfs rule text, and no shell runs.
4. **A `develop` class for workspaces**: `allow.unprivileged_proc_debug`,
   the four `allow.*` refusals and `enforce_statfs = 2` are set by jaild
   for that class, not sent as free parameters. An exec as uid 0 inside
   the jail is allowed only for `develop` and `terminal`, and only with
   `children.max = 0`, as today.
5. **`ExecInJail` with stdio** (no pty): three descriptors in, procdesc
   out, for the IDE's LSP/DAP servers and egress probes.
6. **`JailInfo { name }` → `{ jid, path, persist }`**, answered from
   jaild's state, so portcullisd stops parsing `jls`.

Every new field is bounded and validated as the existing ones are, and
anything the validator does not know is refused.

### 3.1 As built (J0)

- `CreateJailRequest.class`: `app { owner, app_id, debug }`, `develop
  { owner }`, `terminal { owner }`. Any class needs a login-name owner and
  `children_max = 0`. An app needs an exec whose uid and gid are not 0,
  whose uid the launch registry binds to that owner and app (read fresh
  per request; an unreadable registry denies), whose gid is that
  account's, and whose `groups` (at most 16, user range) are the owner's
  files groups (`files-<owner>`, `files-<owner>-<persona>` or home.rs's
  hashed form). `develop` and `terminal` are created empty.
- A classed jail gets `allow.mount/raw_sockets/chflags/set_hostname = 0`
  and `enforce_statfs = 2` set explicitly, not left to the kernel's
  defaults (which allow `set_hostname` and `unprivileged_proc_debug`), and
  `allow.unprivileged_proc_debug` only for `develop` or `app` with `debug`
  (an app under lldb-server, M10). Unclassed service jails are unchanged.
- `devices`: `fresco` (`fresco0`), `input` (`input/event*`), `camera`
  (`video*`), unhidden in the jail's own devfs by `devfs rule apply` with
  an argument vector, no shell. Audio has no class: Lyra serves it.
- `ExecInJail` gains `identity { uid, gid, groups }`, `cwd`, `umask` and
  `stdio` (exactly three descriptors, no pty, `setsid`). Into an app jail
  only as its recorded uid. Into `develop`/`terminal`: the jail's root as
  0:0 with no other groups, or the owner's own account or an app uid the
  registry binds to the owner, with that account's gid and the owner's
  files groups; with no identity and no `want_root` it is refused. The
  directory is entered after the drop, and failing to enter it is fatal.
- `JailInfo { name }` answers `{ jid, path, persist }` from jaild's state
  for jails jaild made (jid `None` when nothing runs in it).
- `ListenInJail { name, port }` (for `egress.rs`'s proxy and the M10
  debugger): a child attaches, binds 127.0.0.1:`port`, listens and passes
  the socket back; `develop` jails and `app` jails with `debug` only.
- Mounts: jaild now makes the mounts of a classed jail created empty (it
  ignored them before, which a workspace's would have hit); an unclassed
  jail with no exec still gets none, and says so in the log. Every nullfs
  into an `app` jail is `nosuid`, and `MountSpec.noexec` maps jail.conf's
  `noexec`. A destination that resolves outside the jail root once
  symlinks are followed is refused (a writable root can hold a link from
  an earlier run, and nmount follows it).
- An `app` jail may have `<apps.sockets_dir>/<name>` read-write for each
  name in `jaild.policy.toml` `[apps] sockets`, beside the global
  allowlist; a test keeps the list equal to what portcullis-jail mounts.

### 3.2 Invariant: the kernel picks every jid

jaild never asks for a jail's id at creation: `jail_set(2)` with
`JAIL_CREATE` gets no `jid` parameter, so the kernel hands ids out in
increasing order (`lastprid`) and reuses one only after wrapping at
`JAIL_MAX`. `jid` is passed only on `JAIL_UPDATE` of an existing jail
(`ffi.rs` `set_persist`). The GPU driver relies on this: it keeps a jail's
GPU account and its one-minute reset ban by jid with no generation number
([atrium-gpu-amd-rdna2.md](atrium-gpu-amd-rdna2.md) §5, "A reset an app
causes is charged to it"), so a new jail must not be able to take a
banned jail's id. A change that lets a caller choose a jid at creation
must first give the GPU accounts a generation the broker can't forge.

## 4. Changes to portcullisd and portcullis-jail

- `portcullis-jail` gets `JailConfig::to_create_request(&self) ->
  Result<CreateJailRequest, String>`, which **refuses** any parameter it
  cannot map instead of dropping it. A test runs every sample manifest
  through both renderers and checks each jail.conf parameter has its typed
  counterpart.
- `run_one_jail`, `create_persistent` and `remove_persistent` call jaild.
  They wait on the procdesc jaild returns, as `launch_session_component`
  already does, with the caller's stdio passed as `ExecSpec { stdio: true }`.
- A `CreateJail` for a persistent name jaild still has a record of, whose
  jail the kernel no longer has (a `jail -r` behind jaild's back, a crash),
  releases that record's rctl rules, network and mounts by name (never by
  its old jid, which the kernel may have reused) and goes on; a name whose
  jail still exists is refused `name.duplicate`.
- The `jail_attach` sites call `ExecInJail`. portcullisd no longer forks
  into jails.
- When the last caller is gone, `render_jail_conf`, `write_jail_conf` and
  the jail(8) code are deleted, which removes C1's whole surface.

### 4.1 As built (J1)

`to_create_request` lives in portcullisd (`src/jail_request.rs`), not in
portcullis-jail: portcullis-jail is also a dependency of memfed, which would
otherwise take jaild and its dependencies into its lockfile. It takes the
class, who the entry runs as (uid, gid, groups, arguments, environment,
stdio), the `full` network's resolved grants and the system call class,
and maps each jail.conf parameter or refuses the request:

- `exec.start` must be one plain absolute path; arguments come only from
  the caller, so J2 stops formatting `--persona …` into the string.
- `exec.prestart` is accepted only as exactly the devfs grants `build`
  renders, each of which must be a jaild device class.
- `exec.created` is accepted only as the loopback capability's string;
  a network already attached for jail(8) is refused.
- `allow.*`, `enforce_statfs` and `children.max` are accepted only at the
  values jaild itself sets for the class.
- `sysfil.*` needs a named class, which jaild resolves again.
- `mount.devfs = false` means no devfs; mounts must be nullfs `ro` or
  `rw`, under the root, with `noexec`, or `nosuid` in an app jail.
- `persist`, `exec.clean`, `exec.system_jail_user` and `exec.jail_user`
  carry nothing jaild needs: an exec'd jail ends with its entry, an
  empty one persists, and the identity is numbers from the caller.

Its tests run every shipped app manifest through `build` and the mapping
and then through jaild's validator with the shipped policy.

### 4.2 As built (J2)

- **Apps** (`launch.rs` `run_one_jail`): the setup phase and the app run in
  a jail of class `App{owner, app_id, debug}` with the entry exec'd by
  jaild as the app uid, its groups from `getgrouplist`, its home as the
  working directory and a clean environment (HOME, SHELL, USER, PATH,
  TERM). The `--persona`, `--document` and debugger arguments are an
  argument list. portcullisd waits on the returned process descriptor
  (kqueue `EVFILT_PROCDESC`), then has jaild remove the jail.
- **Workspaces** (`Develop{owner}`), **app consoles** (`con-<app>`,
  `Terminal{owner}`) and **the empty console** (`Terminal{owner}`) are
  empty persistent jails (`create_persistent`); shells, IDE commands and
  `pkg` go in with `ExecInJail` (a pty, or the caller's pipes), as the
  person's account with its files group, or as the jail's root for `pkg`.
- **The registries proxy and the debugger's way in** take a socket from
  `ListenInJail`; jaild brings the jail's `lo0` up first. The re-exec'd
  `--bind-in-jail` helper is gone.
- **Deleted:** `render_jail_conf`, `write_jail_conf`, `render_devfs_rules`,
  `attach_routed_net`, `ensure_devfs_isolation`, `ensure_network_ready`,
  the CLI's local launch fallback (an app tree given by path is now only
  `--dry-run`), and the `atrium-session` crate, which created session jails
  with `jail -c` from a setuid-root binary and was installed nowhere.
- **Still `jls`:** read-only lookups (`reclaim_abandoned_workbook`,
  `remove_jails_at`, `workbook_jail_active`); jid lookups by name use
  `jail_get(2)` (`jaild::ffi::jail_id_by_name`).
- **Left for later:** jaild's `AllocateNet`/`ReleaseNet` (a network for a
  jail jaild did not make) is now used only by `jclient` and
  `crypta-v2-gate.sh`; the service daemons (arca-courierd, cryptad,
  prelumd) still follow their `RemoveJail` with a `jail -r`. The
  `sysfil.*` parameters `build` still sets only tell the mapping that a
  class is needed.

### 4.3 J2 integration gates

Evidence reconciled 2026-11-28. The paths below are under
`~/atrium-vm/evidence/` on the Mac unless otherwise noted. The cloud runner
dispatches to four app scripts. The installed-app runs also exercise jaild
and Portcullis, which these four scripts do not deploy.

| Gate | J2 evidence and disposition |
|---|---|
| Sheets, `test sheets` | **Scroll gate pending.** On arm64 at `e20b8e982`, the signed Sheets launcher opened two document jails. A sibling could read its own journal and could not reach the first journal. The edited word survived recovery, and closing left zero document mounts. `sheets-j2-20261125T081404Z/` holds the host/guest binary hashes, jail lists, recovery and teardown records. The cloud script still needs its CSV screenshot and all scroll patterns on 1,048,576 rows. Check both outputs because the script can exit zero after a missing screenshot or failed benchmark. |
| Navigator UI, `test navigator-ui` | **Script passed.** The arm64 rerun built from the i6 checkout at `690b26a72`. Seven scenes, six narrow light/dark frames and the driven frames are in `navigator-ui-memory-show-20261126/ui-shots2/`. Its `ui-vm2.log` records three window-width assertions and six input assertions, zero failures. |
| Navigator live, `test navigator-live` | **Script passed.** At `5edf1a7bc`, `navigator-probes-20261126/live-vm4.log` records 76 successful checks and zero failures, including the Show in Files press. These two scripts ran directly on arm64. The installed J2 launch is independently witnessed at `067dced7e` with the repository’s app-class policy in the guest, binary hashes and I6.2 steps 5–7. [Navigator I6.2 results](navigator-islands.md#i62-second-part-gate-results-on-arm64-tessera-2026-11-25) |
| Mail, `test mail` | **Dovecot/Pigeonhole gate pending.** The eight-test `~/atrium-vm/mail-vm-check.log` is from November 19, before J2. The signed legacy/JMAP gate passed 42 native tests and reported guest exit 0. The installed S/MIME guest emitted its success marker and saved the Arca sheet; its outer runner exited 1 after a timeout. `5f645fb03` added guest-exit reporting. Both used jaild built at `46b8c4933` (includes `d6d0346aa` and `483276d70`), with the other staged binaries from `6de018f54`. See `mail/vm-2026-11-25-j2/rerun/`. |
| Automount, `vm-automount-check.sh` | **Host fixture passed on macOS arm64. Guest gate pending.** The host formatter at `e29285651` made the gate’s 64 MiB image with 19 bytes in `notes.txt`. Offline fsck reported CLEAN, and Capsa’s inline/chunked host readback test passed. The compressed fixture and logs are in `j2-automount-host-20261127/`. The [earlier automount run](device-assignment.md#69-as-built-tessera-sticks-read-only-2026-11-14) predates J2. The guest check needs a prepared amd64 guest, its sysroot and QEMU’s emulated xHCI on a Linux host. |

For the two pending app runs, use a powered-off J2 ZFS base with the
matching sysroot as described in [RUNBOOK §13.1](../../RUNBOOK.md).
Record the deployed jaild and portcullisd hashes along with each gate log.
The local arm64 `~/atrium-vm/vm.qcow2` has a UFS root partition and the
Navigator fixtures boot Tessera. No prepared amd64 base was found here. For
automount, point `VM_SSH_PORT` and `VMDIR` at the same disposable guest. The
Linux formatter build needs `libmd-dev`. The gate uses file-backed
`usb-storage` devices on the emulated controller.

## 5. Order of work

One path only (Shankar, 2026-11-25): there is no flag and no fallback. Each
kind of jail moves to jaild in the commit that deletes its jail(8) code.

| Step | What | Gate |
|---|---|---|
| J0 | jaild: `groups`, `JailInfo`, stdio `ExecInJail`, typed device classes, `develop`/`terminal`/`app` classes; validator tests for each refusal | jaild validator tests on the host; the existing service gates still pass in a VM |
| J1 | `to_create_request`, refusing anything it cannot map | host tests over every sample manifest |
| J2 | consoles, workspaces and apps through jaild in one sweep; `render_jail_conf`, `write_jail_conf` and the `jls`/`jail -r`/`jail_attach` code deleted; portcullis.md §2 and §3.3 updated | `vm-console-check.sh`, `vm-workspace-check.sh`, `vm-artifex-check.sh`, the Sheets, Navigator and Mail cloud gates (`cloud-vm.sh test`), `vm-personas-check.sh`, `lyra-vm-check.sh` |

J2 changes the launch path that the Sheets, Navigator and VPN threads use
every day, so it lands in one push that the coordinator announces.

## 6. Decisions (2026-11-25)

1. jaild refuses an app uid that the launch registry does not bind to that
   app and owner (§3 item 1).
2. Workspace and console jails keep running as the jail's uid 0 for now,
   with no mounts, raw sockets or children; jaild allows that only for the
   `develop` and `terminal` classes. Running them as the person's uid is a
   separate change.
3. One path only: no side-by-side flag (§5).
