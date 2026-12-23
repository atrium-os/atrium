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

## K1 model review (`b6aec28b5`, atrium-clock/src/model.rs)

Design changes taken in at b6aec28b5: the `alarms` capability, shape
bounds, the lock surface, the 60 s cap, a per-edit flock and missed on
seat-active. That's fine. The 6 host tests pass. I probed `check()`
with throwaway tests (not committed) and found the three cases below.

**K1-M1. Snoozing a once alarm never rings again.** The first ring of a
once alarm sets `on = false`. `snooze()` sets `snoozed_until` but leaves
`on` false, and `next_after` returns `None` when `!on`. Probe: a once
alarm at 06:30 rang, was snoozed at 06:31, and `next()` gave `None`;
`check(06:41)` gave `[]`. The person pressed Snooze, so an alarm that
stays silent is the worst outcome. Fix: check `snoozed_until` before
`on` in `next_after` (or keep a once alarm on until Stop). Add a test.

**K1-M2. A once alarm has no date, so it rings days late.** "Once" means
the next hh:mm after the window start, and the window start is at most a
day back. A once alarm made Monday for Tuesday 06:30, with Clock away
until Thursday 06:31, *rings* on Thursday (probe: `Ring` at 06-04
05:30Z). Fix: keep the once alarm's due instant (or local date) when it
is made or turned on, and match only that. If that date is more than a
day back, mark it missed and turn it off.

**K1-L1. Only the first due in the window is looked at.** `check()`
takes one `next_after(since)` per alarm. If the window holds two dues of
a daily alarm, the older one is reported (missed), and today's one is
lost: the next check starts at `now`. With the 1-day lookback this needs
a short local day. Probe: Europe/London, `seen_until` 2026-03-28 05:00,
`check(03-29 06:31 BST)` gave `Missed(03-28)`, and today's 06:30 (one
minute ago) never rang. Fix: walk to the *latest* due ≤ now, report the
earlier ones as one missed, and set `rang_on` from the latest.

**Snooze and `rang_on` together** are otherwise sound. A snoozed ring
doesn't touch `rang_on` (already that day), `snoozed_until` is cleared
on the snoozed ring, and `set_on` clears both. Snooze is an absolute UTC
instant, so a clock set back an hour delays it by that hour. That's
acceptable, but say so.

**For K2/K3 (not in K1):** write `rang_on`/`seen_until` to disk
(atomically, under the per-edit lock) *before* posting the ring.
Otherwise a crash after the post rings the alarm again within 5 min, and
a CLI write from before the ring brings back the old `rang_on`.

## K1 recheck and K2 (`8c5514287`)

K1-M1, M2 and L1 are fixed: the snooze is checked before `on`,
`once_at` is set by `arm`, and `check` walks every due in the window.
All suites pass (1+3+8+5). The flock is per edit, with `O_NOFOLLOW`, a
0600 `create_new` temp file named by getrandom, and fsync of the file
and the directory. That's fine.

**K2-M1. A failed write drops the ring.** `tick` sets
`self.looked = Some(now)` before the edit. If `folder.edit` then fails
(full disk, lock busy over 2 s, a bad file), `edit` returns `None`, no
effect is posted, and the next tick's window starts at `looked`, so the
alarm is never rung. Of the ways to fail, a full disk is the likeliest.
Saving `rang_on` first was meant to stop *double* rings, but losing a
ring is worse. Fix: on an edit error, run `check` on the in-memory book
and post the rings anyway, with the status bar saying the file couldn't
be saved. Set `looked` only after that. Add a test with a folder whose
write fails.

**K2-M2. `arm` reopens time that has already gone, so a restart rings
again.** `arm` (edit, on/off, add) clears `rang_on`, while the file's
`seen_until` moves only on rings. In-process, `looked` hides this. After
a restart (crash with `restart = on-failure`, or the next sign-in), the
window starts at the file's last ring, so everything armed since then
whose time has passed comes back. Probe with the model alone: a daily
06:30 rings, its label is edited at 06:32 (`arm`), then
`check(06:33)` from the file's seen_until gives **Ring 06:30 again**.
Restarting later than 5 min gives a false "Missed". Fix: have `arm` set
a per-alarm `armed_at = now`, and have `next_after` skip dues at or
before it. Don't fix it by stamping `seen_until` on CLI edits, which
could jump over a due the app hasn't looked at yet. Add a test:
ring, arm, check from the old seen_until, expect nothing.

