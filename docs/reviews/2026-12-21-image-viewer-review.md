# Review: Image, the picture viewer (2026-12-21)

Adversarial review of commit `2f66259d6` (branch `claude/project-thread-afs7tj`):
`atrium-image/`, `docs/spec/image-viewer.md`, and the picture defaults in
`portcullis/portcullis-policy/src/opens.rs`. Checked against AGENTS.md's
"Review checklist for new code", least privilege, hostile input, the
at-rest rule, CLI parity and licensing.

What was run: `cargo test` in `atrium-image/` (11 + 4 pass) and
`portcullis/portcullis-policy/` (41 pass); `licence-audit.py atrium-image`
(0 failing); three throwaway probes (not committed), described with each
finding.

## Verdict

The shape is right: the window never parses a picture, every descriptor
goes to `org.atrium.image-decode`, the manifest is minimal (`network =
"none"`, `decoders = ["image"]`, no workers, no files, no embeds), nothing
is stored, no accent CTA, no `unsafe`, no new third-party crates. But two
High findings mean the app as committed cannot show an ordinary phone
photo on frescod, and cannot show a picture a second time. Neither is
caught by the host tests because those never reach frescod or decode a
descriptor twice. Both should be fixed before the defaults change ships,
since the change sends every PNG/JPEG on the system to this app.

## High

### H1. A photo larger than 16 MiB of RGBA kills the window's frescod connection

`DECODE_SIDE = 4096`, so a 12 MP JPEG comes back as about 4000 × 3000 RGBA
(48 MiB). Pergola draws `Node::Image` by `upload_blob` of the whole RGBA
(`pergola/src/surface.rs`, the `Node::Image` arm), and frescod's reader is
an `aqueduct::Connection`, which refuses an `UPLOAD_BEGIN` whose
`total_size` exceeds `MAX_PAYLOAD` (16 MiB) as a protocol violation and
drops the connection. The app then hits `die("frescod: …")` and exits.

Reproduced: a probe on an `aqueduct::Connection` pair uploading a
4096 × 3072 RGBA blob gets `receiver: upload total_size exceeds
MAX_PAYLOAD`, `sender: Broken pipe`. Anything above about 2048 × 2048
fails, which is most photos.

A second limit sits behind it: Pergola never releases an image's texture
slot (`Surface::images` only grows; nothing calls `slot_clear`), and each
`Image::new` gets a new id and slot. frescod's per-client texture budget
is 96 MiB (`fresco_protocol::budget::MAX_TEXTURE_BYTES`), so even pictures
under 16 MiB run out after a handful and are refused (`BudgetRefused`) and
stay blank.

Fix, suggested: decode for the screen, not for the file. In Fit, ask the
decoder for the viewport's pixel size (≤ 16 MiB); at Actual Size and above,
decode tiles on demand as Atrium PDF does (spec §7 already lists this).
Separately, Pergola should `slot_clear` image slots no node uses after a
frame (or offer a way to replace an image in place); that is a Pergola
change that helps every app, and needs its own test. Add a gate step to
§6: open a 12 MP JPEG and then six more pictures on frescod.

### H2. A picture shown a second time fails: the descriptor's offset is at its end

`Run::settle` sends `e.file.try_clone()` to the decoder. A `try_clone`
(dup) shares the file offset, and the decoder reads from the current
offset (`atrium-image-decode` `decode`: `file.take(…).read_to_end`). After
the first decode the shared offset is at EOF, so the next decode of the
same entry reads nothing. That happens every time a picture leaves the
three-picture cache and the person goes back to it, so with four or more
pictures open, going back shows "can't be shown: … not a raster image
this decodes (empty)". The CLI path avoided this by opening a fresh
descriptor (its comment says why); the window path did not.

Reproduced: a probe decoding one `File` twice through
`atrium_assets::Decoder` with the real decoder as a local child gets
`decode 1: 8x4`, `decode 2: ERROR … (empty)`.

Fix: `seek(SeekFrom::Start(0))` on the clone before sending (portcullisd
grants `CAP_SEEK` on view descriptors, `portcullisd/src/opens.rs`
`narrow`), or better, have `atrium-image-decode` read with `pread` from
offset 0 so no caller can hit this. Add a test that decodes one
descriptor twice.

