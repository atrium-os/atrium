# Passwords (`arca-passwords`, `org.atrium.passwords`)

> **Status.** Proposal, 2026-12-21; design review taken in (§9). Item 6 of the everyday-apps
> list (image-viewer.md §8). Nothing is built. It needs a new system
> interface: arcad lets the fill chip list a parent app's accounts
> (`U_ACCOUNTS`) and redeem handles, but nothing lists every saved item,
> reveals one, edits or deletes it (arca.md §4.2 names a trusted UI that
> "lists, edits, reveals with user verification"; arca-autofill.md §9.1 lists
> reveal as not built).

## 1. What people get

- A list of saved sign-ins for the current persona: site or app, account
  name, when it was saved and last used, and a flag for reused or weak
  passwords. It can be searched and sorted.
- For each: **Show** and **Copy** (after a presence check), **Edit** (the
  account name, the password, the sites it is for), **Delete**. A deleted
  item goes to **Recently deleted** for 30 days, where it can be put back.
- **New** (with "Use a strong password"), and **Passkeys** as a second tab
  with a list and Delete.
- `arca-pass` (§6) does the same from a terminal.

## 2. The rules this must keep

| Rule | How |
|---|---|
| Apps use secrets, never read them (arca.md §1) | Passwords is part of Arca, not an ordinary app: its own uid `_arca-pw`, known to arcad by uid like `_arca-ui`. No other uid gets the new ops. |
| Least authority inside Arca | `_arca-pw` gets only the ops in §3. It is not the fill consumer (`FILL` stays `_arca-ui`'s), can't redeem handles for an app, and gets no courier, Wi-Fi, VPN or mail ops. A bug in the list window can't fill a field. |
| A value leaves Arca only after a presence check | Show and Copy are verify-each-use (arca.md §6.2): a Sigillum or Vestibulum check for that item, once per item and press, with the item named in the sheet. |
| A press for every change | Reads (Show, Copy) spend a frescod activation token for a press in the Passwords window. Changes that could lose or leak a secret don't rest on that window's press: Delete takes a confirm sheet that Arca itself draws, naming the item, and changing or adding a site on an existing item takes the same verify-each-use as Show, with the sheet naming the old and new sites (a new site is a way to fill the password somewhere else). |
| Persona keys | arcad takes the persona from the connection (the instance portcullisd launched and its key group), never from the request. A locked persona shows "Locked". |
| Data at rest | Nothing new: items stay in Arca's store in the persona's key group. The window keeps nothing on disk. |
| Memory | Values live only in mlocked buffers, zeroed on hide, lock, suspend and after 30 s of being shown. Shown text is drawn as glyph rects from an mlocked buffer and never becomes a `String` (as arca-ui's field does). |

## 3. The system interface: arcad ops (0x100..0x10F, `_arca-pw` only)

| Op | Request | Reply |
|---|---|---|
| `PW_LIST 0x100` | (the connection's persona) | up to 4096 items, with `truncated` past that: `{ id, kind, recipients: [origin or app id] (≤ 16), account (≤ 255 bytes), created, last_used, flags: reused }` |
| `PW_REVEAL 0x101` | id, token | the value, framed in locked memory, after the verify sheet passes |
| `PW_SET 0x102` | id or new, account, recipients, value handle (`U_HOLD`) or generate, token | id; for an existing item, a changed or added recipient first passes the verify sheet naming old and new sites |
| `PW_DELETE 0x103` | id | ok, after Arca's own confirm sheet; the item moves to Recently deleted |
| `PW_DELETED 0x106` | (the connection's persona) | Recently deleted items, same shape as `PW_LIST` |
| `PW_RESTORE 0x107` | id, token | ok |
| `PW_PASSKEYS 0x104` | (the connection's persona) | passkey metadata from Sigillum's list (`P_LIST`), never key material |
| `PW_DELETE_PASSKEY 0x105` | id | ok, after Arca's own confirm sheet |

- `reused` is worked out inside arcad (equal values compared by keyed
  hash), so the window never needs every value to flag it. A "weak" flag
  is left out until there is a real strength estimate (a zxcvbn-style one
  with a permissive licence); length and character classes get it wrong.
- Recently deleted items stay in the persona's key group and are erased
  after 30 days.
- Recipients are checked as they are for saving (arca-autofill.md §5): an
  `https` origin, no public suffix, or a signed app id.
- Every op is logged in Arca's audit log (arca.md §10) with the item id,
  never the value.

## 4. Copy

Copy puts the value in Tabula as `text/plain` marked `sensitive`: kept out
of clipboard history and the share sheet, and cleared after 60 s or on the
next copy. This needs a `sensitive` flag in Tabula's `SET` (tabula.md §3),
which Tabula keeps as it is and only uses for history and expiry.
Recommended in §8 to ship Copy after Show, once that flag is in.

## 5. The window

`atrium-chrome` HeaderBar (AppMark `PASSWORD`, capsule tabs Sign-ins /
Passkeys, search, palette), a list with an inspector (`InspectorShell`) for
the selected item, StatusBar with the count and "N reused". New is the one
accent button; Delete is destructive with a confirm band. The window is
marked `capture_excluded` (screenshot.md §3.3). A shown value is glyph
rects in frescod's scene, so the person's own Fenestra viewer shows it as
the screen does.

## 6. The command

```
arca-pass list [--json]
arca-pass show ITEM               # the value is shown in the verify sheet; nothing printed
arca-pass copy ITEM               # once §4 is in: verify sheet, then Tabula (sensitive)
arca-pass new --site ORIGIN --account NAME [--generate]
arca-pass delete ITEM
```

A workspace or console uid runs arbitrary code, so the command is treated
as an untrusted caller that belongs to the person. It asks arcad through
portcullisd's OSC 7770 path (background-apps.md §5a): portcullisd builds
the words, the system confirm sheet takes the press.

- `list` takes the confirm sheet ("A terminal in workspace W wants the list
  of your sign-ins"): sites and accounts are what a phishing script wants.
- `show` puts the value in the verify sheet itself (a system surface,
  `capture_excluded`) and prints nothing, so neither the program that
  asked nor Stoa's scrollback gets it. `copy` is the scripted path.
- `delete` takes the confirm sheet naming the item, as the window's Delete
  does, and moves it to Recently deleted.
- The persona is the terminal's own; there is no `--persona`.

## 7. Build steps and checks

| Step | What | Check |
|---|---|---|
| P1 | `_arca-pw` uid, the `PW_*` ops, Recently deleted, audit lines | arcad tests on a socket: `_arca-ui` and an app get `DENIED` for every `PW_*`; `_arca-pw` gets `DENIED` for `FILL`/`U_HANDLE`; reveal, and a recipient change, without a passed verify are refused; delete without Arca's confirm is refused; a deleted item restores and is gone after 30 days; a connection for one persona never lists another's; a positive control for `reused` |
| P2 | the window | host tests on the state machine (shown value zeroed after 30 s and on hide; delete needs the press); VM screenshot with the value shown as rects |
| P3 | `arca-pass` | VM: `list` and `delete` bring up the confirm sheet; `show` shows the value only in the verify sheet and prints nothing; `list --json` matches the window |
| P4 | Tabula `sensitive` and Copy | VM: a copied password is gone from history and from paste after 60 s |

## 8. Questions for Shankar

1. A separate `_arca-pw` uid, or a window in `_arca-ui`? Recommended, and
   the reviewer agrees: separate, for the least-authority row in §2.
2. Import and export (CSV from other managers) are left out: import means
   parsing untrusted files into the secret store, and export writes every
   secret in the clear. Recommended, and the reviewer agrees: later,
   import in a jailed parser with no secrets that hands values to arcad
   one at a time, and export only as an encrypted file.

## 9. Design review taken in (2026-12-21)

Review: docs/reviews/2026-12-21-screenshot-monitor-passwords-design-review.md
(on the reviewer's branch).

| Finding | Change |
|---|---|
| PW-H1 `delete` with no press | Arca's own confirm sheet for window and command; Recently deleted for 30 days (§2, §3, §6) |
| PW-M1 `list` with no press | the confirm sheet for `list` (§6) |
| PW-M2 `show` to stdout | shown in the verify sheet, nothing printed; `copy` for scripts (§6) |
| PW-M3 recipient change bypasses verify | verify-each-use naming old and new sites (§2, §3) |
| PW-M4 persona from the request | from the connection; no `--persona` (§2, §3, §6) |
| PW-L1 a token per press, not per op | deletes and recipient changes no longer rest on the window's press (§2) |
| PW-L2 glyphs over Fenestra | said: the person's own viewer shows what the screen shows (§5) |
| PW-L3 weak flag | dropped until a real estimate (§3) |
| PW-L4, PW-L5 | agreed (§8) |