**K2-L1.** Moving a bad file aside replaces an earlier
`clock.toml.bad`. Use a fresh name (`clock.toml.bad.<n>`, at most a few).

**K2-L2.** Reload is a stat poll on wake, up to 60 s. A CLI alarm for
"in 30 s" still rings within LATE, but it can be a minute late. That's
acceptable until EVFILT_VNODE; note it in §12.

## K2 recheck and K3 rules (`1c2ed4bce`, praeco/src/alarms.rs)

K2-M1, M2 and L1 are fixed, each with a mutant-failing test. All praeco
suites pass (14+1+4+3+19).

**K3-M1. Praeco's window is narrower than Clock's.** Clock rings a due
up to `LATE` (5 min) late. Praeco refuses anything more than `NEAR`
(2 min) from its clock. After a resume or a restart, an alarm 2–5 min
late is a `Ring` to Clock and `NotNow` to Praeco, so it is silent. Make
`NEAR` at least `LATE` (one shared constant), and have Clock treat any
refusal as missed: a visible post, never nothing.

**K3-M2. Snoozes use up the hourly cap.** Each snooze comes back as a
new post that counts toward `PER_HOUR = 6`. Take a person with three
alarms ten minutes apart who presses 5-min snooze a few times. The 7th
ring in the hour is `TooOften`: the person asked to be woken, and they
aren't. Let Praeco own the snooze. On Snooze it re-queues the same
`Pending` at `now + secs`, and that doesn't count as a new admit (bound
it to, say, 12 snoozes per alarm). Then `PER_HOUR` only limits fresh
alarms, and 6 there is fine.

**K3-M3. One poster can hold the alarm queue.** One alarm sounds at a
time, for all posters, each for up to `RING_FOR` (10 min). An app with
`alarms` can post 6 an hour, and 6 × 10 min fills the hour, so
another poster's alarm (Clock's, or another persona's) waits behind
them and is late or missed. Serve the queue in turns by poster. When an
alarm from another poster is waiting, the sounding one gives way after
about 60 s and stays as a silent card. Each waiting alarm gets its own
card, which the person can Stop, so one nuisance can't hide the alarm
behind it. Add a test: poster A has 4 pending, B posts, and B sounds
within 60 s.

**K3-L1.** The `(poster, id, due)` key doesn't make "one ring each" true,
because the poster chooses both id and due (any ms within the window).
The real limits are `PER_HOUR` and `PENDING`. Say that in the module
doc, so nobody relies on `Again` as a limit.

**K3-L2.** For the wiring: `Poster` must come from the launch registry
and the peer's credentials, never from the post. `POST_MAX` is checked
before decoding, and an answer goes only to the connection that posted
(same owner, app and persona) as the doc says. A test where another
connection of the same app tries to answer would be worth having.

## K3 recheck and the capability (`5615b6c8c`)

K3-M1, M2 and M3 are fixed. `NEAR` is one bound, now 5 min. Praeco owns
the snooze. Posters take turns, and `posters_take_turns` fails with the
keep-always mutant. The `alarms` capability is shown to the person
("Ring alarms, even in quiet hours"), isn't in `part_of_system`, mounts
only `praeco-alarm` read-only, and is in jaild's socket list.
`ATRIUM_RESIDENT` comes from `background_allowed` on the installed
manifest's hash, and an unreadable policy grants nothing. All suites
pass: praeco 14+1+6+3+19, portcullis-jail, -policy 53, -toml.

No new Medium. Lows:
- **K3r-L1. The 13th Snooze stops the alarm.** After `SNOOZES`, `act`
  treats Snooze as Stop, so someone half asleep who presses Snooze
  silences it for good. Once snoozes run out, remove Snooze from the
  card (or have it do nothing and keep the alarm sounding). Never make
  it Stop.
- **K3r-L2. Snoozed alarms count towards `PENDING`.** A snoozed
  `Pending` stays in the queue, so a person with several alarms
  snoozed at once can make Clock's next fresh alarm `Full`, which now
  shows only as missed. Count snoozed ones on their own (bounded by
  PENDING × SNOOZES, or 16), or leave them out of `PENDING`.
- **For the wiring:** now that Praeco owns the snooze, Clock must not
  snooze in its own model as well, or it rings twice. Clock's
  `Book::snooze` should be used only for the ordinary-post fallback.
  K3-L2 (Poster from the registry, POST_MAX before decode, answers only
  to the posting connection) still applies.