## Medium

### M1. Decoder answers are matched by list index and file name, which shift and repeat

`Viewer::decoded(i, name, …)` accepts an answer if entry `i` has the same
`name` and is `Decoding`. With the list full (64), each `open` drops the
front and shifts every index, so answers in flight no longer match their
entries, and those entries stay `Decoding` forever (`want()` only picks
`Waiting`): the person sees "Opening…" that never ends. Reproduced with a
model probe: after `want()` on a full list and one more `open`, entries
`p62` and `p63` stay `Decoding` and are never asked again. The opposite
case also exists: two files with the same name (`IMG_0001.JPG` from two
cameras) can take each other's pixels after a shift.

Fix: give each entry a unique, never-reused id (a counter) and send it in
the `Job`; match answers by id, not index and name. When an entry is
dropped, its answer is just ignored.

### M2. Memory peak sits close to the 512 MiB limit

At the 4096 box: three cached pictures (192 MiB), plus the incoming answer
(64), plus `p.turned(0)` in `decoded`, which clones the whole buffer even
for no turn (64), plus `Image::new(p.rgba().to_vec())` for the shown one
(64), plus Aqueduct's client cache copy of the uploaded blob
(`cache_insert(h, bytes.to_vec())`, up to its cap), plus the jail's own
window. That is about 450 MiB before anything else, so a memory-limit kill
is plausible. Fixing H1 by decoding at screen size removes most of it;
also make `turned` take `self` (no copy for 0 quarters) and build the
`Image` from the decoded buffer instead of copying it.

### M3. The spec's "not yet checked" is the part that fails

Spec §6 says it has not run on frescod. H1 would have been found by
opening one photo. The defaults change in `opens.rs` should land with, or
after, the VM run, not before: until then the Navigator fallback shows
pictures and Image does not.

## Low

- **L1. The decoder's words are shown unbounded.** `State::Failed(why)`
  displays the decoder's error text. The decoder runs hostile input, so a
  compromised decoder controls this string, up to the session's 64 MiB
  answer limit. Cap it (say 200 characters), strip control characters,
  and prefix it so it can't pose as the app's own UI text.
- **L2. Every refusal restarts the decoder jail.** `decode_one` drops the
  session on any `Error::Decoder(_)`, which includes the worker's own
  refusal (`WorkerError::Worker`), so the comment "a refused picture
  leaves it be" is wrong. Keep the session for `Worker(_)`; drop it for
  `Crashed`, `Timeout`, `Io`, `Message`.
- **L3. Stale decode jobs are not cancelled.** Holding Right through a
  long list queues a job per stop on an unbounded channel; each may take
  up to the 20 s timeout, and the one the person stops on waits behind
  them. Skip a job whose entry is no longer near the shown one when the
  decoder thread takes it (an `AtomicUsize` of the current id is enough).
- **L4. "(reduced)" is a guess.** The status says reduced whenever a side
  is exactly 4096, so a picture that is 4096 wide by nature is labelled
  reduced, and one reduced to 4095 by rounding is not. Have the decoder
  say the natural size (it computes it in `box_for`).
- **L5. Turning runs on the window thread.** `Pixels::turned` walks every
  pixel with bounds-checked slices; at 4096 × 4096 that is 16 M steps on
  the UI thread. Fine after H1's fix (screen-sized pictures); otherwise
  move it to the decoder thread or let Fresco turn it (`ImageXf`).

## Checked and fine

- Manifest: least privilege; `[[opens]] mode = "view"` gets a read-only
  descriptor narrowed to `CAP_READ | CAP_SEEK | CAP_FSTAT`.
- Hostile input: the app parses no picture bytes; `Pixels::new` re-checks
  the decoder's answer with checked multiplication; `sniff` is only used
  for CLI files and only picks words for the status bar.
- At rest: nothing written (turns are per window); no persona data.
- CLI parity: `atrium-image --info FILE…` covers what the window reports;
  the window's actions are view-only, so no further CLI is needed.
- Look: `AppMark`, `HeaderBar`, `CapsuleTabs`, `ZoomStatusBar`,
  `CommandPalette`; Phosphor icons; no accent fill.
