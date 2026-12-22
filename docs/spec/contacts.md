# Contacts (`atrium-contacts`, `org.atrium.contacts`)

> **Status.** Proposal 2026-12-22, for review and Shankar's answers (§9).
> Item 10 of the everyday-apps list (image-viewer.md §8). Closes Mail's
> open D8 for contacts (mail.md §14.2, §17 D8); Calendar's CalDAV stays
> its own (calendar.md §6).

## 1. What it is

The people you know, with their addresses, numbers and a few notes, as
on every other OS: a list to look through and search, a card to read and
edit, groups, and import and export as vCard. Later, sync with a CardDAV
server (iCloud, Fastmail, Nextcloud, Google through CardDAV).

Other apps use it without reading it: Mail completes a recipient as you
type, Calendar adds an attendee, and any app can ask the person to pick
one contact. None of them gets the address book.

## 2. The Atrium way

| Rule | How |
|---|---|
| One store, one writer | A per-persona store service, **Album** (`albumd`; the Roman public list of names), as Fasti is for Calendar (calendar.md §4): the sole writer of that persona's contacts, in the persona's key group (a directory portcullisd makes for the service, as for Fasti). The window is its client. Each persona has its own book; Work never sees Personal's. |
| Apps never read the book | Three narrow ways in, each bounded (§4): a **contact picker** (a Limen system role drawn by Contacts, the powerbox pattern of the file picker: only the card the person picks reaches the app, and only the fields the app asked for); **completion** for Mail and Calendar (a prefix query answering at most 8 names and addresses, behind a person-grantable `contacts-complete` capability, and only while that app's window is focused, so a background app can't walk the book letter by letter); and **share** (a card as a vCard file through the share sheet, chosen by the person). |
| Untrusted input | vCards (imported files, CardDAV answers, a card Mail hands over) are parsed only in a system decoder jail, `org.atrium.contacts-decode`, like Archive's (archive.md §6): no network, no store, one file in, typed bounded cards out, checked again by Album. Photos inside cards go to the image decoder, scaled to 256 px. |
| No network in the window | The window has `network = "none"`. CardDAV (§6, later) runs in a jailed account worker with the Arca courier, as Calendar's CalDAV. |
| Look | `atrium-chrome`: `AppMark` (Phosphor `address-book`), `HeaderBar` with search, a list and a card (`InspectorShell`), one `accent_fill` per window (New contact), `StatusBar` ("312 contacts · 4 groups"), `CommandPalette`. |
| CLI parity | `contacts` in Contacts' own console (as `notes`): `list`, `show NAME`, `add`, `import FILE.vcf`, `export --group G`, `find TEXT`. |

## 3. A card

Fields (vCard 4.0, RFC 6350, the subset people use): name (given,
family, display), nicknames, organization and title, emails, phones,
postal addresses (each with a label), birthday and anniversary, websites,
a photo, notes, groups. Unknown vCard properties are kept as they came,
inert, and written back on export and sync, so nothing is lost by
passing through Atrium.

Bounds: 1,000,000 cards a persona; per card 64 KiB of text, 32 values
per field, a 1 MiB photo before scaling; a vCard file 64 MiB and 100,000
cards per import. Text shown with controls and bidi overrides removed.
Links (websites, social) are inert text until pressed, then go through
Monstrator.

Duplicates: import shows "N new, M look like ones you have" and offers
to merge by email or phone; merging is a preview, and Undo puts both
back.

## 4. How other apps reach it

- **Contact picker** (Limen role `contact-picker`, provider Contacts,
  system role so no app can register to be it): the app asks with the
  fields it wants (`email`, `phone`, `address`, `name`), the person picks
  one card (or several with `multiple`, at most 64), and the app gets
  only those fields of those cards, as typed values. The sheet says which
  fields the app will get.
- **Completion** (`contacts-complete`, person-grantable, console kept):
  a socket mounted only into jails holding it (the status-item pattern).
  `Complete { prefix }`: at least 2 characters, at most 8 answers (name +
  one address or number each), 10 queries a second, and only while the
  asking instance owns the focused window (Album asks forum-wm through
  portcullisd, as Screenshot's ask does). Mail's own "people you wrote
  to" list stays Mail's (it is mail history, not contacts); Mail merges
  both in its completion list.
- **Share**: a card's vCard as a sealed memory file through the share
  sheet; **Open**: a `.vcf` opened from Files or Mail comes to Contacts
  (`[[opens]] text/vcard`), which shows what it holds before adding.

No app gets a count, a list, a change feed or a search beyond that.

## 5. The window

List on the left (search, groups, A–Z index), the card on the right,
Edit in place with Save/Cancel, New contact (Ctrl+N), Import/Export
through the picker, Delete into a Recently deleted group kept 30 days
(in the store, under the persona's key, never `/tmp`). Keys: Ctrl+F
search, Ctrl+N new, Ctrl+E edit, Delete, arrows.

## 6. CardDAV (C4, later)

As Calendar's CalDAV (calendar.md §6): the person adds an account (HTTPS
origin shown at setup, credentials in Arca via the courier), picks the
address books, read-only sync first (sync-token, RFC 6578, else ETags),
then writes with If-Match. Responses parsed in the decoder jail. One
worker per account, no network for the window or Album.

## 7. Pieces

- `album/` the store service (`albumd`, own uid, SQLite in the persona
  directory, as Fasti), wire crate `album-proto` (Aqueduct, versioned,
  bounded frames).
- `atrium-contacts-decode/` the vCard decoder (system worker
  `contacts`). A vCard crate is chosen at C0 after a licence and
  maintenance check, or the parser is written here.
- `atrium-contacts/` the window and `contacts` command.
- Limen role `contact-picker`; capability `contacts-complete`; Mail and
  Calendar use them.

## 8. Build order

1. C0 Album store + wire + `contacts` command (local only), host tests.
2. C1 decoder jail and vCard import/export.
3. C2 the window.
4. C3 the picker role and completion; Mail and Calendar switched to them.
5. C4 CardDAV read, then write.

## 9. Questions for Shankar

1. **Where contacts live.** (a) A per-persona store service (Album) that
   the window and other apps go through (recommended: one writer, apps
   reach it only through the picker and completion); (b) the Contacts
   app's own private file, with no completion in Mail (simpler, but
   Mail and Calendar can't use it).
2. **Completion in Mail.** (a) Mail completes from Contacts while its
   window is focused, 8 answers at a time (recommended); (b) only the
   picker, no completion (strictest, slower to use).
3. **CardDAV.** (a) Later, after the local app (recommended); (b) in v1.
4. **Mail's existing address book.** (a) Stays Mail's history, merged in
   completion (recommended); (b) moved into Contacts once, then Mail
   keeps none.
