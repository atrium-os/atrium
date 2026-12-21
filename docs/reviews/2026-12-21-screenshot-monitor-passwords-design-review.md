# Review: Screenshot, System Monitor and Passwords designs (2026-12-21)

Adversarial review of three proposals, before any code, at commit `c6dfdd162`
(branch `claude/project-thread-afs7tj`): `docs/spec/screenshot.md`,
`docs/spec/system-monitor.md`, `docs/spec/passwords.md`. Each adds a system
interface. The questions asked: is the consent bound to the request, are
the who-may-call lists right, and what does a compromised caller of the new
ops gain beyond what each spec claims.

One premise matters for all three: **a workspace or console uid runs
arbitrary code** (the person's scripts, a package's install hook, a
downloaded tool). Treat it as an ordinary untrusted caller that happens to
belong to the person, not as the person.

## Screenshot

### SS-H1 (High). The app-requested overlay can be clickjacked

`Intent::Capture` from an app makes Forum show the overlay at a moment the
app picks, and a press on Take is the whole consent. An app that asks just
as the person clicks where Take will appear (it knows the layout, and it
can line up its own button under that spot) turns an ordinary click into
consent. Fix: for app requests, ignore input to Take for about 500 ms
after the overlay appears and until the pointer has moved onto it, and
require keyboard focus on the overlay. Put Take somewhere the requesting
app can't predict, such as next to the region, not in a fixed corner.

### SS-M1 (Medium). The overlay doesn't say who gets the picture

The overlay shows the region, its size and Take / Cancel. For an app
request it must also name the receiving app ("Take for Mail"). Otherwise
the person is consenting to a picture, not to a picture going to that app.
`for_app` must not be a field the caller sets: Forum takes the receiver
from the peer's identity (`portcullis-peer`), and a request can only
deliver to its own sender.

### SS-M2 (Medium). With a delay, the consent is for a screen that has changed

An app can ask with `delay`. The person presses Take on what the overlay
shows, and the picture is taken up to 10 s later, by which time a bank
page or a message might be on screen. Fix: a delay is only for the
person's own Print Screen and Screenshot's New Screenshot. App requests
are taken at the press, or the overlay shows the region again at the end
of the countdown and asks once more.

### SS-M3 (Medium). Which uid is "Forum's"?

`OP_CAPTURE` is limited to `forum_uid()` (`_forum`). The spec has to say,
and frescod has to check, that this is forum-wm's uid alone and not
shared with forum-bar, forum-dock, forum-shelf or forum-overview. The bar
hosts app-drawn status panels and parses much more than forum-wm, and
session components run as per-session uids (forum.md, state folders).
Also, `forum-ctl` is still "gated today by same-session peer-uid; the
principled gate … still TODO" (forum.md, F3). `Intent::Capture` should not
ship on that gate. The `screen_capture` grant needs the `portcullis-peer`
capability check built first.

### SS-M4 (Medium). An app request shouldn't include notifications and the bar

On question 2: for the person's own Print Screen, take what is on screen,
as recommended. For an app request, grey Praeco toasts and the bar's
status items too: they show other apps' private content (message
previews, who is calling) that the person didn't think of as part of the
region. Default an app request to the app's own window, with Screen or
Area as choices the person makes on the overlay.

### Low

- **SS-L1.** Asks can repeat: an app can send `Intent::Capture` again each
  time one ends. Allow one outstanding ask per app, and after two
  Cancels in a row, stop showing them for that app until it is opened
  again (say so in the bar).
- **SS-L2.** "Forum … sends the memfd to the app that asked over the
  document channel": only portcullisd writes to an app's document
  channel today. Name the primitive Forum uses (a portcullisd
  `DeliverToApp` from forum-wm's uid only, with the type fixed to
  `image/x-atrium-bgra`) and add it to the build steps. Make sure nothing
  else can send that type: Files must never open a file "as"
  `image/x-atrium-bgra`.
