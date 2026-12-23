# Passwords (`arca-passwords`, `org.atrium.passwords`)

> **Status.** Accepted 2026-12-21; P1 (arcad) built, §10. Item 6 of the everyday-apps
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

## 10. As built: P1, arcad (2026-12-21, branch claude/project-thread-afs7tj)

Not yet run on a guest.

**Who.** Passwords is a launched app (`org.atrium.passwords`). arcad
labels it `Label::Passwords { user, persona }` when its registry
publisher and app id match `ARCA_PASSWORDS` (set in root's rc.conf, in
the `app_id publisher-hex` form of `ARCA_WEB_BROKER`) and the system
policy grants its installed manifest
(`portcullis_policy::installed_by_system`, shared with portcullisd). An
app with that name and key but no system grant is `Unknown`. A
system-granted app has no console, so nothing else runs as its uid. This
replaces the fixed `_arca-pw` uid of §2: a fixed uid can't tell people or
personas apart, while the registry can, for every connection. It keeps
§2's point, a uid apart from `_arca-ui`. The label gets only
`PW_*` (0x100..0x10F): no app ops, no `U_*`, no fill, no handle redeem
(tested).

**What.** A sign-in is a `Kind::Password` item for an `https` site in
the web couriers' Arca persona (`web`), or for an app in the main
persona. That is where Navigator and the credential field save them. Arca
doesn't keep sign-ins per Atrium persona yet, so they all belong to
Personal; a Passwords instance in another persona gets `UNSUPPORTED`. On
the wire a recipient is text: `https://host[:port]` (not a public suffix)
or `app:<publisher hex>/<app id>`. One item has one recipient, which is
the store's model. There is no `last_used` yet; the list carries
`updated`.

