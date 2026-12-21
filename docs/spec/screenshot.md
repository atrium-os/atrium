# Screenshot (`atrium-shot`, `org.atrium.shot`) and screen capture

> **Status.** Proposal, 2026-12-21, for review. Item 4 of the everyday-apps
> list (image-viewer.md §8). Nothing is built. It needs a new system
> interface: today no client can read the screen. frescod writes a PNG of
> its whole output only in headless test mode (`video::CAPTURED`), and
> fresco-surfaces.md §9 question 3 left the capture API to a later spec. This
> is that spec, for still pictures only.

## 1. What people get

- **Print Screen** takes the whole screen. **Shift+Print Screen** lets the
  person drag a rectangle or click a window. **Alt+Print Screen** takes the
  focused window.
- The picture opens in Screenshot: a preview, **Copy** (Tabula), **Save…**
  (the system picker, named `Screenshot 2026-12-21 at 14.03.07.png`), and
  **New Screenshot** with Screen / Window / Area and a 0, 3 or 10 s delay.
- A shell command (§6) does the same from a workspace terminal.

## 2. The rules this must keep

| Rule | How |
|---|---|
| No app reads the screen | Only frescod composes pixels, and it hands a capture only to forum-wm, only after a press on Forum's own overlay or a Print Screen key that came in from `atrium-input`. Apps can't draw in Forum's `hud` layer (forum.md §2), can't synthesize input, and never see the system chords. |
| Consent is a press, bound to the request | The press is on Forum's capture overlay, which shows the exact region that will be taken. One press gives one picture. A delay starts counting after the press, with a countdown in the bar; Esc cancels it. |
| What is never in a picture | Protected video is black (fresco-video.md §6). Surfaces frescod marks `capture_excluded` show as a flat grey box with "Hidden": Arca and credential sheets, Sigillum, the lock screen and Vestibulum, the capture overlay itself, and any surface whose app asked for it (§3.3). |
| Untrusted input | None is parsed: the pixels are frescod's own. PNG encoding runs in Screenshot's jail (no network, no files), never in frescod or forum-wm. |
| Data at rest | None by the system. The person saves where they choose. Screenshot keeps the last 20 pictures in memory only. |
| CLI parity | `screenshot` (§6) asks Forum for the same overlay and press. |

## 3. The system interface

### 3.1 frescod: `OP_CAPTURE` (new, `CLASS_DISPLAY`)

- Accepted only from Forum's uid (`activation.rs` `_forum`, as for the
  other `WM_*` ops). Anyone else gets `EPERM` and a log line.
- Request: `{ what: Screen | Surface(id) | Rect(x, y, w, h), output }`.
- Reply: a sealed memfd (`F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK`) of
  premultiplied BGRA8 rows, plus `{ w, h, stride, scale }`. It is rendered
  from the composited frame at the next frame boundary, so what was on
  screen is what is taken, not a separate render.
- Bounds: at most 2^25 pixels (128 MiB), bigger is refused; one capture in
  flight; at most 4 a second (a held key repeats).
- `Surface(id)` composes only that surface and its children (popups,
  sheets it owns), with nothing behind it, so a window picture can't show
  other apps' windows.

### 3.2 forum-wm: the overlay, the keys, the hand-off

- System chords: Print Screen, Shift+Print Screen and Alt+Print Screen are
  intercepted like the switcher key (forum.md §5).
- New intent `Intent::Capture { mode, delay, for_app }` on `forum-ctl`,
  from any app whose manifest asks for `screen_capture = "ask"`, checked
  with `portcullis-peer`. Forum shows its overlay; with no press, nothing
  happens and the app gets `Cancelled` after 60 s.
- The overlay is a `hud` surface: the screen dimmed, the region outlined,
  its size in pixels, and Take / Cancel. The press on Take is the consent.
- After the press Forum asks frescod for the capture, then sends the memfd
  to the app that asked over the document channel
  (`atrium_open::Opened { mime: "image/x-atrium-bgra", .. }`). A Print
  Screen key sends it to Screenshot, starting it if needed.
- Forum's bar flashes once when a picture is taken. Every picture is
  noted in Forum's log with the app it went to.

### 3.3 Apps that keep themselves out

A window hint `capture_excluded` (Pergola `WindowDesc::capture_excluded`)
asks frescod to grey the window in every capture. System sheets set it.
An ordinary app may set it (a password manager), but can't make other
surfaces excluded, and the hint never hides a window from the person.

## 4. The app

- `atrium.toml`: `graphics = "fresco"`, `network = "none"`,
  `clipboard = true`, `embeds = ["picker"]`, `screen_capture = "ask"`,
  `[[opens]] types = ["image/x-atrium-bgra"]`, memory 640M (a 128 MiB
  capture, its PNG, and the preview tiles).
- Checks a capture before use: `w × h ≤ 2^25`, `stride ≥ 4w`, the memfd
  is sealed and as long as `stride × h`; anything else is refused.
- PNG encoding with the `png` crate (MIT/Apache-2.0), in the app.
- Copy offers `image/png` to Tabula (one format of at most 16 MiB; past
  that, Copy is greyed with "Too large to copy").
- Look: `atrium-chrome` HeaderBar (AppMark `CAMERA`), the picture through
  the Image viewer's tiled view, Save as the one accent button, StatusBar
  with the size in pixels.

## 5. Not in this step

Screen recording (needs an encoder and a running indicator), annotation,
OCR, scrolling captures, and saving to a fixed folder without the picker.

## 6. The command

```
screenshot [--screen | --window | --area] [--delay SECONDS] -o FILE.png
```

It runs in a workspace jail and sends `Intent::Capture` through
portcullisd (the workspace holds `screen_capture = "ask"`), so the person
gets the same overlay and press. Without a press it exits 1 after 60 s.
It writes the PNG to `FILE.png` in the workspace. `--json` prints the size
and path.

## 7. Build steps and checks

| Step | What | Check |
|---|---|---|
| S1 | frescod `OP_CAPTURE`: Forum uid only, sealed memfd, bounds, protected and excluded surfaces | headless frescod test: a non-Forum peer gets `EPERM`; a protected layer and an excluded sheet come out black and grey; a 2^25 + 1 pixel ask is refused |
| S2 | forum-wm: chords, overlay, `Intent::Capture`, hand-off, log | VM: Print Screen with no Screenshot running starts it; an app without `screen_capture` is refused; an app that asks gets nothing without the press |
| S3 | Screenshot app: checks, PNG, Copy, Save, history | host tests on a synthetic memfd (bad stride, unsealed, too big); VM screenshot |
| S4 | `screenshot` command through portcullisd | VM: the overlay comes up for the terminal's request; the PNG matches the window's |

## 8. Questions for review

1. Should the first Print Screen press take the picture at once, as on
   other systems, with no overlay? The key comes only from `atrium-input`,
   so it is as strong a consent as the overlay's press. Recommended: yes
   for Print Screen and Alt+Print Screen; the overlay only for Area and for
   app requests.
2. Should notifications (Praeco) be excluded by default? Recommended: no,
   what is on screen is taken; the overlay shows it first.