## K3 wiring (`52f0ff374`)

r-L1 and r-L2 are fixed. K3-L2 is covered: the Poster comes from the
registry, POST_MAX is checked before decode, answers go only to the
posting connection's channel, and the second-connection test passes.
Suites pass: praeco (incl. alarm_wire 5), forum-shelf, atrium-clock and
portcullis-jail.

**K3w-M1. Anyone who can reach the alarm socket can fill it, and the
Stop press then can't get in.** `ALARM_CONNECTIONS = 256` is shared by
all, there is no limit per uid, and nothing times out a connection that
never sends. One app holding `alarms` can open 256 idle connections.
After that, Clock's posts are refused, the shelf's `ALARM_LISTEN`
reconnect is refused (no cards), and `answer_alarm`, which opens a *new
connection for each press*, is refused, so a sounding alarm can't be
stopped. Fix:
- a cap per uid for posters (PENDING + SNOOZED + 2);
- a few slots kept for the shelf uids that posters can't use;
- a first-message timeout of about 5 s on poster connections;
- have the shelf send ALARM_ACT on its long-lived listen connection
  instead of opening a new connection for each press.
Test: one uid opens the cap, its next connection is refused, and the
shelf still connects.

**K3w-M2. An alarm from a persona not in front sounds with no card.**
`on_seat` checks only the owner. forum-shelf draws only "its own person
and persona". Once the Lyra sound is wired, Persona B's Clock alarm
will sound (and take its turns) while A is in front, with no card to
stop it. The locked seat has the same problem until the lock surface
draws alarms. Rule: Praeco sounds an alarm only when a surface that can
show it is up. Either the shelf draws another persona's alarm as "Alarm
06:30 · Work" with no label (crossing nothing but the persona's name,
which the bar already shows), or the desk holds it as missed. Do the
same for locked seats until the lock surface lands.

**(a) The socket at 0666 and the registry as the only gate.** Check the
grant as well: `poster()` should return `None` unless the registry
entry's app has `alarms` granted (the installed manifest hash plus the
policy, as `background_allowed` does). Then a person-run process that
somehow reaches the path (a console of an app holding alarms, a
future non-jail path) can't post on the strength of its uid alone. A
console of Clock gets the same bounds as the app either way.

**(b) 256 connections with a thread each** is fine once K3w-M1's
per-uid cap is in.

**(c) Timers as alarms** (id | 0x8000_0000, 1-min snooze) are fine. But
16 timers can exceed `PENDING`/`PER_HOUR`, and then a timer is refused,
which Clock shows only as *missed*. For a timer refused with
`RATE_LIMITED`, post an urgent ordinary notice ("Timer done"), not a
missed one (Low).

**K3w-L1.** `ALARM_CARDS` sends every owner's labels to every shelf uid,
and forum-shelf filters on its side. Filter by the seat's owner in
Praeco, so a label never leaves Praeco for a shelf that won't draw it.

## K3 rest: lock screen, sound (`a3987c4fc`)

K3w-M1, M2, (a), (c) and L1 are fixed. Slots cap at 22 per uid and 256
in all, with 8+8 kept for surfaces and a 5 s first-message timeout. The
crowd-out test is in. `poster()` requires `alarms_granted` on the
installed hash. Cards are filtered per seat owner, with no labels while
locked. Suites pass: praeco (alarm_wire 8), forum-shelf 13+6, vestibulum
4, portcullis-policy 54.

**K3r2-M1. Mute silences the alarm.** The shelf opens a
`Role::Notification` stream, so the alarm is under the master mute
(`master_in_mix` → "mute always silences") and the shelf's own app
volume or mute in Sound. Someone who muted the laptop last night, or
turned notification sounds down, sleeps through it. That's the one
thing §1 says Clock must not do. Add `Role::Alarm` to Choragus. It is
never per-app muted, and it plays at a floor (the "alarm volume" from
§5) even under the master mute, with the card saying "Sound is muted —
alarm playing anyway". Only Forum's shelf may open it (choose it by
peer uid in Choragus, as notification-shelf does). Test: muted master,
Alarm stream, non-zero mix.

**K3r2-L1. Nothing notices when the sound fails.** If the shelf can't
open the stream (Choragus down, no device), the alarm is a silent card,
and Praeco still treats it as sounding. Have the shelf report
`SOUND_FAILED` on its listen connection, and have Praeco then post the
alarm as an urgent ordinary notice (which has its own sound path) and
say so on the card.