- Licensing: no new third-party crates; audit passes.
- `opens.rs`: the fallback is pictures-only and covered by a test; other
  picture types (TIFF, HEIC, AVIF, BMP) stay with the Navigator.

## Recheck of the fixes (31f6cd27b, 2026-12-21)

Run: `cargo test` in `atrium-image/` (15 + 7), `atrium-image-decode/` (6 +
1), `sdk/atrium-assets/` (4), `pergola` lib (281, including the new
`images_no_node_draws_are_released`); the H2 probe again (now `decode 1:
8x4`, `decode 2: 8x4`).

| Finding | State |
|---|---|
| H1 | Fixed in code. Pictures are decoded for the screen (at most 8 Mpx, 32 MiB), drawn as 1024 px tiles (4 MiB uploads, under `MAX_PAYLOAD`), and Pergola now `slot_clear`s image slots no node draws at frame end, so one picture plus the previous one stays under the 96 MiB budget. Still owed: the frescod run (M3). |
| H2 | Fixed: the decoder reads with `read_at` from 0, plus a seek in the app; `the_same_descriptor_decodes_twice` fails on the old code. |
| M1 | Fixed: answers keyed by a never-reused entry id; a dropped entry's answer is ignored. |
| M2 | Fixed: no copy on `turned(0)`, screen-sized decodes, at most 3 held. |
| M3 | Open: the VM run; the `opens.rs` default is held off main until it passes. |
| L1 to L4 | Fixed (200-character cleaned words; refusal keeps the session; stale jobs skipped through the shared near set; natural size from the decoder). |
| L5 | Accepted as is: the turn is bounded by the 8 Mpx cap. |

New from the recheck:

- **M4. `Picture` version 2 is a lockstep change of a shared system
  worker.** `atrium-message` refuses any other version (`from_frame`), and
  `org.atrium.image-decode` is one decoder for every app. Once the new
  decoder is installed, anything built against the old SDK (Artifex's
  `atrium-assets` use, third-party bundles made with an earlier SDK) gets
  `version 2, expected 1` for every picture and icon; a new app against an
  old decoder fails the other way. Fix: keep answering v1 to a v1
  request, with the natural size only in a new request/answer pair (say
  `DecodeSized` → `PictureSized`), or say in the SDK notes that this is a
  breaking SDK change and rebuild and redeploy every user with the
  decoder in one push. The first keeps the SDK promise; recommended.
- **L6. Seams between tiles.** Tiles are placed at fractional points
  (`fx * pl.w`) and each is sampled on its own, so at most fit scales a
  faint line or one-pixel gap may show along tile edges. Look for it in
  the VM screenshot at Fit and at 1.25×; if it shows, snap tile rects to
  device pixels or overlap by one pixel.
- **L7. Other apps can still send an image over 16 MiB.** The H1 limit is
  Pergola's, not Image's: any `Node::Image` above 16 MiB still drops the
  window's connection. Have Pergola refuse (or tile) such an image with an
  error instead of sending an upload frescod treats as a protocol
  violation.

## Second recheck (b48f452d7, 2026-12-21)

Run: `atrium-image-decode` (7 + 1), `sdk/atrium-assets` (6),
`atrium-image` (15 + 7), aqueduct `a_blob_over_max_payload_is_refused_unsent`,
`pergola` lib (282): all pass.

- M4 fixed: `Decode`/`Picture` are v1 and unchanged from main; the natural
  size travels in a new `DecodeSized`/`PictureSized` pair (frame version
  2), the decoder answers each call in its own version
  (`each_call_is_answered_in_its_own_version`), and `decode_sized` falls
  back to `Decode` on an older decoder. Old-SDK callers are unaffected.
- L7 fixed: Aqueduct refuses a blob over `MAX_PAYLOAD` before sending
  anything, and Pergola skips such an image with a log line instead of
  losing the connection.
- Nits, no action needed beyond a touch-up: the decoder's module comment
  has a sentence starting in lower case ("the picture is the file"), and
  `MAX_NATURAL_SIDE`'s comment still says "a [`Picture`] reports" (it is
  `PictureSized` now).

Open: M3 (the frescod VM run, with L6 checked in its screenshots). The
`opens.rs` default stays off main until it passes. Nothing else is open.
