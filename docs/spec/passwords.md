# Passwords (`arca-passwords`, `org.atrium.passwords`)

> **Status.** Proposal, 2026-12-21, for review. Item 6 of the everyday-apps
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
  account name, the password, the sites it is for), **Delete**.
- **New** (with "Use a strong password"), and **Passkeys** as a second tab
  with a list and Delete.
- `arca-pass` (§6) does the same from a terminal.

## 2. The rules this must keep

| Rule | How |
|---|---|
| Apps use secrets, never read them (arca.md §1) | Passwords is part of Arca, not an ordinary app: its own uid `_arca-pw`, known to arcad by uid like `_arca-ui`. No other uid gets the new ops. |
| Least authority inside Arca | `_arca-pw` gets only the ops in §3. It is not the fill consumer (`FILL` stays `_arca-ui`'s), can't redeem handles for an app, and gets no courier, Wi-Fi, VPN or mail ops. A bug in the list window can't fill a field. |
| A value leaves Arca only after a presence check | Show and Copy are verify-each-use (arca.md §6.2): a Sigillum or Vestibulum check for that item, once per item and press, with the item named in the sheet. |
| A press for every change | Edit, Delete, Show and Copy spend a frescod activation token for a press in the Passwords window. |
| Persona keys | The list and every op are for the caller's own session and the persona the window was opened in. A locked persona shows "Locked". |
| Data at rest | Nothing new: items stay in Arca's store in the persona's key group. The window keeps nothing on disk. |
| Memory | Values live only in mlocked buffers, zeroed on hide, lock, suspend and after 30 s of being shown. Shown text is drawn as glyph rects from an mlocked buffer and never becomes a `String` (as arca-ui's field does). |

## 3. The system interface: arcad ops (0x100..0x10F, `_arca-pw` only)

| Op | Request | Reply |
|---|---|---|
| `PW_LIST 0x100` | persona | up to 4096 items: `{ id, kind, recipients: [origin or app id] (≤ 16), account (≤ 255 bytes), created, last_used, flags: reused, weak }` |
| `PW_REVEAL 0x101` | id, token | the value, framed in locked memory, after the verify sheet passes |
| `PW_SET 0x102` | id or new, account, recipients, value handle (`U_HOLD`) or generate, token | id |
| `PW_DELETE 0x103` | id, token | ok |
| `PW_PASSKEYS 0x104` | persona | passkey metadata from Sigillum's list (`P_LIST`), never key material |
| `PW_DELETE_PASSKEY 0x105` | id, token | ok |

- `reused` and `weak` are worked out inside arcad (equal values compared
  by keyed hash; a weak test on length and character classes), so the
  window never needs every value to flag them.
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
marked `capture_excluded` (screenshot.md §3.3).

## 6. The command

```
arca-pass list [--json] [--persona P]
arca-pass show ITEM               # verify sheet, then prints the value once
arca-pass new --site ORIGIN --account NAME [--generate]
arca-pass delete ITEM
```

`arca-pass` asks arcad through portcullisd's OSC 7770 path
(background-apps.md §5a): portcullisd builds the words, the system confirm
sheet takes the press, and for `show` the verify sheet follows. `list` is
a read for workspace and console uids only. `delete` only takes something
away, so it needs no confirm sheet; it is logged.

## 7. Build steps and checks

| Step | What | Check |
|---|---|---|
| P1 | `_arca-pw` uid, the `PW_*` ops, audit lines | arcad tests on a socket: `_arca-ui` and an app get `DENIED` for every `PW_*`; `_arca-pw` gets `DENIED` for `FILL`/`U_HANDLE`; reveal without a passed verify is refused; another persona's items never listed; a positive control for `reused` |
| P2 | the window | host tests on the state machine (shown value zeroed after 30 s and on hide; delete needs the press); VM screenshot with the value shown as rects |
| P3 | `arca-pass` | VM: `show` brings up both sheets; `list --json` matches the window |
| P4 | Tabula `sensitive` and Copy | VM: a copied password is gone from history and from paste after 60 s |

## 8. Questions for review

1. A separate `_arca-pw` uid, or a window in `_arca-ui`? Recommended:
   separate, for the least-authority row in §2.
2. Should `arca-pass show` print a password to a terminal at all, where
   scrollback keeps it? Recommended: yes, after both sheets, with
   `--copy` as the better path once §4 is in.
3. Import and export (CSV from other managers) are left out: import means
   parsing untrusted files into the secret store, and export writes every
   secret in the clear. Later, import in a jailed parser with no secrets
   that only hands values to arcad, and export only as an encrypted file.