**Your questions.**
1. *The lock screen answers without a press.* Yes. frescod gives input
   only to the lock surface while locked, the answer is bound to a token
   whose owner is locked *now*, and all it can do is Stop or Snooze. Add
   one test: the lock uid acting on an unlocked owner's token gets
   `NO_PRESS`.
2. *Mount through `alarms` or another capability?* Use another one.
   `alarms` reads to the person as "Ring alarms, even in quiet hours" and
   makes the holder a poster, while vestibulum is a surface. Add a
   restricted `alarm-surface` (system-only, like `notification-shelf`)
   that mounts the socket, and drop `alarms` from vestibulum's manifest.
   The `_login` + app-id check stays as the server side.
3. *The shelf, not Praeco, plays the sound?* Yes. praecod has no audio
   grant, and the shelf is already the trusted surface. Fix M1 and L1,
   and update clock.md §5's "Praeco's own sound" (it already says the
   shelf does in §14, but §5 still says Praeco).

## K3r2 recheck and K4 (`0a99da4d3`)

K3r2-M1 is fixed. `Role::Alarm` is appended last, so the wire numbers
are kept. choragusd refuses it to any registry app but forum-shelf.
`alarm_in_mix` skips the app level and mute and keeps the 0.5 floor,
and a Hardware output is lifted while an alarm stream is open.
`an_alarm_plays_through_mute_and_app_levels` passes. K3r2-L1 is fixed:
`Unheard` is sent once, it isn't terminal, and Clock posts an urgent
notice. `alarm-surface` is restricted and system-only, and vestibulum
uses it. Suites pass: atrium-clock (incl. cli 3), choragus lib 42,
praeco (alarm_wire 9), portcullis-toml 39, lyra-protocol 23. The choragus
gamemode/probe failures predate this change, as you said; I didn't chase
them.

No new Medium. Lows:
- **K4-L1. Two exemption lists to keep in step.** The `alarms` slip
  happened because `part_of_system` and `restricted` each keep their own
  hand-written list of exempt capabilities, and they already differ:
  `net-fetch` and `protected-media` are person-grantable but still make
  an app part of the system, with no console. That may be on purpose,
  but nothing says so. Use one `PERSON_GRANTABLE` list for both, and add
  a test that walks `system_only()` names and asserts each is in exactly
  one of {restricted, person-grantable}. For each person-grantable one,
  state on purpose whether it costs the console.
- **K4-L2. "Sound is muted" without `audio-control`.** choragusd knows
  when an Alarm stream plays at the floor because of mute. Put a flag on
  the stream-opened reply (`floored: bool`), so the shelf can show the
  line without reading the master.
- **K4-L3.** `take_asked` drops an ask that `Timers::start` refuses
  (more than 16 running) and only sets `said`, which nobody sees when
  there's no window. Leave it in `asked` until there is room, or post a
  notice. The `clock` command can't see the refusal either.

The CLI is fine: `asked` and `timers` are bounded and cleaned in
`bounded()`, an `at` in the future only gives the full length, and the
CLI never rings. clock-bundle.sh checks that both binaries and the
manifest landed.

## K4 Lows recheck (`1dc7c94dc`)

L1, L2 and L3 are fixed: one `PERSON_GRANTABLE` list with Console
Kept/Lost and its exhaustive test, `AlarmFloored` appended last and sent
only for Alarm streams, and `TimerRefused` posted. Suites pass
(atrium-clock, choragus lib 42, portcullis-toml 40, forum-shelf,
lyra-protocol). Nothing open on Clock except the VM run.

## Lock-screen alarm section of vm-clock-alarm-check.sh: d49edb30a — 2026-12-23 (running)

The snooze path is checked properly. praecod takes it from uid 50890 with status
0, Clock answers Snooze, and the band clears. Lows (CL-L1..3):
- **CL-L1: that the label is hidden while locked can be checked without pixels.**
  The alarm is named "Secret". Check that "Secret" appears 0 times in `vest.log`
  and in praecod's lines for uid 50890. Add a positive control: it does appear
  in Clock's or the shelf's own log for the same alarm. If Vestibulum logs too
  little for that to prove anything, log the card's fields at debug level and
  run with RUST_LOG=debug.
