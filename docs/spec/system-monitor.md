# System Monitor (`atrium-monitor`, `org.atrium.monitor`)

> **Status.** Proposal, 2026-12-21; design review taken in (§8). Item 5 of the everyday-apps
> list (image-viewer.md §8). Nothing is built. It needs a new system
> interface: today only memoryd and portcullisd see per-app usage, and the
> only list of running apps is the "Running in the background" list that
> forum-wm reads (background-apps.md §6).

## 1. What people get

- **Apps**: each running app, by persona, with CPU %, memory, disk reads
  and writes, and network sent and received, sortable; **Quit** and **Force
  Quit** for each.
- **System**: CPU per core, memory and compressed memory (zram), swap,
  memory pressure (`kern.pressure.memory`), disk and network totals,
  temperatures where the hardware reports them, battery, and uptime, with
  the last 5 minutes as small graphs.
- System services are one "System" row with their total, and can't be
  quit here.
- `portcullis apps` (§5) gives the same reads and actions from a terminal.

## 2. The rules this must keep

| Rule | How |
|---|---|
| An app can't watch other apps | Usage per app comes only from portcullisd's new `Usage` request, which answers only Monitor's own uid, forum-wm, and workspace and console uids. Ordinary apps get `EPERM`. |
| Workspaces run arbitrary code | A workspace or console uid is treated as an untrusted caller that belongs to the person: it sees and quits only its own persona's instances, gets coarse counters (§3.1), and needs a press to quit a windowed app (§3.2). |
| Personas stay apart | Only Monitor and forum-wm, which are system UI, see every persona of the session, grouped by persona. |
| One person can't watch another | Only that session's instances are listed. Another signed-in person's apps are not in the list and not in "System". |
| Least capability | Monitor is a system UI with its own uid (like Curia): `graphics = "fresco"`, `network = "none"`, no files, no clipboard, `embeds = []`, 128M, and the `usage` and `quit` grants that only system UIs may hold. |
| Ending an app | portcullisd does it (SIGTERM, then SIGKILL for Force Quit) by instance id, never by pid. Instance ids are random 128-bit values, so an old id from a log can't hit a new instance. Monitor is in the trusted set for quitting: its press in its own window is spent for each Quit, and Force Quit's confirm band, which names the instance, spends its own press. |
| Data at rest | None. Graph history is in memory, 300 samples. |
| Untrusted input | None from apps. Numbers come from the kernel through portcullisd. |

## 3. The system interface

### 3.1 portcullisd: `Usage` (new)

- Caller: Monitor's uid, forum-wm, or a workspace or console uid, checked
  with `portcullis-peer`. Anyone else: `EPERM`.
- Reply, for the caller's session only (and for a workspace or console
  caller, only its own persona), at most 256 instances, with a
  `truncated` flag past that:
  `{ instance, app_id, name, persona, started, cpu_ns, memory_bytes,
  swap_bytes, read_bytes, write_bytes, net_rx, net_tx }` per instance, and
  `system: { cpu_ns, memory_bytes }` for system services together.
- Sources: RACCT per jail (`rctl_get_racct("jail:<name>:")`: `cputime`,
  `memoryuse`, `swapuse`, `readbps` and `writebps` summed over time), and
  the counters of the jail's own vnet interface. A missing counter is
  `null`, never 0.
- At most 4 calls a second for Monitor and forum-wm. Workspace and console
  callers get one new answer a second, CPU in whole percent, disk and
  network in 64 KiB steps, so the counters can't time another app's
  activity (typing in a sheet, a page loading).
- RACCT needs `kern.racct.enable=1` at boot: the images set it in
  loader.conf, and if it is off `Usage` says "usage counting is off"
  rather than answering nulls.
- Machine totals (`kern.cp_times`, `vm.stats`, `hw.physmem`, zram, swap,
  pressure, `dev.cpu.N.temperature`, `hw.acpi.thermal`, battery) are
  sysctls any uid may read, so Monitor reads them itself.

### 3.2 portcullisd: `QuitApp` (new)

- `{ instance, force: bool, token }`. Caller: Monitor's uid with a frescod
  activation token for a press in its window, forum-wm (it already has
  Quit for background apps), or a workspace or console uid (§5), for its
  own persona only. From a workspace or console, quitting an instance
  with a window takes the system confirm sheet, Force Quit always does,
  and at most 4 quits a minute are allowed.
