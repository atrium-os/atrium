# Screenshot S4 review: the `screenshot` command and workspaces

Reviewed: `fc68f4303` on `claude/project-thread-afs7tj` (screenshot.md §6,
§10 "S4"). Earlier: [S0](2026-12-21-screenshot-s0-review.md) to
[S3](2026-12-21-screenshot-s3-review.md).

Tests: atrium-screenshot lib 11 and window 4, and forum-wm 104, all pass.

The premise is the one the design review used (SM-H1, PW-H1): a workspace
runs arbitrary code, such as a dependency's install script or a build, so
the caller is untrusted. The picture still needs the person's press, and
it comes back only on the asking connection. Other personas' windows,
toasts and the bar are grey (`For::App`). The CLI is sound: the answer
reader is bounded at 4 KiB and takes exactly one frame, a descriptor is
accepted only with `Picture`, the Denied words are cleaned, it uses
`create_new` unless `--force` is given, and it has a read timeout.

No High.

## Medium

**S4-M1. The overlay says who asked, but it can't know that.** The label
reads "Take for the screenshot command in workspace NAME". But any
process in the workspace can connect to `forum-capture/` and send `Ask`.
Forum knows the workspace, not the program. Overlay wording is the
consent (SS-M1), so it must claim only what Forum knows. Fix: "Take for
a program in workspace NAME", with the workspace's persona as for apps
(`NAME (Work)`). Bound the name's length in the label, and add a test.

**S4-M2. A workspace ask starts on the whole screen.** A workspace has no
window, so `window_of` finds nothing and the overlay starts on Screen,
with Take armed after 500 ms. For an app, the default is its own window.
For a workspace, the default is everything the person has open in that
persona. This is the case where an ask the person didn't start (a
background script) is likeliest, and where saying yes by habit costs the
most. Fix: for a workspace ask, start with nothing chosen and Take
disabled until the person presses Screen (or, once it exists, draws an
Area). That is one extra deliberate press, which re-arms the guard. The
person running `screenshot` themselves loses half a second.

**S4-M3. On by default in every workspace.** You asked about this. My
reading of least privilege, and of the premise above: off by default,
with a per-workspace switch (`workspace set NAME screenshots on`, and the
same switch in the workspace's settings in Curia). The first time
`screenshot` runs where it's off, it says how to turn it on. The person
then decides once for that workspace, which is cheaper than refusing a
stray overlay every ten minutes, and CLI parity holds. If you keep it on
by default, M1, M2 and L1 together become the defence. Then put the
choice to Shankar in the HANDOFF row, since it is a product default.

## Low

**S4-L1. The workspace pause should grow.** Two overlays every ten
minutes, forever, is a steady nag from code that runs as long as the
workspace does. Make the pause double after each new pair of Cancels
(10 min, 20, 40, and so on up to a day). Reset it on a Take. Have the
bar's "paused" item offer "Allow again", so the person can lift it
early.

**S4-L2. `Taken` on a workspace connection.** The CLI refuses `Taken`
("sent somewhere else"), which is correct. Also make sure forum-wm can
never answer a workspace caller with `Taken`. When there is no `Back`,
it Fails, and there should be a test for that path.

## Answers to the questions asked

- **The socket in every workspace by default:** see M3. I'd make it a
  setting, off by default.
- **Terminal's empty-jail tab needs no capture:** yes, that matches my
  reading. That tab has no workspace identity to name on the overlay,
  and the person has Print Screen and Shift+Print. The command there
  should fail with a clear line ("screenshot needs a workspace; use
  Print Screen"), not a socket error.

## Recheck of `9b7a0e619`

M1, M2, M3, L1 and L2 are fixed as described. The label is honest and
bounded, Take stays dim until a choice is made, the feature is off by
default with `portcullis workspace set --screenshots`, the pause doubles
up to a day and resets on Take, and `take::hand` never routes a
workspace to Portcullis. Workspace uids can't send `WorkspaceSet`.

One Low remains, and it predates this change: `WorkspaceSet` changes
grants (`network`, `hosts`, now `screenshots`) without a press, while
`WorkspaceDelete` spends an APPROVE press. The callers are limited to
launcher apps and the person's own unregistered uid, so turning a grant
on is not open to hostile code today. But for a grant, the app path
should spend a press, as Delete does. Leave it for the Workspaces app
switch, and add it to that row.
