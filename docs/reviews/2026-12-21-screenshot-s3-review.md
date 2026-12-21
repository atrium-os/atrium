# Screenshot S3 review: the Screenshot app

Reviewed: `5771a96af` on `claude/project-thread-afs7tj` (new crate
`atrium-screenshot/`, screenshot.md §4 and §10 "S3"). Earlier reviews:
[S0](2026-12-21-screenshot-s0-review.md), [S1](2026-12-21-screenshot-s1-review.md),
[S2](2026-12-21-screenshot-s2-review.md).

Tests: `cargo test` in atrium-screenshot passes (lib 6, window 4). No
frescod run yet.

No High. The app parses nothing from outside except a fixed type string
and a sealed buffer. It has no network and no files except the picker's
descriptor, and it copies only inside a press. The picker routing reuses
the Text Editor pattern (route() spends the request on the first
descriptor).

## Answers to the questions asked

1. **Seals.** WRITE, GROW and SHRINK, plus `len == 4wh`, is enough.
   F_SEAL_SEAL isn't needed: seals can only be added, and any further seal
   only narrows what the file can do. There is no mapping race. FreeBSD
   (like Linux) refuses `F_SEAL_WRITE` with `EBUSY` while a writable
   shared mapping exists, so once the seal is there, no one can write
   through an old mapping. GROW and SHRINK keep the fstat length stable,
   and `read_at` reads by offset, which is what Image's H2 needed.
   `F_GET_SEALS` fails on anything that isn't shm/memfd, so a plain file
   is refused. Nothing more is needed.
2. **parse_type.** Taking only the exact form is right. The digit and
   length checks and the `MAX_PIXELS` bound match `pictures::mime`. The
   order is fixed and nothing trails.
3. **Copy.** Running it only in the press or key handler is correct.
   Pergola's `NoGesture` is the backstop, and `MAX_COPY` bounds it.
4. **Save.** This is the same accepted caveat as Text Editor M1. A torn
   PNG on a crash is only a bad copy of a picture still held in memory,
   which makes it less serious than a text document. It's fine until the
   atomic-replace primitive exists.
5. **Memory.** See M1.
6. **Manifest.** See L1.

## Medium

**S3-M1. The PNGs are outside the memory budget.** `Shots` limits raw
pixels to 2^26 (256 MiB) across up to 4 pictures, but each `Shot` also
keeps its PNG. The PNG of busy screen content (photos, video stills,
noise) can be close to the raw size, so the worst case for four
pictures is about 256 MiB raw plus about 256 MiB PNG. On top of that,
while a new 128 MiB picture arrives, its raw buffer and PNG are in
flight before `push` evicts the oldest, and there are 16 MiB of preview
tiles and the Pergola upload copies. That goes past `memory = "640M"`.
A Rust allocation failure aborts, and the person loses every picture,
which are held only in memory. Fix: count PNG bytes in the budget (evict
by raw + PNG), evict before reading a new picture rather than after, or
encode the PNG lazily (on Save or Copy) and drop it once used. Add a
test that pushes four maximum-size pictures with incompressible content
and checks that the accounted total stays under a stated limit.

## Low

**S3-L1. `screen-capture = true` also mounts the ask socket.** The grant
is what puts `forum-capture/` into the jail, so Screenshot can ask for
pictures as an app, even though it only needs to receive them. The
overlay still gates any such ask, so this is harmless, but it's more
than the app needs. Better: `pictures::route` accepts the
`org.atrium.screenshot` id for the person's own pictures without
`declares()` (it is a system app id from the base image, as
`FORUM_WM` is), and the manifest drops `screen-capture`. Otherwise,
state the reason in the manifest comment, as you already do.

**S3-L2. The opener queue holds one picture while it encodes.** The
`sync_channel(1)` and the PNG encode on the opener thread mean that two
Print Screens in quick succession wait on each other, and portcullisd's
hub queues the next delivery. That's fine. The bound comes from
frescod's 4/s gate and M1's budget. Just note that a picture refused for
size (`Refused::Size`) is dropped without telling the person which
picture it was.
