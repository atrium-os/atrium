# System Monitor (`atrium-monitor`, `org.atrium.monitor`)

> **Status.** Proposal, 2026-12-21, for review. Item 5 of the everyday-apps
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
| An app can't watch other apps | Usage per app comes only from portcullisd's new `Usage` request, which answers only Monitor's own uid, forum-wm, and workspace and console uids, and only for the caller's own session. Ordinary apps get `EPERM`. |
| One person can't watch another | Only that session's instances are listed. Another signed-in person's apps are not in the list and not in "System". |
| Least capability | Monitor is a system UI with its own uid (like Curia): `graphics = "fresco"`, `network = "none"`, no files, no clipboard, `embeds = []`, 128M, and the `usage` and `quit` grants that only system UIs may hold. |
| Ending an app | portcullisd does it (SIGTERM, then SIGKILL for Force Quit) by instance id, never by pid, so a reused pid can't be hit. A press in Monitor's window (a frescod activation token) is spent for each. |
| Data at rest | None. Graph history is in memory, 300 samples. |
| Untrusted input | None from apps. Numbers come from the kernel through portcullisd. |

## 3. The system interface

### 3.1 portcullisd: `Usage` (new)

- Caller: Monitor's uid, forum-wm, or a workspace or console uid, checked
  with `portcullis-peer`. Anyone else: `EPERM`.
- Reply, for the caller's session only, at most 256 instances:
  `{ instance, app_id, name, persona, started, cpu_ns, memory_bytes,
  swap_bytes, read_bytes, write_bytes, net_rx, net_tx }` per instance, and
  `system: { cpu_ns, memory_bytes }` for system services together.
- Sources: RACCT per jail (`rctl_get_racct("jail:<name>:")`: `cputime`,
  `memoryuse`, `swapuse`, `readbps` and `writebps` summed over time), and
  the counters of the jail's own vnet interface. A missing counter is
  `null`, never 0.
- At most 4 calls a second per caller; past that the last answer is
  returned again.
- Machine totals (`kern.cp_times`, `vm.stats`, `hw.physmem`, zram, swap,
  pressure, `dev.cpu.N.temperature`, `hw.acpi.thermal`, battery) are
  sysctls any uid may read, so Monitor reads them itself.

### 3.2 portcullisd: `QuitApp` (new)

- `{ instance, force: bool, token }`. Caller: Monitor's uid with a frescod
  activation token for a press in its window, forum-wm (it already has
  Quit for background apps), or a workspace or console uid (§5).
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

Reads go through `Usage`. `quit` only takes something away and the app
can save on SIGTERM, so by the CLI rule (background-apps.md §5a) it needs no
confirm sheet. `--force` can lose unsaved work, so it gets the system
confirm sheet of §5a. Both are logged, and only the caller's own session's
instances can be named.

## 6. Build steps and checks

| Step | What | Check |
|---|---|---|
| M1 | portcullisd `Usage` and `QuitApp` | VM: an ordinary app gets `EPERM`; a workspace sees only its own session; two sessions never see each other; an ended instance is `ENOENT`; a positive control (a jail that burns CPU and allocates 200 MB shows it) |
| M2 | `portcullis apps`, `stats` | VM: `--json` agrees with `rctl -u jail:NAME` |
| M3 | Monitor window | host tests on recorded samples (CPU % maths, sorting, missing counters shown as "—"); VM screenshot |

## 7. Questions for review

1. Should Quit from a workspace terminal ask for a press, since it can
   lose unsaved work? Recommended: no for Quit (the app gets SIGTERM and
   can save), and yes for Force Quit, with the confirm sheet of §5a.
2. GPU memory per app is in frescod's budget, not RACCT. Add it in a later
   step through a frescod read for Monitor's uid? Recommended: later.
