# Image: Atrium's picture viewer

Status: built 2026-12-21 (I1, `atrium-image/`); review
[2026-12-21-image-viewer-review.md](../reviews/2026-12-21-image-viewer-review.md)
taken in (§9). First app of the everyday-apps
list (Shankar 2026-12-21: "what typical atrium apps are missing that other
OSes have? let's create a list and implement them the atrium way"; he chose
the image viewer first). The list itself is in §8.

Related: [opening-files.md](opening-files.md) (D5, the hand-over),
[app-composition.md](app-composition.md) C6 (the system image decoder),
[dev-tools.md](dev-tools.md) §3.5 (`atrium-assets`),
[atrium-visual-language.md](../design/atrium-visual-language.md) §17.

## 1. What it does

- Shows the pictures the person opens in Files: PNG, JPEG, GIF (first
  frame), WebP and SVG (strict profile), the types the system decoder reads.
- Zoom to fit (never enlarged past the picture's own size), actual size,
  zoom in and out in steps from 5 % to 800 %; pans with the wheel, the
  touchpad and Up/Down when the picture is larger than the window.
- Turn left and right, for this window only (nothing is written).
- Keeps the pictures opened in this window on a list and steps through
  them with Left/Right or the status bar's arrows.
- Says why a picture can't be shown, in the window, in the decoder's words.

## 2. How it is built the Atrium way

| Concern | Answer |
|---|---|
| Parsing untrusted bytes | Never in the app. Each descriptor goes to `org.atrium.image-decode` (`decoders = ["image"]`): a one-shot jail with no capability, as `_imagedec`, in capability mode. Only RGBA and the picture's own size come back, checked twice: by `atrium_assets::check` (fits the box, length = w × h × 4, natural size in range by `check_natural`) and again by `atrium_image::Pixels::new`. The decoder's words, shown when it refuses a picture, are cut to 200 characters with control characters removed, and follow "The decoder says:". |
| Files | Only the descriptors portcullisd hands over on the document channel (`[[opens]]`, `mode = "view"`, read-only, Capsicum-narrowed). No path, no folder, so there is no "next file in the folder"; the list is what the person opened. |
| Network | `network = "none"`. |
| Memory and frescod's limits | Decoded for the screen, not the file: the box is what the picture covers on screen at the zoom in effect, in device pixels, never more than it has, and never more than 8 Mpx (32 MiB). Fitted, a 12 MP photo on a 1024 × 654 window is decoded at 872 × 654. Zooming in asks for a sharper decode; zooming out keeps the sharper one. Drawn in tiles of at most 1024 × 1024 (4 MiB), under Aqueduct's 16 MiB upload limit. Pergola now releases the texture slot of any image no node draws at the end of the frame, so the window stays inside frescod's 96 MiB texture budget picture after picture. At most 3 decoded pictures (the shown one and its neighbours), 64 on the list. Manifest limit 512 MiB. |
| Look | `atrium-chrome`: `AppMark` (Phosphor `IMAGE`), `HeaderBar` with the file's name, Turn Left/Right quick actions and Fit / Actual Size capsule tabs, `ZoomStatusBar` with previous/next and "2 of 5 · 4032 × 3024 · JPEG image", `CommandPalette` (Ctrl+Shift+P). No accent button. |
| CLI | `atrium-image --info FILE…` prints each picture's own size and type, as the decoder reads it, and exits non-zero if one fails. `atrium-image FILE…` opens them in a workspace. |

Keys: Left/Right (and PgUp/PgDn) previous/next; Ctrl+= / Ctrl+- zoom;
Ctrl+0 actual size; Ctrl+9 fit; R turn right; Shift+R turn left.

## 3. Structure

- `src/lib.rs`: the model, no window or files: `Viewer` (list, current,
  zoom, which pictures to decode at which box, cache bound), `Pixels`
  (checked RGBA, quarter turns, tiles), `place` (fit and centring),
  `needed_box` (the screen's box), zoom steps, key mapping. Every entry has
  an id never reused in the window; decoder answers are matched by it.
- `src/ui.rs`: `ImageView` (the Pergola view) and `Run` (applies actions and
  decoder answers, sends decode jobs, rebuilds what is drawn).
- `src/bin/atrium-image.rs`: the window loop, the decoder thread (one
  `atrium_assets::Decoder` session, kept when the decoder refuses a
  picture and started again when the session breaks; it passes over a job
  for a picture no longer near the shown one) and the document-channel
  thread.
- Zoom is the app's own, with the `ScrollView` set to `fixed_zoom`: a
  photo fitted to a window is usually below Pergola's least zoom (0.25).
  Ctrl+wheel and pinch therefore don't zoom yet (§7).

## 4. Opening pictures by default

`portcullis-policy::opens::system_default` names `org.atrium.image` for
the five decoded types (SVG too, which was the Navigator's) (`opens::IMAGE_IS_DEFAULT`, true since the
open-from-Files check in §6 passed on 2026-12-23). When Image is
not installed, `resolve_open_app` falls back to the Navigator's document
worker, so a guest without Image behaves as before. Other picture types
(TIFF, HEIC, AVIF, BMP) stay with the Navigator. Scrinium's quick-look pane
still embeds the Navigator's `doc-viewer`; that is unchanged.

## 5. Tests (after the review)

- `cargo test` in `atrium-image/`: 15 model tests (turning, tiles cover the
  pixels and stay under 4 MiB, boxes follow the screen, first fitted then
  sharper when zoomed, a picture at its own size is never asked again,
  answers by id as the list shifts with same-named files, skipped jobs
  asked again, far pictures let go, decoder words cleaned and bounded, keys)
  and 7 headless window tests (`tests/window.rs`: the first decode is for
  the viewport; a 12 MP photo at actual size is drawn in tiles under 1024 a
  side within 8 Mpx; zoom and turn; keys; one picture refused; going back to
  a picture that left the cache decodes it again; a skipped job is sent
  again).
- `atrium-image-decode`: the same descriptor decodes twice (it reads with
  `pread` from offset 0), every box is kept to for odd shapes and tiny
  boxes, and the natural size is reported. One decoder answers both
  versions (`each_call_is_answered_in_its_own_version`, and `tests/local.rs`
  makes both calls on one session).
- Mixed versions, run by hand with the old decoder and SDK built from
  `main`: an old SDK's test passes against the new decoder; the new app
  against the old decoder falls back to `Decode` and shows the decoded size;
  the negative control, the old SDK against 31f6cd27b's `Picture` v2
  decoder, fails as the review said.
- Aqueduct: `a_blob_over_max_payload_is_refused_unsent`. Pergola:
  `an_image_over_one_upload_is_not_sent` (the frame and the next one go
  through).
- Pergola: `images_no_node_draws_are_released` (slot cleared when its last
  node moves on; kept while another node draws it).
- `atrium-image --info` against the real decoder as a local child
  (`ATRIUM_WORKERS=local ATRIUM_DECODER_IMAGE=…`): 5000 × 2500 and
  4000 × 3000 JPEGs and a 300 × 200 PNG report their own sizes; junk is
  refused with the decoder's words and exit 1.
- `portcullis-policy` tests: pictures go to Image, back to the Navigator
  without it, and the fallback is for pictures only.

## 6. Not yet checked

- Not run on frescod yet (frescod doesn't build on Linux). The VM gate
  (review M3): cross-build for `aarch64-unknown-freebsd`, install Image and
  the new decoder (old and new apps both work with it: `Decode`/`Picture`
  stay version 1, `DecodeSized`/`PictureSized` are version 2),
  open a 12 MP JPEG and six more pictures from Files, zoom to actual size,
  go back to the first, screenshot each step, and check frescod's log for
  budget refusals. The defaults change ships to `main` only with this run.
- `scripts/everyday-apps-display-vm-check.sh` (20 checks, written, not yet
  run) is the first half of that gate, for all the everyday apps at once:
  frescod headless in a disposable guest, each app alone on the screen
  (Image with a 12 MP and a 2 MP PNG through the local decoder, with a grid
  every 256 px so a tile seam shows), Settings' Backup page and Files'
  Restore from Backup sheet against horreumd and its stand-ins, opened from
  the command palette with injected keys; each must draw a picture of 8 or
  more colours, with at most a quarter of it the window tone (deep teal on
  light), and stay running without a panic, and the pictures are kept
  for a person to look at. The command halves (`calc`, `atrium-edit --info`,
  `atrium-image --info`, `notes list`, `clock alarms`) are checked too.
  Opening from Files through portcullisd and the jailed decoder is the
  second half, still owed.
- First run 2026-12-23 on the Ubuntu box (amd64 KVM, main 9cbd5bbf8): 17 of
  20. Every window drew and stayed up with no panic. Found: Calculator,
  Clock, System Monitor, Passwords and Archive filled the window with
  `bg_window` (deep teal on light) and drew their body on it, so text sat
  on teal (now `bg_canvas`, a host test in each); Clock's empty tabs said
  nothing (now a line each); `atrium-edit --info` counted the place after
  a final newline as a line (now as `wc -l`, plus a last line with no
  newline). Screenshot's plain empty state failed the old 16-colour bar
  (now 8, plus the window-tone share, which would have caught the teal).
- Second run (main 9e40da3cd): every body drawn on canvas and readable,
  Clock says "No alarms", `--info` says 2 lines; Calculator's Back key was
  a missing glyph (now Phosphor's `BACKSPACE`). The window-tone share
  counted the desktop around smaller windows, which is the same teal; it
  is now measured inside the box of everything that isn't that tone.
- Third run (main 3427a3295): 18 of 20. The Back key draws its icon. Notes'
  and Contacts' list sidebars were the window tone (their root fill, now
  canvas, with a host test each).
- Fourth run (main 31efc5bb5): 20 of 20. Evidence on the Ubuntu box in
  `~/atrium-vm/evidence/apps-display-2026-12-23-run4/`. `IMAGE_IS_DEFAULT`
  stays false until the second half (opening from Files through
  portcullisd and the jailed decoder) passes.
- The second half is `scripts/vm-image-open-check.sh`: on the amd64
  Vaahana VM on a fresh boot, the real Scrinium in its jail opens seven
  pictures from a USB stick (a 12 MP JPEG, PNG, GIF, WebP, SVG, a 16 px
  PNG, a broken PNG) through portcullisd; forum-wm keeps the focused window
  on top, so the check focuses Files before each open and Image before its
  screenshots. It checks Image starts without the Open with sheet in its own
  jail and uid, each picture lands (its colour on screen), the decodes run
  in one decoder session as `_imagedec` (§3; its jail goes when Image
  quits), actual size shows the 256 px grid, the broken PNG leaves Image
  running with "The decoder says: png header unreadable", and frescod
  refused nothing. PASSED 2026-12-23 (main 8c0bdac87), evidence on the
  Ubuntu box in `~/atrium-vm/evidence/image-open-2026-12-23-run7/`. No tile
  seams in the 12 MP JPEG at fit or actual size (review L6 closed; checked
  pixel by pixel). Earlier runs fixed the check (alice's own policy folder,
  row offsets, window focus, a stop with the guest's state when the stick
  isn't served) and portcullis' lock file; one fresh boot of seven didn't
  serve the stick (dispensatord, not yet understood). `IMAGE_IS_DEFAULT` is
  now true for every build.
- No Fabrica recipe yet (`recipes/org.atrium.image/`): it pins a commit, so
  it follows the push.

## 7. Later

- Ctrl+wheel and pinch zoom about the pointer.
- Animated GIF and WebP (the decoder returns the first frame).
- Save a turned picture through Scrinium's save-in-place (needs an encoder
  worker), crop, copy to the clipboard (Tabula), share (share sheet), print
  (Prelum) and "Show in Files".
- Full detail past 8 Mpx when zoomed in (decode only the region on
  screen, which needs a region request in the decoder).
- Turning runs on the window thread (at most 8 Mpx); move it to the decoder
  thread or let Fresco turn the tiles.
- Metadata (EXIF date, camera, place) from a worker, with place shown only
  when the person asks.

## 8. The everyday-apps list

Shankar's list doc: https://claude.ai/artifact/FeoudodZTYZAvaCoddoyDC
(2026-12-21). Order agreed: Image, then Text editor and Calculator, then
Screenshot, System monitor and Passwords (each needs a new system interface
and a short spec first), then Notes, Clock, Archive utility, then Contacts
and Backup, then tier 2 (Photos library, Music library, Camera, Voice
recorder, Fonts and characters, Disks, Weather, Maps). Photos is proposed in [photos.md](photos.md), Music in [music.md](music.md).

## 9. Review taken in (2026-12-21)

| Finding | Fix |
|---|---|
| H1 a photo over 16 MiB RGBA killed the connection; slots never released | Decoded for the screen (≤ 8 Mpx), tiles ≤ 1024 a side; Pergola `release_images` clears slots no node draws |
| H2 a second decode of a descriptor read nothing | The decoder reads with `pread` from 0; the app also seeks its dup to 0 |
| M1 answers matched by index and name | Ids never reused; answers and skips by id |
| M2 memory near the limit | Screen-sized decodes; `turned` takes the pixels (no copy for none); tiles made from the pixels once |
| M3 no VM run | §6, still owed |
| L1 decoder words unbounded | Cut to 200 characters, control characters removed, labelled |
| L2 every refusal restarted the decoder | A `Worker` refusal keeps the session |
| L3 stale jobs | Skipped by the decoder thread when no longer near |
| L4 "reduced" was a guess | The decoder reports the natural size (`DecodeSized` → `PictureSized`) |
| L5 turning on the window thread | Bounded by 8 Mpx now; moving it is in §7 |
| M4 (recheck) `Picture` v2 broke every app on the shared decoder | `Decode`/`Picture` stay v1; the natural size is a new pair, `DecodeSized`/`PictureSized` (frame version 2). The decoder tells the calls apart by the frame's version and answers in kind; `Decoder::decode_sized` falls back to `Decode` on an older decoder's refusal |
| L6 (recheck) tile seams at fractional scales | To look for in the VM screenshots (§6); snap tile rects to device pixels if one shows |
| L7 (recheck) any app's image over 16 MiB dropped its connection | Aqueduct's `upload_blob` refuses a blob over `MAX_PAYLOAD` before sending; Pergola draws nothing for such an image and logs it |