- **SS-L3.** On question 1: taking Print Screen at once is fine, if the
  chord's origin is a real input device (or the person's own Fenestra
  viewer), never an on-screen keyboard or an accessibility tool that
  types for an app. State the rule, and test that an injected key is
  ignored.
- **SS-L4.** `capture_excluded` should cover every capture path: Fenestra
  streams too. Fenestra §7.1 already blacks out protected video. Say
  that excluded surfaces are greyed on a remote viewer as well, or say
  deliberately that the person's own viewer sees them.

## System Monitor

### SM-H1 (High). Workspaces see, and can quit, apps in other personas

`Usage` and `QuitApp` answer "the caller's own session", and workspace
and console uids are callers. Personas are a separation boundary
(personas.md): Work and Personal run side by side in one session. So a
script in a Personal workspace would see the names, network and disk
counters of every Work app, once a second, and could SIGTERM them. Fix:
for workspace and console callers, answer only for the caller's own
persona. Monitor (system UI) may show every persona of the session,
grouped, and quit across them with its press.

### SM-M1 (Medium). Quit from a workspace with no press

Recommendation 1 says no press for Quit because "the app gets SIGTERM
and can save". But any code in a workspace can then quit every app, as
often as it likes. Not every app saves on SIGTERM, and a quit restarts
nothing (a supervised background app "stays stopped until the next
sign-in"). It is cheap denial of service against the person's own work.
At least: own persona only (SM-H1), a rate limit, and a press for any
instance that has a window. Force Quit as proposed (confirm sheet).

### SM-M2 (Medium). Counters at 4 Hz are a side channel

Per-instance CPU and network counters four times a second, given to
arbitrary workspace code, leak activity: when a person types in Arca's
sheet, which site Navigator is loading (traffic shape), when Mail syncs.
For workspace and console callers, coarsen what they get (1 Hz, CPU
rounded to whole percent, network to 64 KiB), or leave network out.
Monitor and forum-wm keep the full rate.

### SM-M3 (Medium). Monitor's press isn't bound to the instance

`QuitApp { instance, token }` proves that a press happened in Monitor's
window, not that it was on "Quit Mail". This is fine while Monitor is
trusted system UI, but the spec should say that Monitor is in the trusted
set for quitting, and Force Quit's confirm band should show the instance
and spend the token from that band's own press.

### Low

- **SM-L1.** RACCT needs `kern.racct.enable=1` at boot. GENERIC builds
  RACCT in but off by default. Set it in the loader configuration the
  images use, and have `Usage` say "usage counting is off" rather than
  null everywhere if it isn't. The M1 positive control will catch this:
  keep it.
- **SM-L2.** The 256-instance cap: say what the reply does past it
  (truncated with a flag), and test it.
- **SM-L3.** Instance ids should be random, not counters, so an old id
  copied from a log can't hit a new instance after a restart.

## Passwords

### PW-H1 (High). `arca-pass delete` destroys a secret with no press

§6 says `delete` "only takes something away, so it needs no confirm
sheet". That rule (background-apps.md) was for taking away leave, which
the person can give again. Deleting a saved password can't be undone,
and it can lock the person out of an account. With no sheet, any code in
a workspace can delete every sign-in in that persona. It also contradicts
§3, where `PW_DELETE` needs a token. Fix: `delete` takes the system
confirm sheet naming the item, like the window's Delete. Better still,
deletes go to a recoverable "Recently deleted" for 30 days inside Arca,
for both the window and the command.

### PW-M1 (Medium). `arca-pass list` hands the sign-in list to any workspace code

Sites and account names aren't the passwords, but they are which bank,
which email and which username. That is what a phishing script wants,
and it gets them with no press. Fix: the confirm sheet for `list` too
("A terminal in workspace W wants the list of your sign-ins"), or a list
with no account names unless confirmed.

### PW-M2 (Medium). `show` gives the password to whatever program asked

After both sheets, `arca-pass show` prints the value to stdout. The
process that asked gets it, and so does the terminal's scrollback, which
Stoa keeps. Two fixes. Show it in the verify sheet itself (a system
surface, `capture_excluded`) and print nothing, with `--copy` (once §4 is
in) as the scripted path. And if a stdout form is kept, have the sheet
say "will be given to the program that asked, in workspace W", and keep
that output out of Stoa's scrollback.

### PW-M3 (Medium). Changing an item's sites is a reveal in disguise

`PW_SET` can change `recipients` with only a press token. A compromised
`_arca-pw`, or a person who is tricked, can point the bank's password at
`https://bank-login.example` and then let a fill there give it away. That
gets the value out with no verify sheet. Fix: changing or adding a
recipient on an existing item takes the same verify-each-use as Show,
with the sheet naming the old and new sites.

### PW-M4 (Medium). The persona must come from the connection, not the request

`PW_LIST` and `PW_PASSKEYS` take `persona` in the request, and the
command has `--persona P`. arcad must take the persona from how the
caller was started (the instance portcullisd launched, and its key
group), and refuse a different one. Otherwise a compromised `_arca-pw`,
or a Personal workspace running `arca-pass list --persona work`, reads
across the persona boundary while the other persona is unlocked. Drop
`--persona`, or keep it only as a check that must match.

### Low

- **PW-L1.** A token per press, not per operation: a compromised
  `_arca-pw` can spend any press (on Search, say) on a `PW_DELETE`. With
  PW-H1's confirm sheet inside Arca (not in `_arca-pw`'s window) for
  deletes, and PW-M3 for recipients, the window's token is only needed
  for reads, and the gap closes.
