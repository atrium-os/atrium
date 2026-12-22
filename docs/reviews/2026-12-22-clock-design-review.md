# Clock design review

Reviewed: docs/spec/clock.md at `10a3f0b30` on `claude/project-thread-afs7tj`
(proposal, before K1). Earlier everyday-app reviews: Notes
([2026-12-22-notes-design-review.md](2026-12-22-notes-design-review.md)),
Passwords, Monitor, Screenshot.

The shape is right. The background work reuses background-apps §3 rather
than adding something new, there is no audio grant (the sound is
Praeco's), the file is in the persona overlay, alarms more than 5 min
late never ring, and the stopwatch runs on monotonic time.

No High.

## Medium

**CK-M1. A system grant and a console don't go together.** §5 gates
`POST_ALARM` on `installed_by_system`, and §7 puts `clock` in Clock's own
console. But `launch::no_console` refuses a console to *every*
system-granted app ("part of the system: it has no console"), so as
written the CLI can't exist. Choose one:
- **(a) Gate POST_ALARM on a capability, not on being Clock.** Add
  `alarms = true` to the manifest as a person-grantable capability
  (like `screen-capture` and `status-item`, not in `part_of_system`).
  The person allows it, and Praeco bounds it per app (below). Clock is
  then an ordinary system app with a console and its `clock` command,
  and a third-party alarm app could use the same grant. I recommend this.
- (b) Keep the system grant and give the CLI another route, such as the
  WorkspaceAsk relay. That is more surface for a small gain.

**CK-M2. Bound POST_ALARM by what it is, not by who sends it.** Whichever
gate you pick, Praeco should enforce the alarm's shape:
- `due` must be within about ±2 minutes of Praeco's own clock when it
  arrives. A post that isn't due now is refused, so it can't be used as
  "ring now, again and again".
- Each alarm carries an id. At most one ring per (app, id, due), and at
  most N alarm rings an hour per app (say 12). After a Stop, the same id
  can't ring again before its next due.
- At most 16 + 64 pending, with one sounding at a time (later ones
  queue, and a card shows the count).
- Quiet-hours bypass only for posts that pass all of these.
Add praeco host tests for each refusal.

**CK-M3. The locked-seat card must belong to the lock screen.** "Forum's
shelf card above other windows" on a locked seat means something drawn
above the lock screen, which is the one surface nothing should cover.
On a locked seat, have Vestibulum or Ostiarius draw the alarm itself,
from Praeco's (time, Stop, Snooze), as part of the lock surface. Stop and
Snooze then go from the lock screen to Praeco, with no Forum surface over
the lock. The label stays hidden, as proposed. Pointer and keys go only
to those two buttons, and a test checks that the lock screen's input
can't reach anything else through the card.

## Low

- **CK-L1. Wake at least once a minute.** "Recompute on each
  EVFILT_TIMER wake" still means sleeping for a computed length until
  the next wake. A relative kqueue timer set for "in 9 h" fires late if
  the wall clock jumps forward, and across suspend it depends on which
  clock the timer counts. Cap every wait at 60 s and recompute from
  `CLOCK_REALTIME` each time (or use `NOTE_ABSTIME` where FreeBSD
  supports it for realtime). Then a clock change, NTP step, zone change
  or resume is caught within a minute, even if Curia's notice is
  missed. Add a test with a fake clock that jumps forward 2 h in the
  middle of a wait.
- **CK-L2. State how the stopwatch treats suspend.** On FreeBSD,
  `CLOCK_MONOTONIC` and `CLOCK_UPTIME` treat suspend differently. Pick
  one, and say in §4 whether the stopwatch counts time asleep. People
  expect it to.
- **CK-L3. Hold the lock per edit.** Notes holds its flock for life, so
  its CLI only reads while the window is open. For Clock, where the app
  is resident all the time, that would make `clock alarm add` never
  work. Take the lock for each read-modify-write (`flock`, re-read, write
  atomically, unlock), in both the app and the CLI, and have the app
  reload on a change seen through the kqueue `EVFILT_VNODE` on the
  directory.
- **CK-L4. Another seat, or the seat not in front.** If the persona's
  session isn't the active seat when an alarm is due, nothing rings.
  Post the missed alarm when the seat becomes active, and say so in §5.

## §8 questions

Q1: run in the background with the bar item, as you recommend, since it
reuses §3. Q2: a Praeco alarm post, but gated by a capability and by
shape (M1, M2) rather than by "is Clock". Q3: Stop and Snooze without
unlocking, as you recommend, drawn by the lock screen (M3).