**The sheet.** Show, a new site for an existing sign-in, Delete, Put Back
and passkey Delete each answer `NEEDS_VERIFICATION`. The connection then
asks Sigillum's `VERIFY_USER` with words arcad writes from the store
("Show the password of “ana” for https://mail.example.com"; "Use the
password of “ana” for NEW instead of OLD"; "Delete the sign-in …"; "Put
back the sign-in …"). Only that one request is re-run with the yes; the
next request, for the same item or another, asks again. That sheet is
Arca's own confirm for deletes, so no frescod press token travels. List,
New and changing the password or account on the same site take no sheet.

**Recently deleted.** Delete moves the item, keeping its id, to
`Recipient::Service("arca-deleted")` in the same persona (so it stays in
that persona's key group). The scope keeps the time and the original
recipient and scope. No app, courier or fill path names that recipient,
`ARCA_SERVICES` refuses the name, and every handle to the item is dropped,
so a courier filling it fails at once (tested). Put Back moves it to the
original recipient. `arca_store::Store::rehome` writes the new sealing
first and then drops the old. If a crash leaves the id in both group
files, opening the store keeps the higher version and rewrites the other
file, so the item is always in exactly one place (tested by restoring the
old file). Items deleted 30 days ago are erased, sealed record and all, at
every `PW_*` call and at `V_UNLOCK`.

**Reused.** For each list, arcad makes a random 32-byte key in locked
memory and hashes every value it can open (not verify-each-use items)
with it. Values are dropped (zeroed) as soon as they are hashed. Only the
`REUSED` flag leaves arcad.

Tests: `arcad/tests/passwords.rs` (9) and `arca-store/tests/rehome.rs`
(2). Positive controls: a reveal or delete without the sheet fails three
tests, and a reused check that never matches fails the reused test.

### 10.1 Review of the P1 plan taken in

Review: docs/reviews/2026-12-21-passwords-p1-plan-review.md.

| Condition | Built |
|---|---|
| label needs the system grant, not only the name and key; test | `PasswordsApp::granted`; `the_label_needs_the_system_grant_as_well_as_the_name_and_key` |
| `arca-pass` in a workspace must not get the label | it doesn't: a workspace uid has no publisher, so it is `Unknown` to arcad; P3 goes through portcullisd's sheet (§6) |
| arcad writes the sheet's words; one verify, one request | `passwords_prompt` from the store; `show_waits_for_the_sheet_and_the_sheet_is_for_that_item_only` |
| Put Back is a recipient change: sheet | yes |
| revoke what names the item at delete; courier test | handles dropped, item moved; `delete_stops_the_courier_at_once_and_put_back_brings_it_back` |
| `rehome` exactly one copy after a crash | same id, higher version wins at load; `a_move_cut_short_leaves_the_item_in_one_place` |
| purge drops the sealed record | `Store::delete` rewrites or removes the group file |
| reused: random key, within the persona, flag only, values wiped | a key per answer, per person's sign-ins |

### 10.2 P1 review taken in

Review: docs/reviews/2026-12-21-passwords-p1-review.md (no High).

| Finding | Built |
|---|---|
| M1 an app's server copies (`KEEP_FOR`, `GRANTED`) hidden, so a delete left the password usable | they are listed: `Kind::Password` items for any endpoint in an app's Arca persona (`app-` + 32 hex), shown as `imaps://host:993` with the `APP_SERVER` flag, counted for reused, deleted to and put back from Recently deleted like sign-ins. They never move to another recipient. The window says the app keeps it for its server. `an_apps_server_passwords_are_listed_and_a_delete_reaches_them` |
| M2 the move sheet showed the request's `to` | the sheet names `to` only as arcad spells it after `parse_recipient`, and there is no sheet (and the request is refused) if it doesn't parse. All sheet text drops control and direction-changing characters. `the_sheets_words_are_arcads_own` |
| M3 a new value overwrote the old with no copy | the old value goes to Recently deleted first, as its own item (same site and account); Put Back brings it back as a second sign-in. `a_new_password_keeps_the_old_one_in_recently_deleted` |
| L1 duplicate recovery trusted the clear version | the copy kept must open (its AEAD binds the version) before the other is dropped; otherwise loading fails `Corrupt` and nothing on disk changes. `a_forged_higher_copy_destroys_nothing` |
| L2 a full Recently deleted stopped Delete | it keeps one group's worth (1024) per Arca persona and class; one more lets the oldest go for good. `a_full_recently_deleted_lets_the_oldest_go` |
| L3 account change on a verify-each-use item without the person | any change to a verify-each-use item asks ("Change the sign-in …"); a move with a new account or value is one sealing (`Store::rehome_with`). `any_change_to_a_verify_each_use_sign_in_waits_for_the_sheet` |
| L4 Personal sees every persona's sign-ins | on the Arca HANDOFF row as an open persona item |

| Recheck R-M1: an unverified overwrite could evict from a full Recently deleted, 1024 times over | only a verified op erases: an overwrite whose copy would push the oldest out answers `NEEDS_VERIFICATION`, and the sheet says so ("… Recently deleted is full, so the oldest item in it is erased"). Only the first previous value of an item is kept within the 30 days (the copy's scope names the item it came from). `unverified_overwrites_never_erase_anything` |
| (found while building P2) a list longer than one 64 KiB frame made `write_reply` fail and drop the connection | `PW_LIST`, `PW_DELETED` and `PW_PASSKEYS` take an optional `u32 start` and answer one page that fits a frame, oldest first, with `u8 more` (passkeys gained that byte). `long_lists_come_in_pages_that_fit_a_frame` |

Positive controls: undoing each fix fails its test (eight mutants, one
failure each; the L1 mutant fails the rehome test).

## 11. As built: P2, the window (2026-12-22, branch claude/project-thread-afs7tj)

`arca/arca-passwords/` (`org.atrium.passwords`; manifest: graphics and
`arca` only, no network; `scripts/passwords-bundle.sh` installs it, grants
it `--system`, checks the grant's hash and says what to give arcad in
`ARCA_PASSWORDS`).

- **The window.** HeaderBar with AppMark `PASSWORD`, capsule tabs Sign-ins,
  Passkeys and Recently Deleted, a Show quick action, the command palette,
  and New as the one accent button. A searchable list (site, account,
  "Reused") sits on the left and the chosen item on the right: account,
  saved and changed dates, notes for reused, verify-each-use and app
  servers ("Kept by: an app, for this server; Deleting signs that app
  out"), the password as eight dots, and Show/Hide, Edit and Delete… (Put
  Back in Recently Deleted). The StatusBar shows "N sign-ins · M reused"
  and the last result. There is no inspector shell or confirm band:
  Sigillum's sheet is the confirm for every Show, site change, Delete and
  Put Back, and arcad writes its words.
- **Edit and New** take a site and an account. The password is always
  one Arca makes ("Strong password"; for an existing sign-in, "New
  password: yes/no"). Typed passwords wait for Arca's own credential field,
  so the window never sends a value. A bare host means `https://host`. An
  item's own site text is sent back unchanged, so an app or an app's
  server is never turned into a web address.
- **A shown password** is read into a buffer made before PW_REVEAL is
  sent. That buffer is locked memory where the jail allows `mlock`, and
  ordinary memory otherwise. App jails have no `allow.mlock`; their swap is
  GELI one-time and they write no cores (data at rest A3, A4), and the
  characters reach frescod as text anyway, which an app-side lock can't
  cover (reviewer's advice: no new grant). Either way it is zeroed when let
  go: after 30 s, on Hide, on choosing another row or tab, when the search
  hides its row, and when the window is hidden. An answer that arrives
  after the person moved on is dropped. The whole window is
  `window_capture_exclude`d at start, and the app exits if frescod
  refuses.
- **arcad** is reached on one connection from one worker thread, so a Show
  waiting on the sheet doesn't stop the window drawing. Lists are read
  page by page (after the last row's key, §10.2) up to 16,384 rows. A
  page that doesn't go on from the last is refused as a broken answer.
- Copy is not there yet (P4, Tabula's `sensitive` flag).

Tests: `tests/window.rs` (6). Two run against a real arcad `State` served
on a socket pair, with a stand-in for Sigillum's sheet: every request the
window makes, yes and no on the sheet, the old value kept on a new strong
password, and a 300-row list of long rows read in full. Four drive the
window headless: rows and status, a shown password going after 30 s, on
Hide, on another row, on another tab and when hidden, a late answer
dropped, and what New, Edit, Delete and Put Back send. The lib has 3 more.
Positive controls: no expiry, no clearing when hidden, and no row check
on a late answer each fail one test.

The review's two Lows on paging are taken in arcad: a page starts after
the last row's `(created, id)` (deleted: `(deleted, id)`), so a delete
between pages skips or repeats nothing
(`long_lists_come_in_pages_that_fit_a_frame`; an off-by-one cursor fails
it). Reused is worked out at a listing's first page and kept for its
later pages for 60 s.

### 11.1 P2 review taken in, and Copy (P4)

Review: docs/reviews/2026-12-22-passwords-p2-review.md (no High or Medium).

| Finding | Built |
|---|---|
| L1 a fresh unzeroed `String` of the password on every render | the text is made once, as a `Zeroizing<String>`, when the password is shown, and dropped when it goes; the view shares it (`Arc<Mutex<Option<OnScreen>>>`). Pergola still copies it into its text node on each render (renders happen only when something changes), and those copies, like the `NodeDelta` sent to frescod, are freed without zeroing: a Pergola "secret text" node that zeroes its string is the fix, not built |
| L2 what frescod does with the text | frescod's text runs and CAS blobs are per client (no lookup by hash across clients, so no oracle on a short password), live in memory only, and go when the node is replaced on Hide |
| L3 bad UTF-8 drawn as U+FFFD | a password that isn't UTF-8 shows "Can't be shown here". `a_password_that_isn_t_text_is_not_drawn_as_one` |
| (1) Show in the window | kept, as §5 was accepted. Showing it only in Sigillum's sheet, so the window never holds it, is a choice for Shankar (HANDOFF) |

**Copy (P4).** Tabula already had the `sensitive` flag (tabula.md §3.1:
cleared after 60 s, no history, offered as `text/plain` only), so Copy is
in: the Copy quick action and Ctrl+C copy the password only while it is
shown (so after Sigillum's sheet), inside that press, through
`pergola::clipboard::copy_formats(.., sensitive: true)`. The manifest
gains `clipboard = true`. Nothing shown, nothing copied, and Ctrl+C is
left to others. `copy_is_only_of_a_shown_password_and_marked_sensitive_by_the_copier`
(dropping the shown check fails it). The VM check is still owed: a copied
password is gone from paste after 60 s.

## 12. P3 plan: `arca-pass` (for review before building)

The pieces follow `pkg` and `atrium-run` (homes.md §5.5):

1. **`/atrium/bin/arca-pass`** is a read-only host script on the workspace's
   `PATH`. It writes `ESC ] 7770 ; pass ; <op> <words> BEL` to its terminal,
   where op is `list`, `list-json`, `show ITEM`, `copy ITEM`,
   `new SITE ACCOUNT` or `delete ITEM`, and ITEM is 32 hex characters (an
   id from `list`). It refuses without a terminal.
2. **The Terminal** (`atrium-term-socket`'s `pkgask`, stoa-term) shows
   "<workspace> asks to list your sign-ins" (or "… to delete the sign-in
   ITEM", "… to show …", "… to save a new sign-in for SITE") with the verb
   and Cancel. The workspace comes from the tab, never the request. On the
   press it sends portcullisd `WorkspacePass { name, op, words,
   activation }` and answers `ok;<status>`. For `list` the answer is
   followed by the rows, so the script can print them: the person pressed
   to give that program the list.
3. **portcullisd** checks the press (purpose APPROVE, the Terminal's or an
   IDE's that was given the workspace) and that the workspace is the
   caller's person's. It then asks arcad over its own connection as
   `Label::Service("portcullisd")` (ARCA_SERVICES). The PW ops gain an
   owner prefix (`str user | str persona`) for that label, as `ssh_op`
   has. arcad serves only list, show, delete, new (generate) and, later,
   copy to it, never Put Back or a site change. The persona is the
   workspace's.
4. **show and copy** never send the value to portcullisd or the
   terminal. arcad asks Sigillum with words that name the item, and either
   (a) Sigillum's sheet shows the value itself, which needs a new Sigillum
   op, or (b) portcullisd opens the Passwords window on that item, so the
   window's own Show and Copy do the rest. (b) needs nothing new outside
   Passwords and portcullisd's launch path. I recommend (b) for now and
   (a) together with the window choice in HANDOFF.
5. **delete** still waits for arcad's Sigillum sheet after the Terminal's
   press: two yeses, the second with arcad's words.

Checks: portcullisd's rule in portcullis-policy (host-tested: press
needed, a workspace of another person refused, ops other than the five
refused); arcad tests for the service label (owner prefix, no Put Back or
move, persona from the prefix); and the VM check from §7.

### 12.1 P3 plan review taken in (2026-12-22)

Review: docs/reviews/2026-12-22-passwords-p2-review.md (P3 plan section).

- **Generic relay, no Passwords code in portcullisd.** The Terminal sends
  `WorkspaceAsk { name, service, op, body, activation }`. portcullisd
  checks the press (APPROVE, from an app that shows the workspace's
  consoles, or an IDE it was given), that the workspace is the caller's
  person's, and that `service` is on its short allow list (`arca`). It then
  forwards `op` and `body` to that service, adding the person, the
  workspace's persona and the workspace. arcad gets that as an envelope
  (`ws_op::WS_ASK`) only from `Label::Service("portcullisd")`, and runs the
  inner op as `Label::Workspace { user, persona, workspace }`. arcad holds
  the op policy: a workspace gets `PW_LIST`, a new sign-in with a
  generated password, and `PW_DELETE` (after arcad's sheet), and nothing
  else. The request body carries no owner.
- **M1 answers can't be typed into a shell.** The Terminal answers `pass`
  only while the pty has ECHO off, checked when the request arrives and
  again before it replies. The whole answer is one OSC with the rows
  base64-encoded: no newline or raw text outside the frame (tested).
- **M2 the Terminal's words.** SITE is shown as arcad would spell it
  (`parse_recipient` then `recipient_text`, or refused), ACCOUNT without
  control or bidi characters, and ITEM as "a sign-in (you'll see which
  next)": arcad's sheet names it.
- **show and copy open the Passwords window** on the item, (b), and the
  window's own Show and Copy do the rest. A workspace that raises it is
  paused after two Cancels, as Screenshot's asks are.
- Delete takes two yeses: the Terminal's press and arcad's sheet.

Build order: P3a arcad (`WS_ASK`, `Label::Workspace`, op policy), P3b
portcullisd's `WorkspaceAsk` (rule in portcullis-policy, host-tested),
P3c the Terminal and `/atrium/bin/arca-pass`, P3d show/copy opening the
window.

### 12.2 As built: P3a to P3c (2026-12-22)

- **arcad** (P3a): `ws_op::WS_ASK` (0x110) only from root (the
  `PrintBroker` label, which is root's), body `str user | str persona | str
  workspace | u16 op | body`, run as `Label::Workspace` (never from a uid).
  `workspace_pw` allows `PW_LIST`, `PW_DELETE` (sheet first: "Workspace
  “W” asks: Delete the sign-in …") and `PW_SET` new with a generated
  password, nothing else. Tests: `arca/arcad/tests/workspace_ask.rs`.
- **portcullisd** (P3b): `Request::WorkspaceAsk { name, service,
  service_op, body, activation }` → `WorkspaceAsked { status, body }`.
  The caller shows the workspace's consoles (or is an IDE given it); the
  service is on `portcullis_policy::workspace_ask::SERVICES` (`arca`); the
  persona is the workspace's; the APPROVE press is spent last.
- **arca-pass** (`arca/arca-pass/`, no dependencies): the words
  (`PassOp`, canonical or refused: a site as arcad spells it, an account
  with no control, space or bidi character), the question (an item is
  never named: arcad's sheet names it), arcad's bodies, the list parsed
  and printed (TSV or JSON, store text cleaned of control and bidi
  characters), and the answer frames: `ESC ] 7770 ; ok ; status ; left ;
  token ; base64 BEL CR`. The first frame has no data; each data frame
  (at most 768 bytes: a FreeBSD pty's input queue is 1920 at 9600) is
  typed only for `more <token>`, without a press, for 30 s.
  arcad's tests check its constants, bodies, list reading and site
  spelling against arcad's own (`arca_pass_matches_arcad`).
- **The Terminal** (P3c): stoa-term takes `pass` with `PassOp`;
  `atrium-term-socket` asks off the window's thread (`PassJob`), and types
  an answer only while the pty reads quietly: `stoa::quiet` (ECHO off,
  ICANON on; a shell's line editor runs with ICANON off), checked when the
  request comes and for every frame. For a Stoa tab stoad drops a `pass`
  request from a pty that isn't quiet and types answers sent as the new
  `Control::QuietInput` (18) only into a quiet pty. A request from a pty
  that echoes gets no answer at all.
- **`/atrium/bin/arca-pass`** (`portcullis/portcullisd/src/ws-bin/arca-pass`,
  written by portcullisd as `pkg` is): talks to `/dev/tty` so `list` can be
  piped, sets `-echo icanon icrnl`, refuses control characters and `;`,
  spells a bare host as `https://host`, decodes the frames, and exits with
  arcad's status. `scripts/arca-pass-script-test.py` runs it under a real
  pty (19 checks; removing `-echo` fails one).
- Limits: `list` gives the first page (one press is one answer).

### 12.3 P3 review taken in, and P3d (2026-12-22)

Review: docs/reviews/2026-12-22-passwords-p3-review.md (no High).

- **PW3c-M1, answers bound to the asker.** The Terminal (or stoad, for a
  Stoa tab) records the pty's foreground process group when a `pass`
  request comes, and types a frame only while that group still has the
  pty and it reads quietly; a `more` from another group is dropped. The
  first frame, typed when arcad answers (perhaps long after the press),
  carries no data, and every data frame answers a `more` carrying the
  answer's random token. So a password prompt that takes the pty over
  (even in the same process group, as in a script) gets at most the
  data-free first frame. `scripts/arca-pass-script-test.py` check 21 kills
  `arca-pass` while arcad answers and puts a quiet `read` in its place
  against a model of that rule; a Terminal that sends data in the first
  frame fails it.
- **PW3c-L1.** A list cut at one answer exits 100 and says so on stderr;
  JSON has `"truncated": true`.
- **P3d, show and copy.** Passwords declares `[[links]] schemes =
  ["org.atrium.passwords"]` and takes `org.atrium.passwords:item/<id>` on
  its document channel: it reads the list again, chooses that sign-in on
  the Sign-ins tab and says "Opened from a workspace's request: Show or
  Copy it here"; nothing is shown or copied until the person presses Show
  or Copy there (Sigillum's sheet as always). The Terminal asks "W asks to
  open a sign-in in Passwords (you'll see which there)" and on the press
  asks Monstrator (`open-uri`, new in the Terminal's manifest) to open the
  link, which spends the press. Two Cancels in a row pause those asks in
  that tab for 10 minutes (PW3c-L2). The value never reaches the Terminal
  or the workspace.
- **PW3d-M1 (recheck), the scheme is Passwords' own.** An `org.atrium.*`
  scheme is taken only by the app whose id it is, installed by the system
  (`portcullis_policy::links::may_take_scheme`, applied in portcullisd's
  `apps_taking_link`), so a second declarer is never offered and a look-
  alike "Passwords" can't be picked to draw a fake sheet.
- Open: any app with `open-uri` can open Passwords on an item (the item is
  never shown; Monstrator's per-asker rate, ten a minute, bounds it; the
  two-Cancels pause is the Terminal's only, since a delivered link doesn't
  say who asked). Pergola has no window raise: an open Passwords window is
  not brought to the front.


## 13. The VM run (2026-12-23)

`scripts/arca-vm-test.sh` section 10 (run with `NAV=0 VK_ONLY=1` on the
amd64 Vaahana guest) checks Passwords' label on a real jailed arcad, with
the launch registry, `ARCA_PASSWORDS` and the system grant: a sign-in is
saved and listed, Show and Delete answer `NEEDS_VERIFICATION` (no Sigillum
runs, so nothing is shown or deleted), Passwords gets no app op, an app
gets no `PW_*` op, the name under another publisher is `DENIED`, without
the system grant it is `UNKNOWN_PEER`, and the value is in no log and not
in clear on disk. Passed with the whole Arca suite, 122 passed, 0 failed
(5dc595f95; TPM suites skipped without swtpm).

It found two faults, fixed: arcad's jail mounted neither the system policy
nor the installed manifests, so `installed_by_system` could never be true
in a real arcad (both are mounted read-only now: `/etc/atrium`, not the
one file, so arcad starts where no grant exists yet); and jaild refused
arcad's `ARCA_PASSWORDS`. Review Lows: the manifest read is capped at
1 MiB (8a85aeb82); the system grants could move to their own directory so
arcad needn't see the rest of `/etc/atrium` (open: `/etc/atrium/policy.toml` is written or read by some 32 scripts and crates, so the move waits for a change that touches them all; what arcad sees there is policy and public keys, no secret). Section 10 now also
answers Sigillum's request (a stand-in, `arca/arcad/examples/sigillum-stand-in.rs`,
on sigillumd's socket, answering yes, no or a too-weak yes from a file and
logging the asking uid and the words): Show, Delete and Put Back each wait
on the sheet, a no or a weak yes leaves everything as it was, a yes reruns
exactly that request (that sign-in's value, not the other's; deleted to
Recently deleted and put back), the words name the sign-in and its site,
and only arcad's uid asked. A strong yes for another ceremony gives nothing, and a yes isn't kept
(Show again on no gives no value). The sheet's drawing, its passcode and
that it shows these words are Sigillum's half, covered by its own VM gate
(`scripts/vm-sigillum-check.sh`). Passed 2026-12-23 on the Ubuntu box (amd64,
d042786b3): 72 passed, 0 failed, 9 sheets all from arcad's uid (run 1's
one failure was the check matching an earlier run's sign-in by name; it
now matches by id).