- **CL-L2: the band box must hold nothing that ticks.** Crop (380,40)-(900,130) is
  compared before and after, and "went" expects no difference at all. If the
  lock screen draws a clock or seconds there, a minute boundary makes "drew"
  pass on its own and "went" fail by chance. Either confirm that the region has no
  clock, or compare against a shot taken right before the alarm fires.
- **CL-L3: the scale.** `press 764 108` and the crop assume scale 1. Put them
  through the same `px()` and logged scale as the Monitor check.

### Taken in: 222070acf, aa17a1b49. Overlay rehome on a uid change: f2ed66673

On CL-L1: have Clock log its own label once, at debug level, when it sends the
alarm. That is the positive control the "0 in vest.log" check still lacks.

On rehome. Skipping hard links is right, and enough for regular files: with
`hardlink_check_uid=0`, a link is the only way another uid's data with
`nlink > 1` can sit under the app's name. `apps_root` keeps the overlay's
parents root's, so the person can't swap the top. Three findings:

- **RH-M1 (Medium): a walk that fails halfway never finishes.** The walk pops
  `dir` first and lchowns it first. If anything later fails (an EIO, or MOST),
  the next launch sees the root already owned by `app_uid` (`old == app_uid`) and
  never rehomes the rest. The app is then left with some files it can't read,
  permanently. Chown the root last: post-order, or one final lchown of `dir`
  after the walk succeeds. A failure then retries on the next launch. Add a test
  that stops the walk at `MOST` and checks the root keeps the old uid.
- **RH-M2 (Medium): the walk goes by path, so a live old-uid process can steer
  root.** Each entry is `symlink_metadata(path)`, then `lchown(path)`. lchown
  only declines to follow the last component. If a process still running as the
  old uid in that overlay (an instance still running, which you mention) swaps
  a directory on the path for a symlink between the stat and the lchown, root
  chowns whatever the new path names to the app. The `dev` check was done on the
  pre-swap stat, so it doesn't protect against this. Walk by descriptor instead:
  `openat(dirfd, name, O_DIRECTORY|O_NOFOLLOW)` for directories,
  `fstatat(dirfd, name, AT_SYMLINK_NOFOLLOW)` for each entry, and
  `fchownat(dirfd, name, uid, gid, AT_SYMLINK_NOFOLLOW)`, so no component is ever
  resolved again by name. Skipping when any instance of the app is running is
  also simple, and it closes the race outright.
- **RH-L1 (Low): MOST bounds pops, not the stack.** `read_dir` pushes a whole
  directory before the count is checked. Count pushes instead, or check
  `stack.len() + seen`.

### Recheck: fea7b7266 (descriptor walk, root last, stray_owner) and the album ro_pattern

RH-M1, RH-M2 and RH-L1 are closed. The walk is by descriptor with NOFOLLOW
everywhere, the root is chowned last, and MOST is counted as entries are read.

**`stray_owner` is an inference, and the argument for it has a gap (RH-M3,
Medium).** That the overlay is 0700 under root's parents shows the person and
other apps can't put a foreign uid there. It doesn't show that nothing else
does. Root-run code that writes into the overlay as a service's uid would also
leave a foreign uid. Examples would be a settings pane's data, a service's
per-persona folder put in the app's overlay under the at-rest rule, or a future
one of either. `stray_owner` would then pick that uid (the first one it
meets, in readdir order), and rehome would give that service's data to the app.
Repeated launches don't make it deterministic either: whichever stray it sees
first wins. Know the old uid instead of guessing it:
- Best: record it. Keep a root-owned 0600 marker at the overlay root holding
  the uid the overlay was last handed to, or have the registry keep the app's
  previous uid when it rebinds. Rehome then runs from exactly that uid.
- At least: before acting, refuse a stray that is outside `APP_UID_BASE..`,
  that has a passwd name starting with `_`, or that `registry.resolve(stray)`
  binds to any app other than this one. Log the refusal loudly.

**`/var/run/atrium/album/*/read` (Low, RO-L1).** `matches_glob` takes one plain
segment (not empty, `.` or `..`), so the pattern can't escape. But jaild can't
bind that `*` to the requesting jail's persona. Mounting only the instance's own
persona's read socket is left entirely to portcullisd. Make sure a portcullisd
host test asserts that a Work contacts-ui gets only `album/<work key>/read`,
and the C3b VM check could assert the same through `mount -p`.