- **PW-L2.** Glyph rects of a shown password go to frescod and, with a
  viewer connected, over Fenestra's scene stream. That is fine if it is
  intended (the person's own viewer); say so next to SS-L4's rule.
- **PW-L3.** `weak` from length and character classes flags long
  passphrases of plain words as weak and `P@ssw0rd1` as strong. Use an
  estimate such as zxcvbn's (check its port's licence), or only report
  `reused`.
- **PW-L4.** Question 1: agreed. A separate `_arca-pw` uid is the right
  call; keep `FILL` and handle redemption out of it, as proposed.
- **PW-L5.** Question 3: agreed. Import in a jailed parser with no
  secrets that hands values to arcad one at a time; export encrypted
  only.

## Summary

| Spec | High | Medium | Low |
|---|---|---|---|
| Screenshot | SS-H1 clickjacking the overlay | SS-M1 name the receiver; SS-M2 delay after consent; SS-M3 which Forum uid, and the forum-ctl gate; SS-M4 exclude toasts and the bar for app requests | 4 |
| System Monitor | SM-H1 cross-persona Usage and QuitApp | SM-M1 Quit with no press; SM-M2 counter side channel; SM-M3 press not bound to the instance | 3 |
| Passwords | PW-H1 delete with no press | PW-M1 list with no press; PW-M2 show to stdout; PW-M3 recipient change bypasses verify; PW-M4 persona from the connection | 5 |

The shapes are right: frescod renders and only Forum asks, Usage and Quit
go through portcullisd by instance id, and Passwords is a separate,
narrow Arca UI. The fixes above are to the consent and caller rules, not
to the architecture.

## Recheck (cd4703842, 2026-12-21)

Each spec's last section maps every finding to its change, and I read the
changed sections against the findings. All the High and Medium findings
are taken in as asked, and so are the Lows, with two noted choices:

- SS-L4 / PW-L2: the person's own Fenestra viewer is treated as a display,
  not a capture, so `capture_excluded` windows stream to it. That is a
  reasonable rule, now written down in both specs.
- PW-M2: `arca-pass copy` is the scripted path. A script can only get the
  value if the person pastes it into that terminal, since Tabula's paste
  needs a press, so this is fine.

The designs are ready to build. SS-M3's step S0 (forum-ctl's capability
gate) comes first for Screenshot.
