# Passwords P1 review: arcad's PW_* ops, rehome, Recently deleted

Reviewed: `caa9c04f1` on `claude/project-thread-afs7tj` (passwords.md §10,
§10.1). Plan conditions: [2026-12-21-passwords-p1-plan-review.md](2026-12-21-passwords-p1-plan-review.md).

Tests: arcad `passwords` 9/9 and arca-store `rehome` 2/2 pass.

What holds:

- **The label.** It requires the publisher, the app id *and*
  `installed_by_system`. The right name and key without the grant get
  `Unknown`. Every other op is `DENIED`.
- **Verification.** It is one-shot and bound to the request:
  `handle_verified` re-runs the same op and body with `verified` set,
  and `mem::take` spends it. The sheet text comes from arcad's own reads
  of the item (but see M2).
- **Restore** needs verification. **Delete** moves the item to
  `arca-deleted`, a name `parse_services` refuses, so no app or courier
  can reach it, and the courier test shows the fill stops at once.
- **Reused** uses a random key for each answer and skips verify-each-use
  items.
- `rehome` writes the new group first and seals with (gid, id, version)
  in the AAD, so a record can't be moved between groups or have its
  version changed without the key.

No High.

## Medium

**PW1-M1. A delete leaves copies of the password that Passwords
doesn't show.** `KEEP_FOR` (and a courier's `GRANTED`) copy a value
into new items bound to an app's endpoints, such as Mail's IMAP and SMTP
servers, under the app's Arca persona. `sign_ins()` lists only https
endpoints in `web` and `App` recipients in `main`, so those copies never
appear. A person who deletes a mail password in Passwords, or finds it
in the list as reused, leaves the same password stored and usable by
Mail's courier. That is the gap my plan condition (3) was about.
Fix: list endpoint-bound password items under the app that owns them
(that app's persona, the server shown as `imaps://host`), with delete
and recently-deleted handling the same as for sign-ins. At minimum,
state this in §1 and in the window ("Mail also keeps passwords for its
servers; remove the account in Mail"). Add a test: KEEP_FOR from a
sign-in, delete the sign-in, and the endpoint item is either listed or
the spec says why not.

**PW1-M2. The verify sheet for a move shows the request's raw text.**
`passwords_prompt` for `PW_SET` puts `to` into "Use the password of …
for {to} instead of …" exactly as the request sent it (up to HOST+128
bytes). `parse_recipient` only checks it later. A compromised Passwords
process can put bidi or control characters there, or any words it
likes, in the one sheet that guards a password moving to another site.
That breaks condition (2): the sheet's words must come from arcad. Fix:
in the prompt, `parse_recipient(to)` and then `recipient_text`, and
return `None` (no sheet, refused) if it doesn't parse. Also strip bidi
from `account` in every prompt. `account` refuses only `char::is_control`
(Cc), so an app-saved account can carry U+202E. Better still, Sigillum
strips bidi from all sheet text.

**PW1-M3. Overwriting a password needs no verification and keeps no
copy.** `PW_SET` with a new value on an existing item (with or without
an account change) runs with no verify, and the old value is gone. It
doesn't go to Recently deleted. For the person, losing a password that
was the only copy is the same as an unrecoverable delete (PW-H1's
concern), and a compromised Passwords window could wipe every value.
Fix: either require verification for a value change on an existing
item, or (better for everyday use) rehome the old value into
`arca-deleted` as a Recently deleted entry ("previous password for
X") before writing the new one.

## Low

**PW1-L1. The duplicate-id recovery trusts the plaintext version.** You
asked about this. A forged higher `version` can't be *opened* (it's in
the AAD), but `insert_loaded_group` compares the plaintext
`ItemRec.version` and deletes the other copy and rewrites its file
*before* anything is opened. So whoever can write the store directory
can make arcad destroy a good item by planting a record with a high
version. They could delete the file anyway, so this adds no capability,
but the recovery should still fail safe. Fix: open the higher-version
copy's meta (AEAD check) before you drop the other. If it doesn't open,
refuse with `Corrupt` and change nothing.

**PW1-L2. A full group stops a delete.** You also asked about this.
`find_group` returns the first group for (persona, recipient, class),
and `rehome` fails with `Full` at 1024 items. More than 1024 deletions
in a persona within 30 days (cleaning up after an import) would make
Delete fail. Fix: have `find_group` choose a group with room, or make a
new one, as `add` should too. If the target class key isn't loaded,
`release` fails first and nothing moves, which is correct. Say so in the
doc comment.

**PW1-L3. An account change re-seals a verify-each-use value without a
verify.** You asked about PW_SET with an account change and the same
value. It releases the value with `vouched_by_vestibulum` and writes it
back. The value never leaves arcad, so nothing leaks, and that is fine.
But it means a VerifyEachUse item's metadata can change without the
person. Ask for verification when the item is VerifyEachUse, which is
cheap and matches its promise. Also do the rehome and the update as one
store op, so a failure between them can't leave a moved item under its
old account.

**PW1-L4. Personal sees every persona's sign-ins.** "Sign-ins aren't
kept per Atrium persona yet: they are all Personal's" means Work
Navigator's saved site passwords show in Personal's Passwords window.
That predates this change and follows Arca's model, and refusing
non-Personal instances fails closed. But it is a persona crossing
(personas.md) that Passwords now makes visible. Put it on the Arca
HANDOFF row as an open at-rest and persona item.

## Recheck of `0a56d0012`

arcad `passwords` 14/14 and arca-store `rehome` 3/3 pass.

M1 (endpoint copies listed with APP_SERVER, deleted and put back), M2
(canonical site text, bidi stripped), M3 (the old value goes to Recently
deleted), L1 (AEAD-checked recovery), L3 (verify for any change to a
verify-each-use item, one sealing for a move) and L4 (on the row) are
fixed. Choosing one group per (persona, recipient, class) for L2 is
fine.

New, Medium:

**PW1-R-M1. An unverified overwrite can empty Recently deleted for
good.** A value change on an ordinary item needs no verify (by design,
after M3, since the old value is kept). But `make_room` runs on that path,
and once Recently deleted holds 1024 entries for the persona and class,
it *permanently* deletes the oldest. So a compromised Passwords window
can overwrite one item 1024 times without any verify and get two
results. First, it pushes every genuinely deleted sign-in out of Recently
deleted. Second, it evicts that item's own original value, since each
overwrite trashes the previous one. Together those undo the M3 safety
net and PW-H1. Fix: only a *verified* op may evict. When `make_room` would
drop something on an unverified path, answer `NEEDS_VERIFICATION` with
arcad's sheet ("Saving this permanently removes the oldest deleted
sign-in, ACCOUNT for SITE"). Alternatively, refuse the overwrite until
the person empties some of Recently deleted. Also keep only the
*first* previous value per item within the 30 days, not every
intermediate one, so repeated edits don't fill the trash. Add a test
with `keep_deleted_max = 2`: three unverified overwrites must not
remove the original.

## Recheck of `7994666c4`

arcad `passwords` 16/16 pass. **R-M1 is fixed.** An overwrite that would
evict from a full Recently deleted answers `NEEDS_VERIFICATION` with an
arcad sheet that says so, `make_room` runs only after a yes, and only the
first previous value per item is kept within 30 days. The test is the one
I described, plus the case where the sheet is followed by an eviction.

The frame-size find and its paging are good. Two Lows:

- **PW1-R-L1. Index paging shifts.** `start` is a row index into a
  list sorted oldest first. A delete or new item between pages skips or
  repeats a row. Page by a key instead: `start` = the (created, id) of
  the last row sent. Rows are already sorted by that.
- **PW1-R-L2. Every page reads every value.** Each PW_LIST page
  computes `reused` by opening every item, so a 10-page list opens every
  value 10 times. Work it out once per listing (hold the flags for the
  next pages for a few seconds, keyed by the connection), or send
  `reused` only on the first page as a set of ids.

## On mlock for the window

I'd not add a mlock grant. Locking the window's buffer protects against
the value reaching swap or a core dump, and the at-rest work already
covers both for every app jail: A3 (GELI one-time-key swap) and A4
(RLIMIT_CORE = 0). Also, to *show* the value the window hands it to
frescod as a text run, so frescod's memory and the GPU hold it too, and
mlock in the app can't cover that. A new jail grant would buy little and
widen what jaild hands out.

The stronger route matches §6's CLI: **the window never receives the
value.** Show it in Sigillum's verify sheet (or an arcad-owned
`capture_excluded` sheet), and have Copy hand it from arcad straight to
Tabula as a sensitive entry, with an arcad op that takes a Tabula press
token. Then PW_REVEAL needs no app-side buffer at all. If you keep
in-window Show, zeroise on Hide and after 60 s, mark the surface
`capture_excluded` while it shows, and drop the mlock requirement.
