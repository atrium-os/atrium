# Screenshot (`atrium-shot`, `org.atrium.shot`) and screen capture

> **Status.** Proposal, 2026-12-21; design review taken in (§9). Item 4 of the everyday-apps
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
| Consent is a press, bound to the request | For an app's request the press is on Forum's capture overlay, which shows the exact region and names the app that gets the picture ("Take for Mail"). One press gives one picture, taken at the press. The person's own Print Screen key is its own consent (§8 decision 1). Only the person's own captures (the key, Screenshot's New Screenshot) may have a delay, with a countdown in the bar; Esc cancels it. |
| The overlay can't be clickjacked | For an app's request Take ignores input for 500 ms after the overlay appears and until the pointer has moved onto it, the overlay takes keyboard focus, and Take sits beside the region, not at a fixed spot. |
| What is never in a picture | Protected video is black (fresco-video.md §6). Surfaces frescod marks `capture_excluded` show as a flat grey box with "Hidden": Arca and credential sheets, Sigillum, the lock screen and Vestibulum, the capture overlay itself, and any surface whose app asked for it (§3.3). |
| Untrusted input | None is parsed: the pixels are frescod's own. PNG encoding runs in Screenshot's jail (no network, no files), never in frescod or forum-wm. |
| Data at rest | None by the system. The person saves where they choose. Screenshot keeps the last 20 pictures in memory only. |
| CLI parity | `screenshot` (§6) asks Forum for the same overlay and press. |

## 3. The system interface

### 3.1 frescod: `OP_CAPTURE` (new, `CLASS_DISPLAY`)

- Accepted only from forum-wm's own uid, which no other Forum part
  (forum-bar, forum-dock, forum-shelf, forum-overview) shares; frescod
  checks it is that uid, not just a Forum one. Anyone else gets `EPERM`
  and a log line.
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
- Apps ask on forum-wm's own capture socket, `forum-capture/`, not on
  forum-ctl: `forum_ctl::ToCapture::Ask { mode }`, one per connection,
  answered `Taken`, `Cancelled` or `Denied`. As for status items, reaching
  the socket is the `screen-capture` capability (portcullisd mounts the
  directory, read-only, only into jails holding it), and forum-wm names
  the app from the launch registry; an app it can't name is refused. The
  receiver is the sender; the request has no field for it. forum-ctl's
  chrome apps get nothing new, so its gate doesn't widen. With no press
  nothing happens, and the app gets `Cancelled` after 60 s.
- Asks are per app instance, as the registry names the caller's uid: an
  app in two personas is two instances, so each has its own asks and its
  pictures go only to itself. The overlay names the app and its persona
  ("Take for Mail (Work)").
- One ask per instance at a time. After two Cancels in a row (the person
  not answering in 60 s counts as a Cancel) Forum shows no more for that
  instance until the person opens it again with real input (a press or a
  key in it; a window mapping with focus doesn't count), and says so in
  the bar. Refusals never name another app.
- An app's request starts on the app's own window; Screen and Area are
  choices the person makes on the overlay. In an app's picture Praeco's
  toasts and the bar's status items are greyed too, since they show other
  apps' content.
- The overlay is a `hud` surface: the screen dimmed, the region outlined,
  its size in pixels, and Take / Cancel. The press on Take is the consent.
- After the press Forum asks frescod for the capture, then hands the memfd
  to portcullisd with a new `DeliverToApp { instance, memfd }`, which only
  forum-wm's uid may send. portcullisd puts it on that app's document
  channel as `image/x-atrium-bgra`. That type is fixed to this path: Files
  and every other opener never open anything "as" `image/x-atrium-bgra`. A
  Print Screen key sends it to Screenshot, starting it if needed.
- The keys count only from a real input device or the person's own
  Fenestra viewer, never from an on-screen keyboard or an accessibility
  tool typing for an app.
- Forum's bar flashes once when a picture is taken. Every picture is
  noted in Forum's log with the app it went to.

### 3.3 Apps that keep themselves out

A window hint `capture_excluded` (Pergola `WindowDesc::capture_excluded`)
asks frescod to grey the window in every capture. System sheets set it.
An ordinary app may set it (a password manager), but can't make other
surfaces excluded, and the hint never hides a window from the person.
The person's own Fenestra viewer is a display, not a capture: it shows
excluded surfaces as the screen does. Protected video stays black there
(fenestra.md §7.1).

## 4. The app

- `atrium.toml`: `graphics = "fresco"`, `network = "none"`,
  `clipboard = true`, `embeds = ["picker"]`, memory 768M. No
  `screen-capture`: that grant also reaches the ask socket, and
  portcullisd hands the person's own pictures to Screenshot without it
  (an app's answer to its own ask still needs it). Instead it needs the
  installer's word: the system policy (root's `/etc/atrium/policy.toml`)
  must hold a grant for `org.atrium.screenshot` whose hash matches the
  installed manifest (`portcullis policy grant --system
  org.atrium.screenshot` when the image is built), so another bundle
  side-loaded under that id gets no picture. No `[[opens]]`: no app declares `image/x-atrium-bgra`,
  since only forum-wm hands it over and portcullisd routes it by app id.
- Checks a picture before use: the type is exactly
  `image/x-atrium-bgra; width=W; height=H` (decimal, no other parameter),
  `w × h ≤ 2^25`, the memfd is sealed against write, grow and shrink, and
  is exactly `4 × w × h` bytes; anything else is refused with words in
  the window. Rows are packed (Forum sends no stride).
- PNG encoding with the `png` crate (MIT/Apache-2.0), in the app, on the
  document-channel thread so the window never waits on it. Pixels are
  made opaque.
- Keeps the last 4 pictures as PNG and preview only (the raw pixels are
  freed once both are made), at most 160 MiB in all; the oldest go before
  a new one is kept, and a PNG over its raw size plus 1/16 and 1 MiB is
  refused, so the bound holds whatever the picture shows. The channel
  holds no picture between the reader and the window, so the most held
  at once is `PEAK_BYTES` (about 600 MiB), inside the 768M limit with
  128 MiB to spare. Previous and next in the header and on the arrow
  keys.
- Copy offers `image/png` to Tabula, inside the press or Ctrl+C (one
  format of at most 16 MiB; past that, Copy is greyed with "Too large to
  copy").
- Save (Ctrl+S) opens the system picker with
  `Screenshot YYYY-MM-DD at HH.MM.SS.png`; the answer's descriptor is
  written over from its start. The picker's answers are matched to the
  open Save as in Text Editor: a second descriptor for one Save is closed.
- Look: `atrium-chrome` HeaderBar (AppMark `CAMERA`, Copy and previous
  and next as quick actions, Save… as the one accent), the picture fitted
  in the window from a preview of at most 2048 px drawn in tiles of at
  most 1024 px, StatusBar with the size in pixels, the PNG's size and the
  last word (saved, copied, refused), and "n of m". With no picture:
  "Press Print Screen to take a screenshot."

## 5. Not in this step

Screen recording (needs an encoder and a running indicator), annotation,
OCR, scrolling captures, and saving to a fixed folder without the picker.

## 6. The command

```
screenshot [-o FILE.png] [--force] [--json]
```

It runs in a workspace (its terminal, or anything the person runs there).
Screenshots are a workspace setting, off by default: `portcullis
workspace set NAME --screenshots on` (from outside the workspace; a
workspace's own uid can't change its settings) restarts it with
`screen-capture` in its synthetic manifest, so forum-wm's capture socket
is mounted into it read-only. With it off, the command says how to turn
it on, and outside a workspace (the Terminal's empty tab) points to
Print Screen. The command is in every workspace's tool folder (`/atrium/bin`, copied from the host's
`/usr/local/bin/screenshot`). It sends `ToCapture::Ask { Screen }`;
forum-wm names the caller from the launch registry (`workspace/<name>`)
and shows the overlay, "Take for a program in workspace NAME (persona)"
(any program in the workspace can ask; the name is cut at 32
characters). Nothing is chosen at first and Take is dim until the person
presses Screen, so a stray ask can't be taken with one press. A workspace has no document
channel, so forum-wm answers `FromCapture::Picture { width, height }` on
that connection with the sealed memfd as the one descriptor; this is
never sent to an app, whose pictures still go through portcullisd. The
picture follows the rules of an app's picture (only the workspace's
persona's app windows show; the bar, the dock and toasts are grey). The
command checks the memfd as the app does (sealed, exact length), writes
the PNG to `FILE.png` (default `Screenshot YYYY-MM-DD at HH.MM.SS.png` in
the current folder), never over a file already there unless `--force`,
and prints the path and size (`--json`: `width`, `height`, `bytes`,
`path`). Exit 1 on Cancel, on no press in 60 s, or a refusal (Forum's
words, control characters removed); 2 on a usage error.

Two Cancels in a row pause a workspace's asks as an app's are, but a
workspace has no window to open again, so its pause ends with time: 10
minutes, then 20, 40 and so on up to a day each time it comes back
before a Take; a Take resets it. `--window`, `--area` and `--delay` are refused for now: the
person chooses on the overlay (Area waits for the overlay's drag-select).

## 7. Build steps and checks

| Step | What | Check |
|---|---|---|
| S1 | frescod `OP_CAPTURE`: Forum uid only, sealed memfd, bounds, protected and excluded surfaces | headless frescod test: a non-Forum peer gets `EPERM`; a protected layer and an excluded sheet come out black and grey; a 2^25 + 1 pixel ask is refused |
| S0 | the `screen-capture` capability and forum-wm's `forum-capture/` socket, the app named by the registry, one ask at a time, quiet after two Cancels (built, §10) | host tests: the grant mounts the socket read-only and nothing else does; a person may grant it; the asking rules. VM: an app without the grant can't reach the socket; an unregistered peer is refused |
| S2 | forum-wm: chords, overlay, `Intent::Capture`, portcullisd `DeliverToApp`, log | VM: Print Screen with no Screenshot running starts it; an app without `screen_capture` is refused; an app that asks gets nothing without the press; a press within 500 ms or without moving onto Take does nothing; an injected Print Screen is ignored; a third ask after two Cancels isn't shown; only forum-wm's uid may `DeliverToApp` |
| S3 | Screenshot app: checks, PNG, Copy, Save, history (built, §10) | host tests on a synthetic memfd (wrong length, unsealed, too big); VM screenshot |
| S4 | `screenshot` command, on the capture socket from a workspace (built, §10) | VM: the overlay comes up for the terminal's request; the PNG matches the window's |

## 8. Questions for Shankar

1. Should Print Screen take the picture at once, as on other systems, with
   no overlay? The key comes only from a real input device, so it is as
   strong a consent as the overlay's press. Recommended, and the reviewer
   agrees: yes for Print Screen and Alt+Print Screen; the overlay only for
   Area and for app requests.
2. Should the person's own captures include notifications? Recommended,
   and the reviewer agrees: yes, what is on screen is taken. App requests
   grey them (§3.2).

## 9. Design review taken in (2026-12-21)

Review: docs/reviews/2026-12-21-screenshot-monitor-passwords-design-review.md
(on the reviewer's branch).

| Finding | Change |
|---|---|
| SS-H1 clickjacking the overlay | 500 ms and pointer-movement guard, focus, Take beside the region (§2) |
| SS-M1 receiver not named | the overlay names it; the receiver is the sender, from `portcullis-peer` (§2, §3.2) |
| SS-M2 delay after consent | delays only for the person's own captures (§2) |
| SS-M3 which uid | forum-wm's own uid only; app asks on a socket of their own, gated by reachability and named by the registry (§3.2, §10) |
| SS-M4 toasts and bar in app pictures | greyed; app requests start on the app's own window (§3.2) |
| SS-L1 repeated asks | one at a time; quiet after two Cancels (§3.2) |
| SS-L2 who writes the document channel | portcullisd `DeliverToApp`, forum-wm only; the type is fixed to this path (§3.2) |
| SS-L3 injected keys | real devices and the person's own viewer only, with a check (§3.2, §7) |
| SS-L4 Fenestra | the person's own viewer is a display, not a capture (§3.3) |

## 10. As built

**S0 (2026-12-21).** The review asked for forum-ctl's capability gate
first. Reading forum-wm showed forum-ctl is already gated by reachability
(portcullisd mounts it only for `forum-control`), and that it serves the
chrome apps, which shouldn't get capture. So app asks got their own
socket, the pattern of status items:

- `screen-capture` in `[capabilities]` (portcullis-toml), with the consent
  line "Ask for a picture of the screen; you choose what, and press Take
  each time" (portcullis-policy). A person may grant it; it is not
  restricted.
- portcullis-jail mounts `/atrium/sockets/forum-capture/` read-only into a
  jail holding it, and read-write into forum-wm's (it serves the socket).
  The directory is in jaild's socket list and the dev install.
- `forum_ctl::{ToCapture, FromCapture, CaptureMode}` and
  `capture_socket_path()`.
- forum-wm `capture::Asks`: an unnamed caller is refused, one ask per app,
  two Cancels in a row pause the app's asks until it is opened again.
  `serve_capture` names the app from the registry and, until S1 and S2,
  answers "screenshots for apps aren't available yet" without counting it.

S0 review (2026-12-21, docs/reviews/2026-12-21-screenshot-s0-review.md, no
High), all taken in:

| Finding | Change |
|---|---|
| M1 asks keyed by app id, persona dropped | `capture::Caller { uid, app_id, persona }`; asks keyed by instance uid; test `two_personas_of_one_app_are_separate` |
| M2 a thread per connection before the peer check, registry read each time | admission in the accept loop before any thread; `peers::RegistryCache` reads the registry again only when it changes; `peers::Slots` caps connections per uid and in all (capture 1 per instance, 32 in all; status items 4 per app, 64 in all, the same fix for the status server) |
| M3 the capability cost an app its console | `Capabilities::part_of_system()` (system-only less `status-item` and `screen-capture`) decides the console; dev builds still may not hold either |
| L1 Quiet reset by any focus | only real input resets it (§3.2), with S2 |
| L2 does a timeout count | yes, as a Cancel (§3.2) |
| L3 other apps' names in refusals | none; test `refusals_name_no_other_app` |
- Tests: portcullis-jail `screen_capture_reaches_forum_wm_read_only`,
  portcullis-toml `screen_capture_is_a_person_s_grant_not_restricted`,
  forum-wm `capture::tests` (4). forum-wm type-checks for
  aarch64-unknown-freebsd (its binary doesn't build on Linux).
- Not yet run in a VM.

The S0 recheck (report 1afc499cb) found two Lows. R-L1: a uid reused for
a new app instance inherited the old one's ask state, and the registry
cache key was mtime only. Now an instance's ask remembers its `Caller`
and a different caller on the same uid starts afresh (test
`a_reused_uid_starts_afresh`), and the cache key is dev, ino, size,
mtime and ctime to the nanosecond. R-L2 (at Take, the asking connection
must still be open and a fresh registry read must name the same
`Caller` before the picture goes anywhere) is for S2.

**S1 (2026-12-21).** frescod takes the picture; the op is
`OP_WM_CAPTURE` (0x052f) on the window-management socket rather than a
new `OP_CAPTURE` on the client socket, so reachability gates it first.
Then frescod checks the peer's uid against Forum's (`forum_uid()`), so
the other holders of the WM socket are refused too.

- fresco-protocol: `WmCapturePayload { what: Screen | Surface(id) |
  Rect([x, y, w, h]) }`, `WmCaptureReply { ok, width, height, reason }`
  with one fd, a memfd of BGRA rows sealed against write, grow, shrink
  and further seals. `OP_WINDOW_CAPTURE_EXCLUDE` (0x050e, one-way, the
  window's owner only) marks a window to keep out of pictures.
- fresco-scene-server `capture`: `region` (clipped, at most 2^25 pixels),
  `cut` (the screen or an area copied from the frame, excluded windows
  and what hangs from them grey, protected video black), `family` and
  `cover_alone` (a window's own picture), `sealed_memfd`, `Gate` (one at a
  time, at most 4 a second).
- A scene under its window (limen.md §5.1, `under`) is judged as that window
  (`judged_as`, 2026-12-30): in the picture where the window is, below it.
  Grey over its place would cover the window's own menus.
- **A window's own picture is composed alone** (the review's rule: a
  transparent full-screen window would otherwise be a picture of the
  whole screen). `fresco_compute::compose::alone` composes only the
  window, its pop-ups and slots, and its video layers, over an opaque
  fill, from the surfaces the frame was just composed from; another
  window's pixels never enter it. `cut` refuses `Surface`. Test
  `a_transparent_surface_alone_shows_the_fill_not_what_was_under_it`
  (another app's red under a transparent window comes out as the fill;
  the control with both kept shows the red).
- frescod `capture`: a request waits (at most 1 s) for the next frame;
  the render loops (display, headless, boot framebuffer) answer it right
  after composing, and a waiting request forces a composed frame where
  a span would have been scanned out straight.
- Renderers: the screen and areas come from `read_pixels` (compute,
  Vulkan). A window's own picture needs the compute renderer, which keeps
  each window's surface apart; Vulkan and the GPU renderer refuse it, and
  the GPU renderer refuses the screen too (it has no read-back). Making
  those work is a later step.
- Tests: fresco-scene-server `capture::tests` (9), fresco-compute
  `compose::tests::alone*` (2). frescod type-checks for
  aarch64-unknown-freebsd; the headless frescod check in §7 is owed with
  the VM runs.

S1 review (2026-12-21, docs/reviews/2026-12-21-screenshot-s1-review.md, no
High), all taken in:

| Finding | Change |
|---|---|
| M1 a window's picture kept every slot and pop-up hanging from it, a Limen picker's included | `capture::Family { keep, foreign }`: only windows of the same client connection or the same known uid are composed; what another client drew in a slot or hosted pop-up is grey. Test `a_picker_in_a_window_s_slot_is_not_the_window_s` |
| L1 the window-to-layer list was zipped from two filtered lists | `Surfaces::layers` returns `(id, Layer)` in one pass; the partial-compose path uses it too (it had the same zip) |
| L2 the reader waits up to 1 s per picture | forum-wm asks for pictures on a WM connection of its own (S2), so its other requests never wait behind one |
| L3 a whole-frame copy per picture | `Backend::read_region` reads only the rect on the compute renderer (Vulkan still reads the frame, then cuts it) |
| L4 pop-ups past the window's edge | a window's picture is its own rect; what reaches past it is cut there (stated on `cover_alone`) |
| gate left busy by a panic | a drop guard ends the picture however `ask` returns |

**S2 (2026-12-21).** The hand-off and the overlay:

- portcullisd `DeliverPicture { instance, width, height }` (portcullis-ipc),
  routed by `portcullis_policy::pictures::route`: only the
  `org.atrium.forum-wm` session component may send it (an app installed
  under that id is not it). The target is an app instance of the same
  person whose installed manifest asks for `screen-capture`, or with
  `None`, the person's Screenshot. The registry is read afresh. The memfd
  must be sealed and exactly `width * height * 4` bytes. It arrives on the
  app's document channel as `image/x-atrium-bgra; width=W; height=H`, a
  type `atrium_types` doesn't know, so nothing opens a file "as" it.
- forum-wm `take`: the overlay is a `Hud` window over the whole screen
  (`capture::set_overlay`; the layout puts it on top, layer -2), marked
  capture-excluded and taken down before the picture. frescod now gives
  `Hud` only to forum-wm (`notify::hud_may`: Forum's uid or the declared
  session component). Before, every client's `Hud` became a Document,
  forum-wm's own included.
- The press on Take (`capture::Guard`) counts only if it is from a real
  device (it carries an activation token; injected input gets none), at
  least 500 ms after the overlay showed, and after the pointer moved onto
  Take since then. A pointer that was already over Take must leave and
  come back. The words name the app and persona.
- The picture is taken on a WM connection of its own (S1 L2). For an
  app, the bar and toasts are greyed (`WmCapturePayload.grey`, at most
  64). Before it goes anywhere, the asking connection must still be open
  and a fresh registry read must name the same app and persona (R-L2).
- Print Screen from a real device (frescod gives the window manager
  `REAL_ELSEWHERE` for a press on an app's window, tabula.md §2) takes the screen at once, Alt+Print
  Screen the focused window, and Shift+Print Screen opens the overlay;
  all three go to Screenshot. A real press in a window resets its app's
  pause after two Cancels.
- Not yet: dragging out an area (the overlay offers Window and Screen;
  `Area` starts on the window), Escape to cancel, a key in the window
  resetting the pause, and the bar's flash. Screenshot itself (S3) is
  what receives `image/x-atrium-bgra`.
- Tests: portcullis-policy `pictures` (route, type), forum-wm
  `capture` (guard, layout, words) and `take` (which window, what is
  greyed), fresco-scene-server `only_forum_opens_hud_windows`. forum-wm,
  frescod and portcullisd type-check for aarch64-unknown-freebsd.
  Nothing here has run in a VM yet.

S2 review (2026-12-21, docs/reviews/2026-12-21-screenshot-s2-review.md, no
High), all taken in:

| Finding | Change |
|---|---|
| M1 pictures crossed personas | every picture is for one persona: `take::grey_for` greys every window of another persona (by a fresh registry read). Print Screen goes to Screenshot in the focused window's persona (Personal when that is no app's). `DeliverPicture` carries the persona and portcullisd starts Screenshot there. Crossing settings don't widen this yet: another persona's windows are always grey. Test `a_picture_shows_only_its_persona_and_an_app_s_no_shell` |
| M2 the grey list was from the start of the ask; `.take(64)` failed open | the list is made after the overlay is gone, from a fresh enumeration and registry read. For an app, the session's windows (bar, dock, shelf menus, whatever their role) and windows the registry doesn't know are grey too. More than `WM_CAPTURE_MAX_GREY` (now 256) is refused |
| L1 an entry onto Take before the guard armed counted | only an entry at or after 500 ms counts (test case added) |
| L2 `Surface(id)` named no owner | `WmCaptureWhat::Surface(id, owner_uid)`; frescod refuses a window not owned by that uid |
| L3 the route didn't say which app | `DeliverPicture { instance, app, persona, .. }`: an instance must still be that app in that persona. A delivery queued for an app that went away starts a new instance of it, as opening a file does |
| L4 what stacks above the overlay | frescod now stacks `Hud` windows (forum-wm's alone) above apps, their pop-ups and the bar (`layer_chrome`, test `forum_s_hud_stacks_above_apps_and_chrome`); only toasts stay above. Pointer input goes to the overlay, which covers the screen; keys don't act on it |
| settle | the picture waits until frescod no longer lists the overlay (at most 120 ms), then two frames |

Game Mode's pills are forum-wm `Hud` windows too: since frescod grants
the role, they really are `Hud` now (before, Documents), so they stack
above apps as their spec says. That wants a look in the VM run.

S2 recheck (report 058d36021): no High or Medium left. Two Lows taken in.
R2-L1: a window the registry can't place in a persona is grey in every
picture, the person's own included (toasts excepted there), so a window
of unknown persona never lands in another persona's picture. R2-L2:
`WmCapturePayload.grey` became `keep`, an allow list (at most 1024).
frescod greys every client window it doesn't name, so one that maps
between Forum's look and the frame is grey too. frescod's own surfaces
always show.

Recheck of e40a831a9 (report 9bb69a08e): a background window is kept only
when the session owns it (an app may declare the role and is judged as an
app). Toasts in the person's own pictures: Praeco's toasts carry no
persona yet, so a toast about a Work app can show in a Personal picture
taken by the person. That is stated here as a known gap until Praeco tags
each toast with its persona; app pictures never show toasts.

### S3: the Screenshot app (2026-12-22)

`atrium-screenshot/` (`org.atrium.screenshot`), as §4. `lib.rs` holds the
checks (`parse_type`, `read_capture`, `take_in`), the PNG, the preview
tiles, the kept pictures (`Shots`) and the picker routing; `ui.rs` the
window; the binary the document channel (one picture waits at a time),
the picker and Tabula. 10 host tests: the type parser's refusals, a
sealed memfd of the right size read and an unsealed, longer or shorter
one refused (fails with the seal check removed), the PNG round trip, the
preview's fit and tiles, four kept, the picker's answer spent once, and
the window headless (fitted tiles, refusals in words, Copy and Save of
the shown picture's PNG, a PNG over 16 MiB not copied). Type-checked for
`aarch64-unknown-freebsd`; licence audit clean. Not yet run on frescod.

S3 review (report afc35fd2f): no High. M1 the PNGs were outside the
memory budget (four busy 128 MiB pictures with their PNGs passed 640M):
now only PNG and preview are kept and counted (`KEEP_BYTES` 160 MiB,
evicting before the new one goes in, `MAX_PNG_BYTES` bound, rendezvous
channel, 768M limit; test `largest_busiest_pictures_stay_in_budget`, which
fails with the old count). L1 `screen-capture` dropped from the manifest:
`pictures::route` no longer asks Screenshot's manifest for the person's
own pictures. L2 a size refusal names the size.

Recheck of 7ed0c4935 (report b619b98aa): R-L1 with the grant gone, the
id `org.atrium.screenshot` was the only gate, and a side-load may use it.
`pictures::route` now also takes `system(app)`, and portcullisd answers it
with `launch::installed_by_system`: a system-policy grant whose
`manifest_hash` is that of the manifest installed now (unreadable or
mismatched says no). Test case: a Screenshot the installer didn't put
there gets nothing.

`scripts/screenshot-bundle.sh` (in the guest) installs the bundle, grants
it `--system`, and fails unless the system policy's grant carries the
installed manifest's hash; the Screenshot VM run starts with it. With
that the reviewer has nothing open on S0 to S3 (the VM run aside).

### S4: the `screenshot` command (2026-12-22)

As §6, which replaces the first plan (an `Intent::Capture` through
portcullisd): workspaces have no manifest of their own to hold
`screen-capture` and no document channel, and forum-wm's capture socket
already names callers by the launch registry.

- forum-ctl: `FromCapture::Picture { width, height }` (appended, so older
  peers' encodings are unchanged), `WORKSPACE_PREFIX`.
- forum-wm: `Caller::workspace()`; `take::ask`/`finish` take a `Back` that
  hands a workspace's picture to its connection (`atrium-fdpass`, the
  frame and the descriptor in one `sendmsg`); without one a workspace's
  picture fails rather than go to portcullisd. `Asks` lifts a workspace's
  pause after `WORKSPACE_QUIET` (10 min); an app's still waits to be
  opened. Test `a_workspace_s_pause_ends_with_time_and_an_app_s_does_not`.
- portcullisd: the workspace manifest carries `screen-capture = true`;
  `screenshot` joins the workspace host tools. Workspaces made before
  this get the socket when next started.
- atrium-screenshot: `cli.rs` (arguments, the answer reader: bounded
  frame, exactly one answer, the descriptor only with `Picture`, Forum's
  words cleaned; the PNG; a new file unless `--force`) and
  `src/bin/screenshot.rs`. 4 more host tests.
- Not yet run in a VM. The VM run installs `screenshot` to the guest's
  `/usr/local/bin` before a workspace starts.

S4 review (report 897252fd1): no High. M1 the overlay said "the
screenshot command" though any program can ask: now "a program in
workspace NAME (persona)", the name bounded (test
`the_overlay_names_a_workspace_s_program_and_starts_with_nothing_chosen`).
M2 a workspace's overlay starts with nothing chosen and Take dim until
Screen (`capture::starts_chosen`). M3 screenshots are a workspace
setting, off by default (`Record.screenshots`, `WorkspaceSet.screenshots`,
`portcullis workspace set --screenshots on|off`, shown in `workspace
list`); the Workspaces app's switch and the bar's "Allow again" are still
to come. L1 the pause doubles, up to a day, reset by a Take. L2
`take::hand` is a pure rule, tested: a workspace's picture goes back on
its connection or nowhere, never to portcullisd.

S4 recheck (report 4aa5d109b): nothing open. Carried to the Workspaces
app's switch: turning a grant on through an app (screenshots, network,
hosts) should spend an APPROVE press, as Delete does; today only
launcher apps and the person's own uid may send `WorkspaceSet`.


### The VM check (2026-12-23)

`scripts/vm-screenshot-check.sh` (17 checks) PASSED 17/17 on run 4 (main
4f019eb2d, amd64 KVM guest; evidence
`~/atrium-vm/evidence/screenshot-2026-12-23-run4/` on girivs-ubuntu):
Print Screen, Alt+Print Screen and the Shift+Print Screen overlay's Take
(with its half-second hold-off and Cancel) each reach Screenshot in its own
jail, and with its system grant revoked portcullisd refuses the picture and
starts nothing. Runs 1 to 3 found: frescod gave forum-wm no press for
presses over app windows, so Print Screen over an app never fired (WM
subscribers now get `REAL_ELSEWHERE`, 997fa03ef); portcullisd mounted the
document channel only for apps that open file types, so the pictures it
handed over never arrived (`launch::receives_pictures`, 4082ee85b).