- Quit sends SIGTERM to the instance's processes and lets it exit; Force
  Quit sends SIGKILL to the jail. A supervised background app that is quit
  stays stopped until the next sign-in (background-apps.md §3.3).
- Only the caller's session's own instances. Unknown, ended or other
  sessions' instances: `ENOENT`.

## 4. The app

- `atrium-chrome` HeaderBar (AppMark `GAUGE`, capsule tabs Apps / System,
  palette), StatusBar with the CPU and memory totals, Phosphor icons.
  Force Quit is the destructive button in a confirm band ("Force Quit
  Mail? Unsaved changes are lost.").
- Samples once a second; when the window is hidden it stops asking.
- `CPU %` is the change in `cpu_ns` over the change in wall time, per
  instance, out of all cores (100 % = every core busy).

## 5. The command

```
portcullis apps [--json]               # the Apps tab
portcullis apps quit INSTANCE [--force]
portcullis stats [--json]              # the System tab, one sample
```

Reads go through `Usage`, coarse and for the terminal's own persona.
Quitting a windowless app needs no sheet. Quitting an app with a window,
and every `--force`, gets the system confirm sheet of background-apps.md
§5a naming the app, since not every app saves on SIGTERM. All are logged,
rate-limited (§3.2), and only the caller's own persona's instances can be
named.

## 6. Build steps and checks

| Step | What | Check |
|---|---|---|
| M1 | portcullisd `Usage` and `QuitApp` | VM: an ordinary app gets `EPERM`; a Personal workspace sees and quits nothing of Work; two sessions never see each other; a workspace's counters are coarse and 1 Hz; a 5th quit in a minute is refused; an ended instance is `ENOENT`; more than 256 instances set `truncated`; a positive control (a jail that burns CPU and allocates 200 MB shows it) |
| M2 | `portcullis apps`, `stats` | VM: `--json` agrees with `rctl -u jail:NAME` |
| M3 | Monitor window | host tests on recorded samples (CPU % maths, sorting, missing counters shown as "—"); VM screenshot |

## 7. Questions for Shankar

1. GPU memory per app is in frescod's budget, not RACCT. Add it in a later
   step through a frescod read for Monitor's uid? Recommended: later.

## 8. Design review taken in (2026-12-21)

Review: docs/reviews/2026-12-21-screenshot-monitor-passwords-design-review.md
(on the reviewer's branch).

| Finding | Change |
|---|---|
| SM-H1 workspaces see and quit other personas | workspace and console callers: own persona only (§2, §3) |
| SM-M1 Quit with no press | the confirm sheet for windowed apps and every Force Quit, 4 quits a minute (§3.2, §5); this replaces my earlier recommendation |
| SM-M2 counters as a side channel | 1 Hz, whole percent, 64 KiB steps for workspace and console callers (§3.1) |
| SM-M3 press not bound to the instance | Monitor is named trusted for quitting; Force Quit's band spends its own press (§2) |
| SM-L1 RACCT off by default | set in loader.conf; "usage counting is off" (§3.1) |
| SM-L2 the 256 cap | `truncated` flag, tested (§3.1, §6) |
| SM-L3 guessable instance ids | random 128-bit ids (§2) |

## 9. As built: M1 and M2 (2026-12-21, branch claude/project-thread-afs7tj)

Not yet run on a guest; the §6 VM checks are owed.

**M1, portcullisd.** `Request::Usage` answers `Response::Usage{apps,
truncated}` of `AppUsage` rows; `Request::QuitApp{instance, force,
activation}` answers `Ok`. The rules are in
`portcullis-policy/src/usage.rs` (host-tested, since portcullisd's tests
don't build on Linux); `portcullisd/src/usage_run.rs` runs them.

- Who asks (`usage::viewer`): forum-wm's session uid sees the person's
  whole session (System); `org.atrium.monitor` does too, but only when the
  system policy grants its installed manifest (`installed_by_system`, as
  for Screenshot). A workspace uid sees its own persona (Own), and so does
  the person's login uid (an Own viewer with no persona: Personal). Every
  app uid, console included (consoles run as the app's uid), is refused.
- What it counts. CPU time and resident memory come from one read of the
  kernel's process list (`kern.proc.proc`: uid, pid, jail, start, runtime,
  rss per process), grouped by app uid and shared by every caller for
  250 ms; not RACCT, whose `cputime` is in whole seconds, too coarse for a
  1 s CPU %. An entry whose size this build doesn't know is an error. Swap, disk and network are
  `None` ("—") until RACCT is read per jail at M3. Workspaces are not
  listed as apps. The machine row is not in Usage at all: its totals are
  sysctls any uid may read (below).
- Own callers get whole minutes of running time, 64 KiB memory steps, and
  the last answer again if they ask more often than once a second; System
  viewers get a new answer every 250 ms. Rows are sorted and cut at 256
  with `truncated`.
- Instances are random 128-bit ids keyed by (uid, app id, oldest pid,
  that process's start time), so neither a reused pid nor a reused uid
  names an old id's instance. A new instance on the uid kills the old id;
  a uid with no processes is forgotten. Quit reads the process list again
  and re-checks all four before it acts.
- Quitting (`usage::may_quit`). Own callers: their own persona, no window,
  no Force Quit, 4 a minute. The confirm sheet that would let them quit a
  windowed app does not exist, so that path is refused rather than
  allowed. Among System viewers only Monitor may quit, and each quit spends
  its APPROVE press. Quit is background_run's quit (so a background app
  isn't restarted), then `/bin/pkill -TERM -j JID -U uid` (`-KILL` for
  Force Quit), JID being the jail of the instance's oldest process. That
  reaches the app and any console of it (same uid, same jail) and nothing
  else; an instance not in a jail is refused, and a pkill that matches
  nothing answers "it had already ended".
- "The person" (an Own viewer with no persona) is `is_person`, the same
  test the workspace requests use: no registry entry, uid ≥ 1000, a home.

**M2, the commands.** `portcullis apps [--json]` reads Usage twice a
second apart and prints CPU % of all cores (`atrium_sysstats::cpu_percent`, shared with the window);
`portcullis apps quit ID [--force]` sends QuitApp (from a shell this is an
Own caller, so `--force` is always refused). `portcullis stats [--json]`
reads the new `atrium-sysstats` crate: `kern.cp_times` per core,
`hw.physmem`, `vm.stats.vm.v_free_count` times page size, `vm.loadavg`,
`kern.boottime`, `dev.cpu.N.temperature`, `hw.acpi.battery.life`; a value
the system doesn't give prints as null, never 0.

Tests: portcullis-policy `usage` 7, atrium-sysstats 3; portcullis-cli and
portcullisd type-check for aarch64-unknown-freebsd (their tests need
FreeBSD).

### 9.1 Review of M1 and M2 taken in

Review: docs/reviews/2026-12-21-system-monitor-m1-m2-review.md. No High.

| Finding | Change |
|---|---|
| M1 a `ps` fork per uid per answer | one `kern.proc.proc` read, grouped by uid (`usage::group`), cached 250 ms for every caller |
| L1 (uid, oldest pid) can repeat | key and recheck on (uid, app id, pid, start µs) (`usage::Instance`) |
| L2 pkill by uid only, relative paths | `/bin/pkill -j JID -U uid`; unjailed refused; "already ended" when nothing matched |
| L3 weak "is a person" test | `is_person`, shared with the workspace requests |
| Q3 `last` never pruned | answers older than 10 s dropped; instance ids of ended uids forgotten |

## 10. As built: M3, the window (2026-12-21)

`atrium-monitor/` (`org.atrium.monitor`). Not yet on frescod; the VM
screenshot of §6 is owed.

- The manifest asks for `graphics` and `app-usage`, a restricted
  capability (only the system policy grants it) whose one effect is the
  mount of portcullisd's socket; what Monitor sees still comes from
  portcullisd's viewer rule, which treats it as Monitor only when the
  system policy grants its installed manifest. The first VM run
  (2026-12-23) found that without a capability that mounts the socket
  Monitor never reached portcullisd at all.
  `scripts/monitor-bundle.sh` installs it, runs `portcullis policy grant
  --system org.atrium.monitor`, and checks the grant's hash against the
  installed manifest (as `screenshot-bundle.sh` does).
- A reader thread asks `Usage` and reads `atrium-sysstats` once a second
  while `Window::is_visible()`; hidden, it asks nothing.
- Apps tab: App, Persona, CPU, Memory, Running. CPU % comes from two
  readings of the same instance id over the wall time between them, out
  of all cores (`atrium_sysstats::cpu_percent`). An unknown value shows
  "—" and sorts last both ways. Pressing a heading sorts by it, and a
  second press reverses. The selection follows its instance id through
  sorting and goes when the instance does. Names from manifests lose
  control and bidi characters and are cut at 64 bytes. Two rows with one
  name show their registry app ids in brackets, because a name is only
  what a manifest says.
- Quit: the Quit button, Delete, or the palette. It sends `QuitApp` with
  that press's or key's activation token. Force Quit (button,
  Shift+Delete) opens a band: "Force Quit NAME (PERSONA)? Unsaved changes
  are lost." The band keeps the instance id it asked about and quits that
  id, never whatever is selected at the time. Only the band's own Force Quit button or Enter, each with its own
  press, sends `force: true`. The band closes when its instance goes, so a
  restarted app under a new id is never force quit by an old question.
  The window has no accent CTA. The core bars use `accent_mark`.
- System tab: CPU, memory used of total, load, uptime, battery, and one
  bar per core with its temperature where the hardware gives one.
- StatusBar: "CPU n% · Memory used of total", then the last word on a
  quit. On the right: the app count, plus "more not listed" when
  truncated.

Tests: 7 model tests (lib) and 5 window tests (tests/window.rs). Positive
controls: letting Force Quit through without the band fails
`quit_sends_the_press_and_force_quit_asks_first`, and keeping a selection
whose instance ended fails `the_selection_follows_its_instance_and_goes_with_it`.

### 10.0a Delete asks first

The first VM run with portcullisd reachable found Delete's Quit refused:
frescod lets a key press approve (`APPROVE`) only if it is Enter, and
Delete is a shortcut. So Delete (and the palette's Quit App…) now opens
the same band as Shift+Delete, saying "Quit NAME (PERSONA)?", and the
band's Enter or Quit button sends the quit with its own press. Quit in
the bar quits at once with its click.

### 10.0 The VM check

`scripts/vm-monitor-check.sh` (25 checks) PASSED 25/25 on 2026-12-23
(run 3, main b7f08c584, amd64 KVM guest; evidence
`~/atrium-vm/evidence/monitor-2026-12-23-run3/` on girivs-ubuntu). Runs 1
and 2 found that Monitor had no portcullisd socket (the `app-usage`
capability, 7d546d77f) and that Delete's press can never approve a quit
(§10.0a, 33dfc067b). It drives the
§6 checks that need no second session or workspace: `portcullis apps` as
the person (Clock listed, coarse, uncounted values null, memory agreeing
with `ps`), Clock's uid refused, quit and Force Quit refused from a shell
for a windowed app, `portcullis stats --json`, Monitor's own jail and uid,
its window, Shift+Delete then Escape quitting nothing, Delete quitting
Clock with the band's Enter, and Usage refusing Monitor once its system
grant is revoked. Still owed: workspaces and personas, a 5th quit in a
minute, more than 256 instances, and the CPU-burning positive control.

### 10.1 Review of M3 taken in

Review: docs/reviews/2026-12-21-system-monitor-m3-review.md. No High and
no Medium.

| Finding | Change |
|---|---|
| L1 the band quits `chosen()` | the band holds its instance id and quits that id (tested) |
| L2 a name can claim another app's words | the band names the persona; rows that share a name show their app ids |
| LB-H1 (found with `app-usage`, older than it) any jailed holder of portcullisd's socket could send `Launch` with `bypass_policy` and start any installed app with all its capabilities, unapproved | portcullisd checks `Launch` by the peer uid (`portcullis_policy::launch_gate`): a registered caller never bypasses, and only `app-launch` or a workspace's terminal (through the approval) launches; an app's console (the app's uid) can't `portcullis launch`. LB-M1: an unregistered caller launches only if it is root or a person (login uid with a home), never a system service (monstratord reaches the socket) |
