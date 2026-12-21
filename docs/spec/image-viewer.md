# Image: Atrium's picture viewer

Status: built 2026-12-21 (I1, `atrium-image/`). First app of the everyday-apps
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
| Parsing untrusted bytes | Never in the app. Each descriptor goes to `org.atrium.image-decode` (`decoders = ["image"]`): a one-shot jail with no capability, as `_imagedec`, in capability mode. Only RGBA comes back, checked twice: by `atrium_assets::check` (fits the box, length = w × h × 4) and again by `atrium_image::Pixels::new`. |
| Files | Only the descriptors portcullisd hands over on the document channel (`[[opens]]`, `mode = "view"`, read-only, Capsicum-narrowed). No path, no folder, so there is no "next file in the folder"; the list is what the person opened. |
| Network | `network = "none"`. |
| Memory | Decoded at most 4096 px a side (the decoder's box, 64 MiB of RGBA); at most 3 decoded pictures held (the shown one and its neighbours), at most 64 on the list. Manifest limit 512 MiB. |
| Look | `atrium-chrome`: `AppMark` (Phosphor `IMAGE`), `HeaderBar` with the file's name, Turn Left/Right quick actions and Fit / Actual Size capsule tabs, `ZoomStatusBar` with previous/next and "2 of 5 · 4032 × 3024 · JPEG image", `CommandPalette` (Ctrl+Shift+P). No accent button. |
| CLI | `atrium-image --info FILE…` prints what the decoder makes of each picture (size, reduced or not, type) and exits non-zero if one fails. `atrium-image FILE…` opens them in a workspace. |

Keys: Left/Right (and PgUp/PgDn) previous/next; Ctrl+= / Ctrl+- zoom;
Ctrl+0 actual size; Ctrl+9 fit; R turn right; Shift+R turn left.

## 3. Structure

- `src/lib.rs`: the model, no window or files: `Viewer` (list, current,
  zoom, which entries to decode, cache bound), `Pixels` (checked RGBA,
  quarter turns), `place` (fit and centring), zoom steps, key mapping.
- `src/ui.rs`: `ImageView` (the Pergola view) and `Run` (applies actions and
  decoder answers, sends decode jobs, rebuilds what is drawn).
- `src/bin/atrium-image.rs`: the window loop, the decoder thread (one
  `atrium_assets::Decoder` session, started again if it breaks) and the
  document-channel thread.
- Zoom is the app's own, with the `ScrollView` set to `fixed_zoom`: a
  photo fitted to a window is usually below Pergola's least zoom (0.25).
  Ctrl+wheel and pinch therefore don't zoom yet (§7).

## 4. Opening pictures by default

`portcullis-policy::opens::system_default` now names `org.atrium.image` for
the five decoded types (SVG too, which was the Navigator's). When Image is
not installed, `resolve_open_app` falls back to the Navigator's document
worker, so a guest without Image behaves as before. Other picture types
(TIFF, HEIC, AVIF, BMP) stay with the Navigator. Scrinium's quick-look pane
still embeds the Navigator's `doc-viewer`; that is unchanged.

## 5. Tests

- `cargo test` in `atrium-image/`: 11 model tests (turning moves each
  pixel, fit never enlarges, small pictures centred, zoom steps, centre kept
  on zoom, list and cache bounds, a stale decoder answer is ignored, keys)
  and 4 headless window tests (`tests/window.rs`: empty, opening, fitted
  size 1024 × 512 for a 2000 × 1000 picture in a 1024 × 654 viewport; zoom
  and turn; keys; two pictures with one refused).
- `atrium-image --info` against the real decoder as a local child
  (`ATRIUM_WORKERS=local ATRIUM_DECODER_IMAGE=…`): a 5000 × 2500 JPEG comes
  back 4096 × 2048 "(reduced to fit)", a PNG at its size, junk refused with
  the decoder's words and exit 1.
- `portcullis-policy` tests: pictures go to Image, back to the Navigator
  without it, and the fallback is for pictures only.

## 6. Not yet checked

- Not run on frescod yet (frescod doesn't build on Linux). Next: cross-build
  for `aarch64-unknown-freebsd`, install the bundle on a guest with
  `image-decode-bundle.sh`'s decoder, open a JPEG from Files, screenshot.
- No Fabrica recipe yet (`recipes/org.atrium.image/`): it pins a commit, so
  it follows the push.

## 7. Later

- Ctrl+wheel and pinch zoom about the pointer.
- Animated GIF and WebP (the decoder returns the first frame).
- Save a turned picture through Scrinium's save-in-place (needs an encoder
  worker), crop, copy to the clipboard (Tabula), share (share sheet), print
  (Prelum) and "Show in Files".
- Pictures larger than 4096 px a side at full detail when zoomed in (tiles
  decoded on demand, as Atrium PDF does).
- Metadata (EXIF date, camera, place) from a worker, with place shown only
  when the person asks.

## 8. The everyday-apps list

Shankar's list doc: https://claude.ai/artifact/FeoudodZTYZAvaCoddoyDC
(2026-12-21). Order agreed: Image, then Text editor and Calculator, then
Screenshot, System monitor and Passwords (each needs a new system interface
and a short spec first), then Notes, Clock, Archive utility, then Contacts
and Backup, then tier 2 (Photos library, Music library, Camera, Voice
recorder, Fonts and characters, Disks, Weather, Maps).
