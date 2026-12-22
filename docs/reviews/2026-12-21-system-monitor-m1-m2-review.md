# System Monitor M1–M2 review: Usage, QuitApp, `portcullis apps`, sysstats

Reviewed: `60a1b91e1` on `claude/project-thread-afs7tj`
(docs/spec/system-monitor.md §9). Design review:
[2026-12-21-screenshot-monitor-passwords-design-review.md](2026-12-21-screenshot-monitor-passwords-design-review.md).

Tests: portcullis-policy `usage` 8/8 and atrium-sysstats 2/2 pass. No VM run.

The rules match the accepted design. Viewers are named by peer uid:
forum-wm's session entry and Monitor (only when the system installed it)
are System. Workspaces and the person's own login are Own: their own
persona only, coarse counters, 1 Hz, no Force Quit, no windowed quits,
and 4 quits a minute. Apps and consoles are refused. Monitor's quits spend
an APPROVE press. Instance ids are random, 128-bit, and dropped when the
uid's instance changes. The deviations are fine: ps instead of RACCT,
None for unknown counters rather than 0, consoles refused, and Own quits
of windowed apps refused until the sheet exists.

No High.

## Medium

**MON-M1. One `ps` per app uid per answer.** `running()` forks `ps -U
uid` for every uid of the person on every Usage call. Monitor may ask
every 250 ms, and forum-wm as well. With 50 instances that is 200 forks
a second, and at the 256-instance cap it is about 1000, all from host
root. The Monitor then makes the machine busy, which skews the numbers it
shows. Fix: take one snapshot per answer, either with the
`kern.proc.all` sysctl (`atrium-sysstats` already reads sysctls;
`kinfo_proc` has `ki_ruid`, `ki_pid`, `ki_start`, `ki_runtime`,
`ki_rssize` and `ki_jid`) or with one `ps -ax -o
ruid=,pid=,lstart=,cputime=,rss=,jid=`, and group by uid. Cache that
snapshot for 250 ms across all viewers. Add a test that one answer takes
a single snapshot (for example, count the reader calls through a seam).

## Low

**MON-L1. The instance key is a pid, not a start time.** `InstanceIds`
and the quit recheck key on `(uid, oldest_pid)`. The comment says
"process start", but the value is a pid. If an instance exits, its uid
goes to another instance, and that instance's oldest process gets the
same pid, the old id names the new instance. This needs pid wrap
(sequential pids at about 99999, and a workspace can churn pids), and
then `may_quit` still applies, so nothing crosses persona or owner. But
Monitor's confirm band could quit an app it didn't show. Fix: key on
`(uid, app_id, oldest pid, its start time)` (`ki_start`, or `lstart`)
and check all four again at quit. That answers your first question: no
cross-boundary hit, but a wrong-instance quit within the same person and
persona is possible in theory, so close it.

**MON-L2. `pkill -U uid` is scoped by uid, not by jail.** To your second
question: the real uid matches every process with that uid anywhere on
the host. App uids are unique per instance, so this hits only that
instance, plus its console, which runs as the same uid. That's probably
right, but say so in §3.2. The spec says Force Quit "sends SIGKILL to
the jail". Use `pkill -j JID -U uid`, or `jail_remove` for Force Quit,
so a uid shared by mistake (a stale registry line, or a base service
whose uid number collides) can't widen the blast. Also call `/bin/ps`
and `/bin/pkill` by absolute path. portcullisd runs as root, so don't
rely on `PATH`. Report a pkill that matched nothing (exit 1) as
"already ended", not `Ok`.

**MON-L3. Who counts as "the person's own login".** An unregistered
uid ≥ 1000 whose passwd entry has a real home directory becomes `Own`
with `owner` set to that user's name. Today that only lets such a user
see their own instances, which is none for a service user, so nothing
leaks. But "has a home" is a weak test for "is a person". Use the same
proof as `handle_workspace` uses for a person, or Vestibulum's session
list, and add a test where a service uid with `/var/empty` is refused.

## Your third question: the pacing for Own viewers

It's adequate. Own viewers see only their own persona, in the same key
group and the same trust domain, so the side channel SM-M2 worried about
(one persona reading another's activity) is closed by the persona filter
rather than by the pacing. Within one persona, 10 ms CPU steps, 1 MiB
memory and 1 Hz answers (cached in between) leave no channel a
workspace couldn't get more cheaply from its own timing. One
refinement: `last` is keyed by uid and never pruned. Drop entries when
the uid leaves the registry.

## Recheck of `1ccfd417f`

All fixed. portcullis-policy `usage` 7/7 pass.

- **M1:** one `kern.proc.proc` read (processes, not threads), bounded at
  `MAX_PROCS`, retried on ENOMEM, refused when the length isn't a whole
  number of entries or `ki_structsize` differs from this build's. It is
  grouped in `usage::group` and cached for 250 ms. Quit clears the cache
  first, so its recheck is fresh.
- **L1:** the key is `(uid, app_id, oldest pid, start µs)`, rechecked at
  quit. **L2:** `/bin/pkill -j JID -U uid`, unjailed instances refused,
  and exit 1 reported as "already ended". **L3:** a shared `is_person()`.
  **Q3:** `last` is pruned, and `InstanceIds::keep_only` forgets uids
  that are gone.

Nothing open on Monitor M1–M2 apart from the VM run.
