# Screenshot S0 review: the screen-capture grant and forum-wm's capture socket

Reviewed: `1a27097d1` on `claude/project-thread-afs7tj` (screenshot.md §3.2, §7 S0).
Reviewer thread: everyday-apps adversarial review. Design review:
[2026-12-21-screenshot-monitor-passwords-design-review.md](2026-12-21-screenshot-monitor-passwords-design-review.md).

Checks run at `1a27097d1`: forum-wm `capture` 4/4, portcullis-jail 19+5+7,
portcullis-toml 38, portcullis-policy 41, forum-ctl 8. All pass.

## The deviation: a socket of its own instead of the forum-ctl peer gate

Accepted. SS-M3 asked that only forum-wm's uid could drive captures and
that apps go through a portcullis-peer gate. S0 instead gives apps their
own socket directory, `forum-capture/`, mounted read-only only into jails
that hold `screen-capture`, while forum-wm mounts it read-write. This is
the same reachability gate `forum-status/` uses. I checked that nothing
else mounts `/atrium/sockets` whole (`apply_client_socket` and
`apply_socket` mount one service directory each, and fabrica asserts its
jails get none). The 0666 socket mode is fine behind that mount. An
unjailed host process that reaches the socket is not in the launch
registry, so it is refused as Unknown. An unreadable registry also names
no one, so the check fails closed. Frames are bounded by
`forum_ctl::read_frame` (`MAX_FRAME` 1 MiB) and there is a 5 s timeout.

## Medium

**S0-M1. Asks and the answer are keyed by app id. They need to be keyed
by instance.** `Asks::begin` gets `registry.resolve(uid).1`, the app id,
and drops the uid and the persona. The spec delivers the picture with
`DeliverToApp { instance, memfd }`. If S2 builds on the app id, two
instances of one app in different personas (Personal and Work, or two
document jails) share one ask and one picture route. Then a picture the
person took for the Work instance can go to the Personal one, which is
the SM-H1 class of cross-persona leak. Other effects follow: Work's two
Cancels quiet Personal's asks, and one instance's open ask makes the
other Busy. Fix: carry the uid (or the registry instance) and the
persona from `serve_capture` through `Asks`, key `Asks` by instance, show
the persona on the overlay next to the app name (SS-M1), and deliver to
that instance only. Add a test that has two uids with the same app id in
different personas.

**S0-M2. Threads per connection have no bound.** `spawn_capture_server`
spawns a thread for every accepted connection before it reads anything
or checks the peer. Any jail with the grant can open thousands of
connections and send nothing. Each one holds a forum-wm thread (in the
window manager) for 5 s, and each request reads and parses the registry
from disk again. In S2 an accepted ask holds its connection for up to
`CAPTURE_ASK_SECS` (60 s). Fix: resolve the peer uid first and refuse
Unknown before you spawn. Cap concurrent capture connections, for
example 1 to 2 per uid and about 16 in total, and close the extras at
once. Load the registry once and reload it when it changes (or at most
once a second). `spawn_status_server` has the same unbounded spawn. That
problem predates this change and is worth the same cap while you are
there.

**S0-M3. `screen-capture` is in `system_only()`, so an app that holds it
loses its console.** `Capabilities::system_only()` decides which apps
have no console (homes.md decision H5: "Third-party apps always have
one"). A third-party chat or bug-report app that asks for screenshots
would silently lose its console. `status-item` already has this mismatch.
Fix: keep the person-grantable caps (`screen-capture`, and probably
`status-item`) out of the console decision, or split the two lists. Add a
test that a third-party manifest with `screen-capture` still gets a
console.

## Low

**S0-L1. For S2: only the person's input may reset Quiet.**
`Asks::opened` is to be hooked in S2. Reset only on focus that comes from
a real input event (a click or a key from a real device, as §3 counts
keys). Do not reset on the automatic focus a newly mapped window gets.
Otherwise an app can map a window and clear its own pause.

**S0-L2. A Cancel from a dropped connection.** The doc comment says a
connection that went away counts as a Cancel. That only hurts the asking
app, so it is fine. But a timeout (no answer in 60 s) should count as
neither Take nor Cancel, or an app can make itself Quiet and then show
"paused" in the bar. Say which in §3.2.

**S0-L3. A Denied message that names an app.** The refusal log line
names the app. That is fine for forum-wm's log. Keep the app-visible
`Denied` text free of other apps' names when S2 adds more refusals (for
example "another app's request is open").

## Verdict

S0 is sound for what it does today: every ask is refused, and the gate
is the mount. Fix M1 before S2 wires delivery, because the instance key
is what keeps the picture with the asker. M2 and M3 are small and can
land with S1.

## Recheck of `bde3a3dff`

forum-wm lib tests 98/98 and portcullis-toml 38/38 pass.

- **M1 fixed.** `capture::Caller` carries the uid, app id and persona.
  Asks are keyed by the instance uid, and
  `two_personas_of_one_app_are_separate` covers it.
- **M2 fixed.** The peer is named in the accept loop from
  `peers::RegistryCache`, unknown peers are refused before any thread
  starts, and `peers::Slots` caps capture at 1 per instance and 32 in
  total, and status items at 4 per app and 64 in total. The refusal is
  written in the accept loop with a 1 s write timeout. That frame is
  smaller than the socket buffer, so it doesn't stall the loop.
- **M3 fixed.** `part_of_system()` decides the console. Dev builds still
  use `system_only()`.
- **L1–L3** are stated in §3.2/§10. A timeout counts as a Cancel. That is
  a choice, and an acceptable one, because it only quiets the app that
  asked.

New, Low:

- **R-L1. Uid reuse.** `Asks` is keyed by the uid alone, and
  `RegistryCache` notices a change by (mtime, length). When an instance
  exits and its uid goes to another app, the old Quiet or open state
  carries over. A rewrite inside the timestamp's granularity that keeps
  the same length (a uid moved to an app id of equal length) would not be
  seen. Fix: key `Asks` by the whole `Caller` (or reset the entry when
  the app id or persona differs), and add the inode and ctime to the
  cache key.
- **R-L2. For S2: check the asker again at Take.** At delivery, require
  that the asking connection is still open, and that a fresh registry
  read still names the same `Caller`. Otherwise an instance that exits
  during the 60 s ask could see its uid handed to another app before
  `DeliverToApp` runs.

## S1 note: a picture of the app's own window must be composed alone

The apps thread asked whether a Surface picture may be taken from the
composited copy, which shows whatever lies under the window's
transparent areas. **No: that would be High.** An app can map a
full-screen, fully transparent window and ask with the default
`OwnWindow`. The overlay outlines "its window", the person presses Take
believing they are giving the app only its own window, and the app gets
the whole screen. Greying after the fact can't help, because the pixels
underneath are already blended in. For `OwnWindow`, frescod must render
that surface's subtree alone over an opaque background, with only that
app's popups or child surfaces included. Screen and Area pictures can
keep the copy-and-grey path, since there the person chose the region.
Add a test in which a transparent window over another app's content
captures as its own pixels over the opaque fill, not the other app's
pixels.
