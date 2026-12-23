# Clock (`atrium-clock`, `org.atrium.clock`)

> **Status.** Accepted 2026-12-22 (§8: background with a bar item, the
> loud alarm card, Stop/Snooze on a locked seat); design review taken in
> (§11). K1 the model (§12) and K2 the window, the bar item and the file
> (§13) built, not on frescod; K3 next.
> Item 8 of the everyday-apps list (image-viewer.md §8).

## 1. What it is

Alarms, timers, a stopwatch and world clocks, as on every other OS. The
part that matters is that an alarm rings when it is due: with the window
closed, the screen locked or another app in front. The rest is a window.

It is not Calendar (events, people, reminders before meetings; Fasti owns
those) and not the bar's clock (Forum shows the time).

## 2. The Atrium way

| Rule | How |
|---|---|
| Least capability | `atrium.toml`: `graphics = "fresco"`, `status-item = true` (the next alarm in the bar, and the menu that opens the window), `alarms = true` (§5, new, granted by the person like `status-item`), `network = "none"`, no clipboard, no picker, no workers, `[background.resident] start = "sign-in"` with `[resources] memory = "96M"`, `cpu = 5`. No audio grant: the sound is Praeco's (§5). |
| Data at rest | Alarms, timers' names and the chosen cities in the app's own data (`$HOME/clock.toml`, one file, atomic replace as in Notes), in the persona's key group. Each persona's Clock is its own instance with its own alarms. |
| Untrusted input | None from outside. Its own file is read with bounds (§6) since a crash or full disk can leave anything; a file that fails is kept aside as `clock.toml.bad` and the app starts empty, saying so. |
| Time zones | `chrono-tz` (MIT/Apache-2.0, IANA 2025b embedded, already used by Calendar): no `/usr/share/zoneinfo` in the jail, the same answers as Calendar. Alarms are in wall time of the device's zone (or a zone chosen per alarm, later), recomputed when the zone or the clock changes. |
| Look | `atrium-chrome`: `AppMark` (Phosphor "alarm", added to Pergola's verified icons in K2 with "timer" and "stopwatch"; `GLOBE` exists), `HeaderBar` with capsule tabs Alarms · Timers · Stopwatch · World, one `accent_fill` action per tab (New alarm, Start, Start, Add city), `StatusBar` ("Next alarm Tue 06:30, in 9 h 12 min"), `CommandPalette`. |
| CLI parity | §7. |

## 3. Running when the window is closed

The window can close; the alarms can't stop. Clock uses what
[background-apps.md](background-apps.md) §3 built, nothing new:

- The manifest asks for `[background.resident] start = "sign-in"`,
  `restart = "on-failure"`. The person allows it on first launch (the line
  "Open Clock when you sign in", unchecked by default, and Settings › Apps).
  Clock's first-run sheet says why: "Alarms ring only while Clock runs."
- Closing the window hides it; the process stays, with no window, holding
  the timers. The bar item (forum-status-items.md) shows the next alarm
  and its menu has Open Clock, the next three alarms with an on/off
  switch each, running timers, and Quit. Opening Clock from the dock while
  it runs opens that menu (background-apps.md §3.4).
- Not allowed in the background: the window says "Alarms ring only while
  this window is open" in the status bar, and closing the window with an
  alarm on asks first ("Close Clock? Alarms won't ring until it opens
  again.").
- Quit from the bar or the "Running in the background" list stops it until
  the next sign-in; the alarms are kept and ring after the next start if
  still due within 5 minutes, otherwise they are marked missed (§5).

Asleep, signed out or powered off, nothing rings (§9 later: an RTC wake).

## 4. The window

- **Alarms.** A list: time, label, repeat days, on/off. Edit in a sheet:
  hour and minute fields, the days (or once), a label (64 characters), the
  snooze length (5 / 10 / 15 minutes). Delete with Undo in the status bar.
- **Timers.** Several at once (at most 16), each with a name, counting down
  with pause, reset, +1 min. Recent lengths kept as one-press starts.
- **Stopwatch.** Start, lap, stop, reset; laps listed with the fastest and
  slowest marked. Runs off `CLOCK_MONOTONIC` (Rust's `Instant`), which on
  FreeBSD counts time asleep, so a stopwatch or timer left running over
  a suspend includes it; a wall-clock change doesn't touch either.
- **World.** Cities chosen from the IANA zone list (search by city or zone
  name), each with its time, date when not today, and the offset from
  here.
- Keys: Ctrl+N new in the current tab, Space start/stop, L lap, Ctrl+1..4
  tabs.

## 5. Ringing

An alarm or a timer that is due posts to Praeco. Today Praeco has the
ordinary post (a toast, no sound) and Fasti's live reminder
(tabula.md §5.3, generic text, low urgency, no sound). An alarm needs
three things neither gives: it **sounds**, it **stays** until stopped or
snoozed, and it **rings through quiet hours** (the person set it). So:

- **Praeco `POST_ALARM` (new):** `{ id, due (Unix ms), label,
  snooze_secs }`. Praeco takes it only from a launched app whose manifest
  declares `alarms = true` and whose person granted it (a capability like
  `status-item`, shown on the install sheet as "Ring alarms, even in quiet
  hours"; not a system grant, so Clock keeps its console, §7), in the
  poster's own owner and persona.
- **Bounded by its shape** (praeco host tests for each refusal): `due`
  within 2 minutes of Praeco's own clock; one ring per (app, id, due);
  at most 6 rings an hour per app; at most 4 alarms pending, one sounding
  at a time, the rest queued; quiet hours are passed only when all of
  these hold. Anything else is refused, never folded into a toast.
- **The surface** is the shelf's, drawn by Forum: a large card with the
  time, the label, **Stop** and **Snooze**, above other windows, with no
  focus stolen from typing (keys reach it only when the person clicks it).
- **On a locked seat** Forum draws nothing over the lock screen: the lock
  surface (Vestibulum/Ostiarius) draws the alarm itself, "Alarm" and the
  time, not the label, with Stop and Snooze sent to Praeco; input reaches
  only those two buttons. If the seat isn't active (another person's, or
  none), the alarm doesn't ring there; it is posted as missed when the
  seat becomes active.
- **The sound** is played by the shelf that draws the card (praecod is
  not a launched app and has no audio), as a Choragus `Alarm` stream:
  only the shelf's app may open one, no per-app level or mute touches
  it, and it plays at least at half level even when the master is
  muted (a muted laptop still wakes its person). It rises over 30 s and
  stops when Praeco stops the card (Stop, Snooze, the turn passing, or
  missed after 10 minutes). If it can't play, Praeco tells the app,
  which says so with an urgent notice; the card stays. Praeco's "one
  sound a minute per app" limit doesn't apply to alarms.
- **The answer** (Stop, Snooze) goes back to Clock on its Praeco
  connection; Clock reschedules a snooze itself. Praeco keeps nothing
  after Stop.
- **Late.** An alarm found due more than 5 minutes late (after sleep, a
  Quit, a crash) never rings: it is one silent "Missed alarm 06:30" post.
  Several are one summary.
- **Wall clock changes.** Clock never sleeps longer than 60 s, recomputes
  the next due time from `CLOCK_REALTIME` on every wake and on Curia's
  time-zone change, and never trusts a sleep length (test: a 2 h jump
  during a wait is one missed alarm); an alarm whose time was skipped by a forward
  change rings once at the first instant after it, one repeated by a
  backward change rings once.

## 6. Bounds

64 alarms, 16 timers, 32 cities, labels and names 64 characters with
controls and bidi stripped, `clock.toml` at most 64 KiB, timers at most
99 h 59 min. Over a bound, the action is refused with the reason.

## 7. The command

As Notes: `clock` in Clock's own console (homes.md §4; the bundle's
`/bin` is on the console's PATH): `clock alarms`, `clock alarm add 06:30
[--days mon-fri] [--label TEXT]`, `clock alarm on|off|delete ID`,
`clock timer 25m [NAME]`, `clock timers`, `clock world [ZONE…]`,
`clock time ZONE`. It edits the same file under the same lock as the
running Clock. Both take the `flock` only for one edit (read, change,
atomic replace), never for life, since a resident Clock would otherwise
keep the command read-only forever; Clock looks at the file's identity
and age at least every 2 s and reloads. Timers live in Clock on
monotonic time, so `clock timer` asks (the file's `asked`, started by
the running Clock from when it was asked) and `clock timers` reads what
Clock last wrote (`timers`). The console can't make Praeco ring
anything the app couldn't.

## 8. Questions for Shankar

Answered 2026-12-22: all three as recommended (background with a bar
item; the loud alarm card, gated per §5 by the `alarms` capability and the
alarm's shape, as the review asked; Stop/Snooze without unlocking).

1. **Alarms with the window closed.** Clock runs in the background once
   you allow it, with its bar item (recommended), or alarms only while the
   window is open (no background, no bar item).
2. **Alarm surface.** A new Praeco alarm post that sounds, stays until
   Stop/Snooze and rings through quiet hours, only for the system-granted
   Clock (recommended), or an ordinary toast with Praeco's usual sound
   limits.
3. **Locked screen.** Stop and Snooze work without unlocking, label
   hidden (recommended), or unlock first.

## 9. Later

- Waking the machine from sleep for an alarm (RTC wake; needs a kernel
  and power-management path).
- A zone per alarm; bedtime and sleep schedules; alarms on other devices.
- Custom alarm sounds (picked files, decoded in a worker).

## 10. Build order

K1 the model (alarms, repeat rules, next-due across zone and clock
changes, timers, stopwatch on monotonic time) with host tests including
DST skips and repeats in `Europe/London` and `America/New_York`, the
Kolkata half-hour offset and a date-line jump. K2 the window and the bar
item, headless tests. K3 Praeco `POST_ALARM` with its gate and the shelf
card (praeco host tests; the card needs a frescod run). K4 the `clock`
command, `scripts/clock-bundle.sh` (no system grant), the HANDOFF row.
The `alarms` capability (portcullis-toml, the install sheet's words, the
launch registry) comes with K3, and the lock surface's alarm with it.

## 11. Design review taken in (2026-12-22)

Review: docs/reviews/2026-12-22-clock-design-review.md (no High). M1 the
gate is a person-granted `alarms` capability, not a system grant (a system
grant would refuse the console, so `clock` couldn't exist); M2 Praeco
bounds an alarm by its shape (§5); M3 the lock surface draws the alarm on
a locked seat, Forum never over it. Lows: waits capped at 60 s and
recomputed from the real clock; the stopwatch's clock said; the lock per
edit with `EVFILT_VNODE` reload (§7); missed alarms posted when the seat
becomes active.

## 12. K1 as built (2026-12-22)

`atrium-clock/src/model.rs`, no I/O: `Book` (alarms, cities, recent timer
lengths, `seen_until`) with `check(now, tz)` ringing every alarm due in
`(seen_until, now]` once, as `Missed` if more than 5 min late, at most a
day back, never twice on one local date (`rang_on`, so a clock set back
doesn't ring again); a skipped local time rings as the clock jumps, a
repeated one at its first instance; snooze; `bounded()` for a damaged
file. `Timers` (16, monotonic, each said once when it ends) and
`Stopwatch` (laps, fastest/slowest). `chrono-tz` for zones, city search
and offsets. 6 host tests (`tests/model.rs`): London and New York
changes, Kolkata and Kiritimati, weekdays/once/snooze, a clock set back,
a 2 h jump, three days away, bounds and parsing, timers and laps. Mutants
without the once-a-date rule or taking the later of a repeated hour fail.

### 12.1 K1 review taken in (2026-12-22)

K1-M1: a snooze is looked at before `on`, so a once alarm that rang (and
turned off) still rings after its snooze. K1-M2: a once alarm keeps its
own instant (`once_at`), fixed when it is made, changed or turned on
(`Book::arm`); it rings then or is missed, however late, and turns off. It
never rings on a later day. K1-L1: `check` walks every due in its window
and rings the latest; any older one is a single missed. A clock set back
delays a snooze by as much. Tests `a_once_alarm_keeps_its_day_and_its_snooze`
and `two_dues_in_one_window_ring_the_latest`; mutants without them fail.

## 13. K2 as built (2026-12-22)

- `src/file.rs`: `$HOME/clock.toml`, read as a regular file only, never
  through a link, at most 64 KiB, TOML, then `bounded()`. Every change
  is one edit under `flock` (waits at most 2 s): read, change, write a
  0600 `O_EXCL` temporary, fsync, rename, fsync the folder. A bad file is
  moved to `clock.toml.bad` and Clock starts empty, saying so; an edit
  never writes over a file it can't read. 3 tests.
- `src/ui.rs`: `ClockView` (four capsule tabs, the alarm editor band,
  the timer length with recent lengths, the world search) and `Run`,
  which lives with the process. `Run::tick` writes the file (rang,
  `seen_until`) before it returns what rings, so a crash can't ring twice;
  between rings it keeps the last look in memory, so the file is written
  only when something is due. `wake_in` is at most 60 s.
- `src/bar.rs`: the bar menu (Open Clock, the next three alarms with
  switches, running timers, Quit Clock) and what each index does.
- `src/bin/atrium-clock.rs`: one loop; the window opens and closes (a
  resident Clock closes to the bar, any other Clock quits on close);
  without a window it waits on the bar's messages for at most `wake_in`.
  It reloads when the file's inode, time or size changes. It rereads
  the device zone (`TZ`, then `/etc/localtime`) every minute. Until K3
  an alarm is posted as an urgent Praeco notice.
- **Owed to K3** (generic, in portcullisd): `ATRIUM_RESIDENT=allowed`
  in a resident-asking app's environment when this person allowed it,
  so Clock knows whether to say "Alarms ring only while this window is
  open". It reads the variable now and assumes not allowed without it.
  Also owed: `alarms = true` in the manifest and its parser, and the
  question when a non-resident Clock closes with an alarm on.
- Manifest `atrium.toml` (graphics, no network, status-item, resident at
  sign-in, 96M, 5 % CPU), checked in portcullis-toml's `app_manifests`.
- Tests: 5 window tests (the editor to a ring, bad input and edit/delete,
  timers and the stopwatch's keys including a held key, the world clock,
  the command's edit and a missed alarm), 1 for the bar menu.

### 13.1 K2 review taken in (2026-12-22)

K2-M1: a ring never waits on the disk. If the edit that records it fails
(full disk, the lock held, a bad file), Clock checks the book in memory,
rings anyway and says "Clock couldn't save its alarms"
(`an_alarm_rings_even_when_the_file_cannot_be_written`). K2-M2: `arm`
stamps `armed_at`, and an alarm is never due at or before it, so an edit
or a switch never reopens time that has passed; a restart from an older
`seen_until` neither rings again nor says missed
(`changing_an_alarm_never_reopens_time_that_passed`). The command never
stamps `seen_until`. L1: a bad file goes to a fresh `clock.toml.bad-<tag>`,
keeping earlier ones. L2: until reload uses `EVFILT_VNODE`, the stat
check can be up to 60 s late when the window is closed. Mutants for M1
and M2 fail their tests.

## 14. K3 (built)

- `praeco/src/alarms.rs` (built, reworked after the K3 review): the
  rules and the queue, no I/O. `admit` refuses a snooze outside 1 to
  60 min (`Malformed`), a due more than 5 min from Praeco's clock
  (`NotNow`; the same bound as Clock's "late", one constant), a repeat of
  one (poster, id, due) (`Again`; the poster picks both, so the real
  limits are the next two), more than 6 fresh alarms an hour per poster
  (`TooOften`), and a fifth pending alarm per poster (`Full`). Praeco owns
  the snooze: Snooze puts the same alarm back at now + its length, at
  most 12 times, with no new post. One alarm sounds at a time and posters
  take turns: when another poster's alarm waits, the one sounding gives
  way after 60 s and stays as a silent card; every card can be answered.
  An alarm 10 minutes past its first sound is missed, and so is every
  alarm of a poster not on the active seat (`drop_where`). 6 tests in
  `praeco/tests/alarms.rs`; without turns, `posters_take_turns` fails.
- The `alarms` capability (built): `portcullis-toml` `alarms`, Curia's
  words "Ring alarms, even in quiet hours", and `portcullis-jail` mounts
  praecod's `praeco-alarm/` socket read-only only for it (test);
  `etc/jaild.policy.toml` lists the socket. Clock's manifest asks for it.
- `ATRIUM_RESIDENT` (built): portcullisd passes `allowed` or `not` to an
  app whose manifest asks to run in the background, from the person's
  policy for this persona and the installed manifest's hash; a policy
  that can't be read grants nothing.
- K3 recheck Lows (taken in): past 12 snoozes the card has no Snooze and
  a Snooze press does nothing (the alarm keeps ringing until Stop); a
  poster's snoozed alarms don't count toward the 4 pending, and are
  capped apart at 16.
- The wire (built, `praeco/src/alarm_desk.rs`): praecod listens on
  `/atrium/sockets/praeco-alarm/praeco-alarm.sock` (`PRAECO_ALARM_SOCKET`).
  The poster is the launch registry's answer for the peer's uid, never
  what it sends; `POST_ALARM` is bounded (`POST_MAX`) before it is
  decoded; an owner not on the seat (locked counts as on) is refused.
  On OK the reply carries a token and from then the connection carries
  only that alarm's `ALARM_ANSWER`s (Snooze, then Stop or Missed); no
  other connection, even the same app's, hears them. A ticker brings
  the queue to the time and the seat each second; at most 256 alarm
  connections at once. The shelf (a subscriber uid) sends `ALARM_LISTEN`
  for a stream of `ALARM_CARDS` and `ALARM_ACT {token, snooze, press}`;
  Praeco spends the press (frescod's `ACTION` grant to the shelf's own
  uid) before it acts, else `NO_PRESS`. 5 tests in
  `praeco/tests/alarm_wire.rs`; without the size check or the seat sweep
  a test fails.
- The shelf's card (built, `forum-shelf`): the shelf jail
  (`notification-shelf`) reaches the alarm socket read-only; cards are
  drawn above the toasts, larger, with the time, the label, Stop and
  Snooze (Snooze only while the card offers it), only for the shelf's
  person and persona and only on an unlocked seat. A click is granted
  by frescod and sent off the drawing thread.
- Clock (built): a due alarm or timer goes to `POST_ALARM` with its own
  snooze length (timers: 1 min, ids apart); Clock never snoozes in its
  own model, so nothing rings twice. Without the socket (no `alarms`)
  it is an urgent ordinary notice; a refusal, a Missed answer, or
  Praeco going away is a "Missed" notice, never silence.
- Wire review (K3w, taken in): M1 connections are bounded per poster
  uid (`PER_POSTER` = 22) and for all posters (256); the shelf and the
  lock screen have their own places (8 each), so a poster can't crowd
  them out; a connection must speak within 5 s. M2 every alarm that
  sounds has a surface that shows it: the shelf shows its person's cards
  of every persona (another persona's with its name and without its
  label) and the lock screen shows them while locked. (a) praecod takes a
  poster only if the person granted `alarms` to the installed manifest
  (`Policy::alarms_granted`, hash of `/var/lib/atrium/apps/<id>/atrium.toml`);
  the mount alone isn't the gate. (c) a timer Praeco refuses for its
  rate is an urgent "Timer done", not a missed one. L1 the cards go only
  to the seat's person's surfaces, and while locked without labels.
- The sound (built, `forum-shelf/src/chime.rs`): a deviation from §5's
  "Praeco's own sound": praecod isn't a launched app and has no audio
  grant, so the shelf plays it, as a Choragus notification stream (the
  shelf's manifest asks for `audio`). Two 880 Hz beeps a second, rising
  from 15% to full over 30 s; the shelf sounds its person's sounding
  card whether the seat is locked or not, and stops when Praeco stops it
  (Stop, Snooze, the turn passing, or missed after 10 min).
- The lock screen's alarm (built, `vestibulum`): in lock mode it listens
  on the alarm socket (its manifest's `alarms` mounts it), shows
  "Alarm HH:MM" (never the label) with Stop and Snooze above the unlock
  form. praecod knows it by the registry (`_login`, `org.atrium.vestibulum`)
  and takes its answers without a press, only for an owner whose seat
  is locked: frescod gives the lock screen alone input then.
- Next: K4 (`clock` command, bundle script); a VM run of the whole path
  (whether praecod can read the person's policy and the bundle; the
  shelf's audio grant; the lock screen's `alarms` mount).
- Review K3r2 (taken in): M1 a mute no longer silences an alarm: the
  new Choragus/Lyra role `Alarm` (lyra-protocol `Role::Alarm`,
  `ALARM_APP`, `ALARM_FLOOR` 0.5): only `org.atrium.forum-shelf` may open
  one; it ignores the per-app level and mute and plays at least at the
  floor with the master muted (a Hardware output is lifted to the floor
  while one rings); test `an_alarm_plays_through_mute_and_app_levels`.
  The card can't say "sound is muted" yet: the shelf has no way to read
  the master without `audio-control`. L1 the shelf reports a stream it
  can't open (`ALARM_UNHEARD`, shelf only); Praeco tells the poster
  `Answer::Unheard` once and Clock posts an urgent notice; the alarm
  rings on. (1) kept, with the test that the lock screen gets `NO_PRESS`
  for an unlocked owner; (2) the lock screen now asks for the restricted
  `alarm-surface` (system only), which mounts the same socket; praecod
  still knows it by the registry. Found on the way: `alarms` was in
  `system_only` without being exempted, so it was restricted and cost
  Clock its console; now it is a person's grant like `status-item`
  (test `alarms_are_a_person_s_grant_and_the_lock_screen_s_surface_is_restricted`).

## 15. K4 (built)

- `clock` (`src/cli.rs`, `src/bin/clock.rs`): `alarms`, `alarm add HH:MM
  [--days D] [--label TEXT]`, `alarm on|off|delete ID`, `timer LENGTH
  [NAME…]`, `timers`, `world [ZONE…]`, `time ZONE`; each edit is one
  locked change of `clock.toml`. 3 host tests in `tests/cli.rs`,
  including a timer asked for by the command, started by a running
  Clock from when it was asked, listed, and rung.
- `scripts/clock-bundle.sh` installs Clock with `bin/clock`, with no
  system grant (the person grants `alarms` on the install sheet).
- Not yet run in a VM: the whole path (praecod reading the person's
  policy and the bundle, the shelf's `audio` and `Alarm` stream, the lock
  screen's `alarm-surface` mount, `clock` in the console).


### 15.1 K4 review (2026-12-22, `docs/reviews/2026-12-22-clock-design-review.md`)

No High or Medium. The three Lows, taken in:

- **K4-L1.** portcullis-toml now has one `PERSON_GRANTABLE` list, which
  both `restricted()` and `part_of_system()` read, and each entry says
  whether it keeps the console (`Console::Kept`: status-item,
  screen-capture, alarms) or costs it (`Console::Lost`: net-fetch,
  protected-media). A test checks that every system-only name is either
  restricted or listed there once, and that the console follows the list.
- **K4-L2.** Choragus tells an alarm stream's app `AlarmFloored { stream,
  floored }` after `Opened` and on each change. It is appended last to
  `ToApp`, and only for `Role::Alarm` streams. `floored` is set when the
  master is muted or below `ALARM_FLOOR` on a Digital or Hardware output
  (never on a Fixed one). The shelf's card then says "Sound is muted: the
  alarm plays at half volume".
- **K4-L3.** A timer the `clock` command asked for that the running
  Clock can't start (16 timers, none finished) becomes
  `Effect::TimerRefused`. That is posted as a notice ("Timer Eggs didn't
  start"), so the person hears of it even when the window is closed.

## 16. The VM run (2026-12-23)

`scripts/vm-clock-alarm-check.sh` (after `vm-automount-check.sh`, on the
amd64 Vaahana guest) installs Clock signed, has alice grant it, runs
praecod, the shelf as alice's surface and a headless frescod, launches Clock
through portcullisd, and adds alarms with `clock` in Clock's jail. It passed
with 0 failed on 242bf8467: praecod takes the alarm from `org.atrium.clock`
for alice, the shelf draws the card, with no sound device the shelf answers
Unheard and Clock is told, Snooze and Stop pressed on the card reach Clock
as answers, and with `alarms` revoked praecod refuses and logs it. Idle with
its window open, Clock uses under 0.1 s of CPU in 10 s.

The runs found three faults, fixed: jaild refused the read-only mount of
the alarm socket (an app's listed capability socket may now be mounted
read-only); `Run::settle` marked the view dirty on every pass, so the
window loop never waited and spun at the 5% resident CPU cap; and the file
stamp was re-read after `tick`, so a `clock` edit that landed during a pass
was taken as seen without a read (the stamp taken before a read is kept only
when the read worked). The lock screen's card (§15) is not in this check.

The lock screen's card has its own run since (2026-12-23 run 3, on
fea7b7266): with alice's session locked, Vestibulum's `--lock` window (as
the login uid 50890, listed for `org.atrium.vestibulum`) listens for alarm
cards, praecod sends an alarm taken while locked there, the card shows
"Alarm" and the time with Stop and Snooze but no label, and Snooze pressed
on the lock screen reaches Clock (`snooze from Lock uid 50890: status 0`)
and clears the card; the label is in no lock-screen log. It passed with 0
failed. The run found that Clock's files were still owned by its earlier
uid after the app registry gave it a new one; portcullisd now moves an
overlay's data to the app's current uid at launch (homes.md §2, "A new
uid for an app").
