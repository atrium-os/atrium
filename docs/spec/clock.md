# Clock (`atrium-clock`, `org.atrium.clock`)

> **Status.** Accepted 2026-12-22 (§8: background with a bar item, the
> loud alarm card, Stop/Snooze on a locked seat); design review taken in
> (§11). K1 the model built (§12).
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
- **The sound** is Praeco's own, from the base system's sounds, played
  through Lyra at the alarm volume, rising over 30 s, for at most 10
  minutes, then the card stays silent as missed. Praeco's "one sound a
  minute per app" limit doesn't apply to alarms (one alarm rings once,
  at most 16 timers are bounded by Clock).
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
keep the command read-only forever; Clock watches the file with
`EVFILT_VNODE` and reloads; the console can't
make Praeco ring anything the app couldn't.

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

