# Passwords: review of the four plan changes before P1

Relayed plan (2026-12-21, apps thread), against docs/spec/passwords.md
as accepted (design review
[2026-12-21-screenshot-monitor-passwords-design-review.md](2026-12-21-screenshot-monitor-passwords-design-review.md)).
Also: Monitor M3 Lows fixed in `1c3169f12` (the band keeps the instance
id, names the persona, and shows app ids for rows that share a name).

All four changes are accepted, with the conditions below.

## (1) Label::Passwords{user, persona} instead of a fixed `_arca-pw` uid

Agreed. The fixed uid can't tell persons or personas apart. Taking them
from the connection's registry entry is the WebBroker/FileManager
pattern, and it keeps PW_* away from `_arca-ui`. Conditions:

- **No console, enforced.** Anything that runs as Passwords' uid gets
  PW_*, and an app's console runs as its uid. `no_console` refuses one
  only for system-granted apps or `part_of_system` capabilities. So
  the label must require *both* the registry (publisher, app id) match
  *and* `installed_by_system`, meaning the manifest hash is in the system
  policy. A system-granted app has no console. Add an arcad test where
  a correctly named, correctly published app that the system did not
  grant gets `DENIED` for every PW_* op.
- `ARCA_PASSWORDS` is root's configuration (arcad's own config or the
  system policy), not a Curia setting an app can write.
- **The CLI path.** `arca-pass` runs in a workspace or console, so it
  must *not* get Label::Passwords. Say which label it gets, and keep
  PW-M1: `list` from a terminal takes the confirm sheet naming the
  workspace. The design table already promises that. The simplest way:
  arcad answers PW_* for a workspace or console label only through the
  sheet path.

## (2) Sigillum's VERIFY_USER sheet instead of a frescod press

Agreed. A verify is stronger than a press, and arcad has no activation
socket. Conditions:

- The sheet's words (item name, account, operation) come from **arcad**,
  not from the Passwords request.
- One verify authorises **one op on one item id**, once. It is bound to
  (connection, op, item id, a nonce), is spent on use, and lasts only a
  short time. There is no grace window in which one verify reveals many
  items. Test that a verify for reveal of A can't delete A or reveal B.
- **Restore needs it too.** Restore moves an item from
  `arca-deleted` back to an app or origin recipient, so an app regains
  a secret. That is a recipient change, which the plan already gates.
  Treat restore the same way: NEEDS_VERIFICATION, with a sheet that names
  the item and the app or site it goes back to.
- List (in the window) and New taking no sheet is fine.

## (3) Recently deleted as `rehome` to `Service("arca-deleted")`

Agreed. It stays in the same persona's key group (the at-rest rule), and
no app, courier or fill path can name it. Conditions:

- **Revoke outstanding grants on delete.** KEEP_FOR grants and any
  courier or session state that names the item id (Mail's account
  item, Wi-Fi, VPN) must stop working at the moment of deletion, not
  only for new lookups. Test that a courier holding a KEEP_FOR grant
  fails after the delete.
- `rehome` must be atomic. On a crash the item is in exactly one group,
  never both or neither. Write the new sealing first, then drop the old.
- Purge: 30 days at PW_* calls and V_UNLOCK is fine, since V_UNLOCK
  happens every login. State that the purge drops the sealed blob, not
  just the index entry.

## (4) One recipient per item, `updated` instead of `last_used`, reused by keyed hash

Agreed. Conditions for `reused`:

- The hash key is per persona, random, held in arcad's memory only (made
  again each unlock). Compare only within that persona. Return only the
  flag (or a group count), never the hashes. Wipe opened values after
  hashing.
- The flag leaks equality between items without a verify. That's
  acceptable, because the person sees it in their own Passwords, which
  could reveal either item after a verify anyway. Leaving verify-each-use
  items out is right.
- Fix the spec table: `PW_LIST` lists `recipients ≤ 16` and `last_used`.
  Say one recipient, and `updated`.
