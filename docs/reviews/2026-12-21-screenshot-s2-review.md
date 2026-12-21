# Screenshot S2 review: the overlay, the keys and DeliverPicture

Reviewed: `9f797e2ae` (portcullisd DeliverPicture) and `537246ed6`
(forum-wm overlay and keys, frescod Hud grant, grey list) on
`claude/project-thread-afs7tj` (screenshot.md §10 "S2"). Earlier:
[S0](2026-12-21-screenshot-s0-review.md), [S1](2026-12-21-screenshot-s1-review.md).

Tests run: portcullis-policy `pictures` 3/3 and forum-wm 102/102 pass. No VM run.

These parts are sound. The route reads the registry afresh, only
accepts the `org.atrium.forum-wm` *session* entry (an app installed
under that id is refused), and delivers only to the same person's
non-session instance whose installed manifest declares `screen-capture`.
The memfd must be sealed and exactly w*h*4 bytes, and its rights are
narrowed. The MIME type is one no opener knows. Hud is now granted only
to Forum. R-L2 is in place: the take checks `still_open` and the same
`Caller` before it delivers. Injected input mints no activation token,
so a press on the overlay must come from a real device.

## Medium

**S2-M1. Pictures cross personas.** personas.md §2 and decision 8 say
that crossing between personas (files, clipboard, sharing) is off by
default in both directions. S2 breaks that in two ways:
(a) Print Screen, Alt+Print and Shift+Print always go to Screenshot with
`persona: None` (Personal). A Print Screen while the person works in Work
puts Work windows in a Personal app, where they can be saved to Personal
files. (b) When an app's ask switches to Screen, every window on screen
is in the picture, including windows from other personas. The person
pressed Take, but personas.md doesn't treat a press as turning crossing
on. Its switch is the per-direction crossing setting. Fix:
for the person's own keys, send the picture to Screenshot in the persona
of the focused window (Alt+Print: that window's persona), and grey other
personas' windows unless crossing from them into that persona is on.
For an app's Screen picture, grey every window whose persona isn't the
asker's, again unless crossing is allowed. frescod already has each
surface's owner uid, and forum-wm can map uid to persona from the
registry it caches. Add a test with a Work window in a Personal app's
Screen picture.

**S2-M2. The grey list goes stale, and it is cut off when long.**
`grey_for` uses the `wm_enumerate` result from when the ask began, up to
60 s before the take. A toast or bar menu that appears while the overlay
is up isn't greyed, and those show other apps' content (the reason for
the list). Also, `.take(WM_CAPTURE_MAX_GREY)` silently drops anything
past 64, which fails open. Fix: enumerate again after the settle, right
before `take`. If there are more than the maximum, refuse the take
(or grey the whole bar area) rather than cut the list. Check that the
bar's and the shelf's popups (menus, a status item's dropdown) come out
as Chrome or Notification and not as Document, or add them by owner uid
(Forum's uids) rather than by role.

## Low

**S2-L1. The click guard counts a move onto Take made before the 500 ms
arm time.** `Guard::motion` sets `entered` at any time, and `press`
only checks the time of the press. So moving onto Take at 100 ms and
clicking at 550 ms passes. That isn't the spec text, and it isn't what
the note says ("the pointer must move onto Take after that"). Fix: only
count an entry at or after `shown + ARM_AFTER`, and test an entry at
100 ms followed by a press at 600 ms (refused).

**S2-L2. `Surface(id)` names no owner.** The take uses the surface id
from the start of the ask. If the asking app closes that window and the
id is handed to another app's window before the take, the picture shows
the other app's window, composed alone. The id counter makes this
unlikely, but an app can churn windows. Fix: send the expected owner uid
with `WmCaptureWhat::Surface`, and have frescod refuse when the id's
`owner_uid` differs.

**S2-L3. `DeliverPicture` carries no app id.** `still()` and `route()`
both resolve the uid, but at different moments. Pass the asker's app id
and persona in `DeliverPicture` and have `route` require them, so the
check and the delivery agree on who it is. A queued delivery (the
instance went away) starts a fresh instance of the same app and persona.
That stays with the same person and persona, so it's fine, but say so
in §3.2.

**S2-L4. Can anything go above the overlay?** Please confirm, with a
test if you can, that no app window, grabbing popup or full-screen
surface stacks above the Hud layer while the overlay is up, and that the
overlay gets pointer and keyboard input exclusively (the spec says it
takes keyboard focus; Escape is still to come).

## Answers to the questions asked

- **The 120 ms settle.** The overlay is `capture_excluded`, so if it is
  still drawn its rect comes out grey (full screen, for a Screen
  picture). That fails safe. A Window picture is composed alone, so the
  overlay is never in it. Instead of a fixed sleep, wait for frescod to
  confirm the destroy (the next `WindowClosed`, or a frame-count change)
  with 120 ms as the most you wait, so a slow frame doesn't hand back a
  grey picture.
- **Alt+Print with `focus_intent`.** It is fine for the person's own
  picture: the target is Screenshot, the press is a real key, and the
  window is composed alone. Apply M1 to it (that window's persona) and
  L2 (name the owner uid).

## Verdict

No High. M1 is a policy gap that personas.md forbids, so fix it before
this is on by default. M2 is small. The Lows can follow along with the
area drag, Escape and the bar flash.

## Recheck of `880241310`

forum-wm 103/103, portcullis-policy `pictures` 3/3 and fresco-scene-server
137/137 pass.

All findings are fixed: M1 (other personas are always grey, and Print
Screen goes to the focused window's persona), M2 (a fresh list in
`finish()`, refused past the cap), L1, L2 (`Surface(id, owner_uid)`), L3
(app and persona carried and matched), L4 (Hud above chrome, apps and
popups), and the settle.

New, Low:

- **R2-L1. Unknown owners in the person's own pictures.** In a
  Screenshot picture, `grey_for` keeps `Owner::Unknown` windows (uid 0,
  or a uid not in the registry). If a workspace or console window runs
  under a uid the registry doesn't list with a persona, a Work workspace
  would show in a picture going to Personal. Either make sure every
  window-owning uid is in the registry with its persona, or grey Unknown
  in all pictures and leave frescod's own uid-0 surfaces out by role.
- **R2-L2. A window can appear between the list and the frame.** The grey
  list is built from an enumerate just before `OP_WM_CAPTURE`, but the
  picture comes from the next frame, up to 1 s later. A toast or window
  that maps in that gap isn't greyed. That is a short window, so it's
  Low. Close it by having frescod refuse (or re-ask) when a surface that
  isn't in the enumerate forum-wm sent (pass its generation counter, or
  the set of ids) shows in the captured frame. Alternatively, send the
  allowed owner uids instead of the ids to grey, so frescod greys
  everything else.
- Toasts stay above the Hud. They can cover Take but can't trigger a
  take, and they are greyed in an app's picture, so this is fine.

Verdict: Screenshot S0 to S2 are clear of High and Medium findings.

## Recheck of `e40a831a9`

R2-L1 and R2-L2 are fixed. The capture now sends an allow list, so frescod
greys every client window it isn't told to keep, including one that maps
after forum-wm looks. That fails closed. Unknown owners are grey,
except for toasts in the person's own pictures.

Two small notes, both Low:

- `keep_for` keeps every `Background` window whoever owns it. That's fine
  as long as frescod grants Background only to Forum, as it now does for
  Hud. If an app can claim Background (a wallpaper app from another
  persona), check the owner's persona as for any other window.
- In the person's own picture, toasts with an Unknown owner (Praeco's)
  are kept. A toast about a Work app would show in a picture going to
  Personal. Grey toasts whose source persona isn't the target's, if
  Praeco can tell frescod which persona a toast came from. Otherwise
  state it in §2.
