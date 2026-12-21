# Screenshot S1 review: frescod's capture op

Reviewed: `22fad2962` and `cf501771a` on `claude/project-thread-afs7tj`
(screenshot.md §3.1, §10 "S1"). S0 review:
[2026-12-21-screenshot-s0-review.md](2026-12-21-screenshot-s0-review.md).

Checks run: fresco-scene-server `capture` 9/9 and fresco-compute `alone`
2/2 pass. I did not run frescod on a VM; the headless check is still
owed.

R-L1 from the S0 recheck is fixed: an ask keeps its `Caller`, and the
cache key is dev, ino, size, mtime and ctime. The gate holds up: the op is
only on the WM socket, the uid must equal `activation::forum_uid()`, the
gate allows one at a time and 4 a second, the picture is a sealed memfd,
and `cut()` refuses Surface. The transparent-window test has a control.

## Medium

**S1-M1. A window's own picture includes other parties' slots and
hosted popups.** `capture::family` keeps every window that hangs from the
root through `popup.parent` or `slot.parent`, whoever owns it. A Limen
slot is another party's surface embedded in the app's window: the file
picker (the person's file names), a doc viewer, or Navigator's page
content. A hosted popup (`claim_popup`) is created by a different client
than its parent. Limen's contract is that the host never sees an embed's
pixels. With OwnWindow, an app can open a picker embed, ask, and receive
the picker's contents. The person does see them in the outlined region,
which is why this is Medium and not High. But "this app's window" is
what the overlay says, and the embed isn't the app's. None of these
surfaces sets `capture_excluded` today. Fix: in `family`, or in the keep
closure, keep only windows whose `owner` is the root's owner (or the
same registry instance or app, for an app's own document jails). Grey
other-owned slots and popups as HIDDEN, the way excluded ones are. Add a
test where a picker-owned slot inside the window comes out grey. For
Screen and Area, the person chose the region, so the current path is
fine there.

## Low

**S1-L1. The stack is labelled by zipping two lists.** `self.stack`
zips `f.windows.filter(map.contains_key)` with `surfaces.layers()`,
which filters with `map.get`. They line up today. But if either side
ever changes its filter (video layers, hidden windows), ids get attached
to the wrong surfaces, and `keep` would then pick another app's pixels.
Build `(id, Layer)` pairs in one place (have `layers()` return them),
and add a debug assert that the lengths match.

**S1-L2. forum-wm's connection blocks for up to 1 s.** A frame rarely
takes that long, and forum-wm is the only client, so this is acceptable.
But anything in the next frame that waits on forum-wm (a layout commit
or a reply it must read first) can't happen while the reader is parked.
At worst that turns every capture into a 1 s timeout. Either answer
`OP_WM_CAPTURE` asynchronously (a reply carrying the request id,
off the reader thread), or have forum-wm send it on a second WM
connection used only for captures. A note in §3.1 is enough if you keep
it.

**S1-L3. Memory per picture.** `MAX_PIXELS` 2^25 allows a 128 MiB
picture, plus a full-frame `read_pixels` buffer for Screen and Area, at
4 a second. Fine for one display. Bound it by the real output size (it
already clips) and drop the full-frame copy by reading only the region,
when the backend allows it.

**S1-L4. Popups outside the window's rect are cut off.** `region` uses
the root's rect, so a menu that hangs past the window edge is clipped in
the window's own picture. That fails safe. Either take the union of the
same-owner family's rects (after M1), or state the clipping in §3.1.

## Answers to the questions asked

- The 1 s block: see L2.
- The family walk: it misses nothing that should be kept, but it keeps
  too much (M1). Sheets that the app owns are popups or slots of the
  same owner and stay in. System sheets (Arca, credentials) are
  `capture_excluded` and come out grey.
- Timeout: `ask()` takes `PENDING` back after `recv_timeout`, and
  `serve` does a `try_send` to a receiver that may be dropped, so a late
  frame answers no one, and the gate is released after that. That is
  correct. One gap: a panic between `start` and `done` leaves the gate
  busy forever. That fails closed, but captures stop until frescod
  restarts. A drop guard on the gate would fix it.

## Verdict

Sound gate. Fix M1 before S2 shows the overlay for an app's ask. The
Lows can follow.

## Recheck of `1e138aa00`

All findings are fixed. fresco-scene-server `capture` passes 10/10.

- **M1:** `family_of` splits the family into `keep` (same connection, or
  the same nonzero uid) and `foreign`. Foreign windows are never composed,
  because `keep()` only names `family.keep` and its video layers. They are
  painted HIDDEN over their rects. An instance's document jail on another
  uid comes out grey, which fails safe. `a_picker_in_a_window_s_slot_is_not_the_window_s`
  covers both the slot and the unknown uid.
- **L1:** `layers()` builds the (id, Layer) pairs in one pass, and the
  partial-compose path uses it too. **L2:** S2 uses a dedicated WM
  connection. **L3:** `read_region` reads only the region. **L4:** the
  clip is stated in the doc comment. The panic case has a drop guard.

R-L2 (check the Caller again at Take) carries over to S2.
