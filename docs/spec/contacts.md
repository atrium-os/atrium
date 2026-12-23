# Contacts (`atrium-contacts`, `org.atrium.contacts`)

> **Status.** Accepted 2026-12-22: Shankar chose the shared store with
> the picker and completion (§9 Q1(a), Q2(a)), CardDAV later and Mail's
> history kept as Mail's (Q3(a), Q4(a)). Completion is drawn in a
> `contact-field` slot per the design review (§10). C0 (§11), C1
> (§12) and C2 (§13) built, not yet run in a VM; C3 planned (§14) and
> reviewed; C3a (Limen roles and wire) and C3b (portcullisd launch, read-only
> Album socket) and C3c (the provider program)
> built; C3d Mail's picker and C3e Mail's recipients typed in
> the field built; a VM run of C0-C3 next.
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

- `album/` the store service (`albumd`, own uid, redb in the persona
  directory, as Fasti) and its wire module (Aqueduct, versioned, bounded
  frames); see §11.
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
4. C3 `album-ui`: the picker role and the `contact-field` slot (§10);
   Mail and Calendar switched to them.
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

## 10. Design review (2026-12-22, `docs/reviews/2026-12-22-contacts-design-review.md`)

These changes replace what §2 and §4 say where the two differ.

- **CT-H1 (completion could walk the book).** At 10 queries a second and
  8 answers each, an app given `contacts-complete` could read every card
  in minutes, even when gated on focus. So no app ever sees a
  suggestion. Instead:
  - Completion is drawn by the provider. Mail's To field (and
    Calendar's attendee field) embeds a Limen slot, `contact-field`,
    drawn by Contacts' UI provider.
  - Suggestions appear inside the slot as the person types. The app
    gets only the value the person chose, and the typing happens in the
    slot, not the app.
  - Mail passes its own "people you wrote to" in as candidates, so its
    history and Contacts are suggested together.
  - The `contacts-complete` capability and the prefix query are
    dropped. A test checks that a parent learns nothing but the chosen
    value, whatever it sends the slot.
- **CT-M1 (provider vs console).** A system role's provider is a system
  uid, and that would leave Contacts without the console its `contacts`
  command needs. So the picker and the `contact-field` slot are drawn
  by a small `album-ui` beside Album (as `arca-ui` is for Arca). Contacts
  stays an ordinary app with its console.
- **CT-M2.** One `albumd` per persona, with only that persona's directory
  mounted, as Fasti. portcullisd picks the Album socket from the asking
  instance's persona. A test checks that Work Mail's field suggests
  nothing from Personal.
- **L1.** Unknown vCard properties are kept as parsed tokens and escaped
  again on export, never as raw lines. This stops an `END:VCARD` being
  carried into a sync write.
- **L2.** The picker opens only on a press and never offers the photo or
  notes fields. The values it returns are bounded, and the sheet lists
  the fields the request asked for.
- **L3.** Imports are paged through the decoder, and duplicates are
  found by index, not by comparing every card with every card.
- **L4.** CardDAV deletes keep tombstones until the server confirms them.

## 11. C0 as built (2026-12-22)

- **Store** (`album/src/store.rs`): redb 2, not SQLite (pure Rust, no C
  build, MIT/Apache, as Mail's store). One file `contacts.redb` in
  `<persona's app data>/.album/<Contacts publisher>/`, made by portcullisd
  as root 0700, then the leaf owned by `_album` 0700: the persona's key
  group, never `/var/db`. One writer (`flock` on `writer.lock`). Tables:
  cards by random 128-bit id (JSON), the list order (sort key + id), a
  multimap of words (`w:` word starts, `e:` emails, `p:` last 9 phone
  digits, `g:` groups) and Recently deleted (30 days). Indexes change in
  the card's transaction. A put carries the revision it was read at;
  another edit meanwhile gets `Stale`. At most 1,000,000 cards, 500 rows
  a page, a search scans at most 10,000 cards for its first word.
  Duplicates for import (review L3) by `same_person`: shared email or
  number, through the index.
- **Card** (`album/src/card.rs`): §3's fields with bounds (64 KiB a card,
  1 KiB a field, 16 KiB the note, 32 values a list); one-line fields hold
  no controls or line separators, so a card can't break a line of the
  command's output or of a vCard; unknown properties are kept as tokens
  whose names are letters, digits and `-`, never BEGIN/END/VERSION
  (review L1).
- **Wire** (`album/src/wire.rs`): one request and reply per connection,
  Aqueduct envelope class `CLASS_CONTACTS` (23), JSON, request at most
  256 KiB and reply 1 MiB, length checked before anything is allocated,
  2 s for each whole frame. Count, List, Get, Prefix, Find, Put, Delete,
  Deleted, Restore, Groups, SamePerson.
- **albumd** (`album/src/bin/albumd.rs`): launched by portcullisd
  (`portcullisd/src/album.rs`, template `album/album-service.toml`) on
  Contacts' launch, one jail per person and persona (review CT-M2), as
  `_album` (65062), sysfil profile `album-store` (learning until a VM
  run). Only that persona's store directory and its endpoint directory are
  mounted. It answers only the uid the launch registry gives for
  `org.atrium.contacts` of that person, persona and publisher, read on each
  connection; any other peer is dropped without an answer (and logged,
  once a minute at most; review C0-L1). Every Album runs as the one
  uid `_album`, as every Fasti runs as `_fasti`: what keeps them apart is
  the jail and its mounts (each sees only its own store directory and
  endpoint), and no Album accepts a connection from another `_album`
  process, since it answers only a Contacts uid. A uid per instance
  would need a uid allocator for system services, which portcullisd
  doesn't have yet (review C0-L2). The publisher
  must match `/etc/atrium/contacts-publisher`. Stopped at logout and when
  the persona is removed.
- **`contacts`** (`atrium-contacts/src/cli.rs`): count, list, find, show,
  add, edit, delete, deleted, restore, groups, with field flags; ids are
  shown as 8 hex digits and any 4 or more name a card. It runs in
  Contacts' own console, as Contacts' uid, on the same socket
  (`/atrium/sockets/contacts/contacts.sock`). Text from cards reaches a
  terminal through `atrium_chrome::visible` (moved there from Notes).
- **Not yet**: the bundle script (with the window, C2: it must make
  `_album`, write the publisher pin and install albumd under
  `/usr/local/libexec/atrium/album`); until then the command has no
  installed Contacts to run in. Tests: 13 store and wire, 2 card, 3
  command, on the host; album and atrium-contacts type-check for FreeBSD;
  portcullisd checks for FreeBSD (its tests don't build on Linux).

## 12. C1 as built (2026-12-22): vCard in and out

- **Decoder** (`atrium-contacts-decode/`, `org.atrium.contacts-decode`,
  system worker `contacts`, `_contactsdec` 65063,
  `scripts/contacts-decode-bundle.sh`): any app naming
  `decoders = ["contacts"]` (Contacts; Mail later, for vCard attachments)
  hands it the file as a descriptor; it runs in a one-shot jail with no
  capability, in capability mode, and answers `Opened {cards, notes}`
  then pages of cards as JSON (at most 4 MiB a page, 6 MiB a frame).
  Written here, no vCard crate: the subset is small and every bound is
  ours. It reads vCard 2.1 (bare types, quoted-printable, Latin-1),
  3.0 and 4.0; Apple's grouped `X-ABLabel` labels and yearless
  birthdays (`X-APPLE-OMIT-YEAR`); folded lines. Bounds: the file 64 MiB,
  100,000 cards, a logical line 256 KiB, 1,024 properties a card, 32
  values a field; a card that fails `Card::check` is left out whole,
  never cut. What it leaves out is counted and said ("photos, logos,
  sounds and keys (not kept yet)", "cards inside cards" (2.1 AGENT),
  "cards with no name…", "a line too long", …). Controls are dropped
  (newlines kept only where a field may hold them); `U+2028/9` become
  newlines or spaces.
- **Unknown properties** are kept as tokens with their parameters and
  their one-line value still escaped, and written back as they came
  (review L1); the writer checks the name and value again, so a stored
  card that didn't pass `check` still can't end the card or start
  another property.
- **Writer** (`atrium-contacts-decode/src/write.rs`, without the
  `decode` feature, so Contacts links no parser): vCard 4.0, every text
  value escaped, parameter values quoted or stripped of `"`, lines folded
  at 75 bytes on character boundaries, `UID:urn:uuid:` from the card's id
  unless the card kept a UID of its own. Read back it gives the same card
  (test).
- **`contacts import FILE [--keep-both]`**: opens only a regular file
  (`O_NOFOLLOW`, at most 64 MiB), sends it to the decoder, puts each
  card through Album (which checks it again). Cards sharing an email or
  a number with one already kept are left out unless `--keep-both`
  (merging with a preview is the window's, C2). **`contacts export
  [--group G]`** writes vCard 4.0 to standard output.
- **Review C1 taken in**: N's prefix and suffix are kept (`Card.prefix`,
  `Card.suffix`, written back in N; L3); a 2.1 quoted-printable value of
  a kept property is decoded and stored escaped as 4.0, with no
  ENCODING/CHARSET (L1); whether a line is quoted-printable is read once
  as it starts, so a long one is read in linear time (L4, test);
  import goes in `PutMany` batches (at most 500 cards and under the
  256 KiB request, one transaction, an answer per card; Album leaves out
  cards sharing an email or number with one kept, or one earlier in the
  batch, unless keep-both) (L2); albumd reads the registry again only when
  its inode, size or times changed.
- Not yet: photos (they need the image decoder and a size; later),
  merging, Contacts' manifest naming `decoders = ["contacts"]` (C2,
  with the window and bundle). Tests: 5 decoder and writer, 2 writer
  unit, 5 command (import through the in-process decoder, export
  round trip, links and folders refused).

## 13. C2 as built (2026-12-22): the window

- **Window** (`atrium-contacts/src/ui.rs`, `src/bin/atrium-contacts.rs`):
  HeaderBar with Contacts / Recently Deleted tabs and New as the one
  accent action (Save takes its place while editing); search on the
  left (Album's word-start search, answers to an older search dropped);
  the first 5,000 cards listed in name order, search finding the rest;
  the card on the right; Edit, Delete, Put Back; command palette with
  Import, Import keeping look-alikes, Export All, Export This Contact.
  Keys: Ctrl+N, Ctrl+E, Ctrl+S, Escape, Delete, arrows, Ctrl+1/2.
- **Album only off the window's thread**: every request is an effect run
  in order on one worker; the window never waits on the socket.
- **Editing** is the card as lines of text (`src/edit.rs`): `Field
  (label): value`, the note last and running to the end, addresses as
  `street; city; region; code; country`. A line Contacts can't read is
  named by number and nothing is sent; Album's own refusal (no name,
  out of shape, changed meanwhile) shows in the editor. Unknown
  properties are kept as they were. This is a choice for C2 (one editor
  that scrolls and holds any number of values, the same words as the
  command); a field-by-field form can replace it later.
- **Import / Export** through the system picker: the picked file goes to
  the vCard decoder, then to Album in PutMany batches, look-alikes left
  out unless asked; Export writes vCard 4.0 to the file the picker made.
  Merging look-alikes with a preview is not built yet.
- **Text from cards** reaches the screen with bidi and other controls
  removed (test).
- **Manifest** (`atrium-contacts/atrium.toml`): graphics, no network,
  `decoders = ["contacts"]`, the picker; nothing system-only or
  restricted, so Contacts keeps its console (test).
  **`scripts/contacts-bundle.sh`** installs the app with `contacts`,
  makes `_album` (65062), installs albumd as `atrium-albumd` under
  `/usr/local/libexec/atrium/album` (jaild execs only `/usr/local/bin/atrium-*`
  in a service jail, where that folder is mounted; the first VM run found
  the plain name refused) and pins the publisher in
  `/etc/atrium/contacts-publisher`; the decoder bundle must be in first.
- **Review C2 taken in**: Export (window and command) reads cards with
  `GetMany` (at most 500 ids, a reply under 1 MiB with `next`), and a
  failed export empties the file the picker made (L1). The publisher pin
  is trust on first install, root-written 0444, a mismatch fails loudly:
  fine for development; before release the expected publisher must come
  from the system's trusted publisher set for `org.atrium.*` (what Opifex
  and `installed_by_system` use), so a first install can't choose it
  (L2). When `[[opens]] text/vcard` comes, an opened file goes through
  the decoder and is shown before anything is added, with a test that
  opening does no Put until the person says so.
- Not yet: photos, merge, `[[opens]] text/vcard`, the share sheet, a
  group filter in the list (groups show on the card and in `contacts
  groups`). Tests: 7 window (headless), 1 manifest, 2 picker routing,
  2 editor round trip; not run on frescod.

## 14. C3 plan (2026-12-22, for review before building): the picker and the field

What changes from §10: the provider is Contacts' own bundle, run in a
provider mode, not a separate `album-ui` system bundle.

- **Why not `album-ui`.** A separate provider would need its own way into
  each persona's Album, and albumd answers one uid only, Contacts'
  instance for that person and persona (§11). A second peer means a second
  uid rule and a reader of every persona's book. Contacts' own uid
  already is the one reader. The thing CT-M1 guarded, Contacts keeping its
  console, holds when the provider is not a *system-granted* app; it can
  be an ordinary signed app launched the way Settings panes are.
- **Roles** (limen catalogue): `contact-picker` (a Sheet, 560 x 480) and
  `contact-field` (Plain, pinned in the parent's field). New provider kind
  `Provider::Pinned("org.atrium.contacts")`: limend asks portcullisd to
  run the bundle's role entry (`bin/contacts-ui`, in `[roles]`) fresh for
  each embed, as Contacts' instance uid **for the parent's person and
  persona** (`ExecRoleProvider`, modelled on `ExecSettingsPane`: only
  limend asks, the parent must be a launched app, the publisher must match
  `/etc/atrium/contacts-publisher`). Its jail gets the Album socket of
  that persona and nothing else of Contacts' manifest (no picker, no
  decoder, no console). Work Mail's slot is Work's Contacts, by
  construction; a test in portcullis-policy checks the persona chosen.
- **Who may embed.** Apps whose manifest lists them in `embeds`
  (`["contact-picker"]`, `["contact-field"]`), person-granted at install as
  other embeds are; Mail and Calendar first.
- **Picker wire** (`limen/src/contacts.rs`): `ToChild::Pick { fields,
  multiple, title }` with fields from `Name | Email | Phone | Address`
  (never photo or note, L2); the sheet lists what the app will get.
  `ToParent::Picked { people }`: at most 64 people, each a name and at
  most 8 values of the asked fields, 1 KiB each; or `Cancelled`. One pick
  per embed. limend opens the sheet only on a press routed to the parent
  within 2 s (as `SPEND_PRESS`).
- **Field wire.** `ToChild::Field { kind: Email | Phone, placeholder }`,
  `ToChild::Candidates { list }` (the parent's own history, at most 200
  name + value pairs, shown with the book's), `ToChild::Clear`.
  `ToParent::Chosen { name, value }` only when the person commits a value
  (Enter, comma, Tab, or a click on a suggestion); what is typed before
  that, and every suggestion, stay in the slot. The parent may also get
  `ToParent::Height` (one to three lines) and `ToParent::Left` (Tab or
  Shift+Tab out, to move focus). A test drives a slot with arbitrary
  parent messages and checks the parent got only committed values.
- **Bounds and rate.** The field asks Album (`Find`, 8 answers) at most 10
  times a second, from inside the slot; the parent can't make it ask.
- **Review of this plan** (7e2eb6bc6, accepted; no High):
  - C3-M1: limend knows the provider by the channel it launched, never
    by uid; the console runs code as the same uid. `ExecRoleProvider`
    hands the child one end of a socketpair; limend binds the embed to
    the other end and refuses `Provide` for a Pinned role on its
    listener; frescod binds the slot surface to that connection. Test: a
    connection of the matching uid that limend didn't start is refused
    for both roles.
  - C3-L1: provider mode mounts `contacts-read.sock`, which albumd serves
    only `Find` and `GetMany` on (told apart by listener), so a bug in the
    provider can't write the book or keep Mail's candidates in it.
  - Side channels of the field: frescod sends keys and IME only to the
    focused slot, the parent gets no key event or wake meanwhile (test);
    `Height` counts committed chips only, never wrapped typing; `Height`
    and `Left` go only on a commit or Tab; the slot's accessibility nodes
    stay out of the parent's tree; candidates are never echoed, so the
    parent can't tell which of its own matched.
- **Build order.** C3a limen roles, provider kind and wire, with host
  tests; C3b portcullisd `ExecRoleProvider` and the Album mount for it;
  C3c `contacts-ui` (picker sheet and field); C3d Mail's To/Cc/Bcc and
  Calendar's attendees on the field, and Mail's "Add from Contacts" on
  the picker.

**C3a as built.** `limen/src/contacts.rs` (messages, bounds, `ToParent::fits`),
`catalogue::Provider::Pinned`, the two roles and `CONTACT_PRESS_MS`, the
`Launcher::launch_role` hook and portcullis-ipc `ExecRoleProvider { app_id, role,
instance, serves }` (portcullisd still refuses it: C3b). limend checks both
directions (limen.md §2.10). Tests: `limen` unit tests for the wire, and
`contacts_are_drawn_by_a_launched_contacts_and_the_parent_gets_only_answers` in
`tests/daemon.rs` (Contacts' uid can't Provide; field order; no answer before
attach; the picker needs and spends a press, answers once, only asked fields);
four mutants (no `fits`, no press, picker answering twice, Provide for Pinned)
each fail it.

**C3b as built.** portcullisd answers `ExecRoleProvider` only to limend, for
a parent that is a launched app: `launch::role_provider` takes the parent's
person and persona from the registry (`resolve` + `persona` of `serves`),
requires the app pinned for the role (`org.atrium.contacts`), its publisher
pin, `implements` naming the role and a `[roles.pinned] entry`, and returns
the app's uid there and Album's `read/` directory for that persona (Album is
started if need be). The jail (`portcullis_oneshot::as_role`) runs the
pinned entry with no capability, storage, setup or workers of the app's,
128 MiB, and `read/` read-only at `/atrium/sockets/contacts-read`; limend
hands it the channel as for any provider. Album binds a second socket,
`<endpoint>/read/contacts-read.sock` (owner the Contacts uid, 0600), with
the same peer check, served by `wire::serve_read`: Count, List, Get,
GetMany, Prefix, Find, Groups and SamePerson; every write and `Deleted`
(which purges) is refused. Cards come back whole there; the provider keeps
only the asked fields, and limend's `fits` lets nothing else through (no
projection in Album yet). Tests: `album` read-only socket test (every
write refused, store unchanged; mutant `if true` fails it), oneshot
`a_pinned_role_runs_its_own_entry_with_no_capability` (FreeBSD only), limen
launch exchange for `Exec::Role`. portcullisd's handler has no host test
(portcullisd tests don't build on Linux); the VM run covers it.

**C3c as built.** `atrium-contacts/src/provide.rs` holds the rules as models
with no window: `project` (a card leaves as its name and at most 8 values of
the asked fields, cleaned of controls and bidi controls; a value that isn't
clean is left out, never mended), `Picker` (List or Find of 200 rows, toggle,
at most 64, one person asked = the press is the answer, GetMany on Done,
`Picked` in the order chosen, `Cancelled`, nothing after either) and
`FieldModel` (typing, moving among suggestions and Escape emit nothing;
Enter, comma or semicolon commit the suggestion in the keyboard's place, or
what is typed; Tab commits when there is text, else `Left`; Album asked by
the field itself, one ask at a time and at most every 100 ms; the parent's
`Candidates` are merged after the book's, never echoed). The field completes
inline on its one line, so nothing it shows changes its size, and it never
sends `Height`. `src/bin/contacts-ui.rs` is the window: a 560 x 480 sheet or
a 480 x 32 field, Album on a worker thread (Find, then the found cards
through `wire::fetch`), logs only counts. The manifest gains `[roles]
implements = ["contact-picker", "contact-field"]` and `[roles.pinned] entry =
"bin/contacts-ui"`; `scripts/contacts-bundle.sh` takes the new binary.
Tests: 4 model tests and the manifest test; mutants (all fields leave,
no rate, more than 64, a single pick adding a second person after a failure)
each fail them. The side channels the review listed and where each stands:
keys and IME reach only the focused slot (frescod's, checked in the VM run);
no `Height` at all; `Left` only on Tab; candidates never echoed; the slot's
accessibility nodes staying out of the parent's tree is frescod's, checked in
the VM run.
Implementing a pinned role never makes an app a provider limend may start
with its whole manifest: portcullisd's `ExecInstance` rule for a role
provider now counts only roles outside `portcullis_ipc::PINNED_ROLES` (a
limen test keeps that list equal to the catalogue's pinned roles).

**Review C3c taken in** (4b7752d19, no High or Medium). C3c-L3: text typed
by hand is committed only when it is a whole value (`provide::plausible`:
an address with one `@` and a dotted domain, or 3 to 20 digits in phone
punctuation); otherwise Tab sends `Left` and the text stays in the slot, and
Enter or a comma do nothing. C3c-L2: done in b799866c9. C3c-L1 is frescod's
and goes to the VM run: a parent logging every event while the person types
in its slot must log nothing (no frame callback, damage or slot notice).

**C3d as built.** Mail's compose window has a Contacts button at the end of
To, Cc and Bcc. A press opens `contact-picker` over the window
(`Pick { fields: [Email], multiple: true, title: "Add people to Cc" }`, the
press spent by limend); the answer's emails that Mail would send to
(`mail_compose::write::address`) go into that field after what is there, in
place of a half-typed address, each once (`Composer::add_people`). Mail's
manifest embeds `contact-picker`. Test: `tests/compose.rs`
`people_from_contacts_go_into_the_field_they_were_chosen_for`. Calendar has
no attendee field yet (its invitations are incoming only); when it gets one
it uses `contact-field`. Next (C3e): Mail's recipient fields typed in a
`contact-field` slot, with Mail's own history passed as `Candidates`, which
replaces Mail's own completion list there.

**C3e as built.** Each compose window asks limend for three `contact-field`
slots (To, Cc, Bcc), sends `Field { kind: Email }` and Mail's own people as
`Candidates` (`compose::mail_candidates`: most likely first, addresses Mail
would send to, names with controls or bidi controls dropped, at most 200).
A field whose slot came up is drawn as the chosen recipients' chips, each
with a × that takes it out (`Composer::remove_recipient`), then the slot
for the typing; `Chosen` adds the address, after `mail_compose::write::address`
checks it. Without Contacts (no limend, Contacts not installed, refused, or
the slot lost), the field is Mail's own text field with Mail's own
completion, as before. Mail's manifest embeds `contact-field`. Owed: `Left`
(review C3e-L2, fixed): Tab out of the slot gives the keys back to Mail's
window (`OP_WINDOW_FOCUS_PARENT`) and sends limend's `FocusOut`, and Mail
focuses the widget after (or before) the slot with Pergola's new
`App::focus_from(rect, backwards)` (moves focus only, grants nothing);
Ctrl+Enter in the slot commits a whole value and gives the keys back, so
the next Ctrl+Enter is Mail's Send with its own press. Test: `recipients_typed_in_contacts_show_as_chips_that_come_off`.

**Review C3d/C3e taken in** (1a366bf66, d4096413d; no High or Medium).
C3e-L1: Mail asks for a field slot only for a row on screen (Bcc once shown)
and sends its people once, when the slot is attached; a refused or lost slot
means Mail's own fields from then on in that window (limend already caps a
parent at 16 embeds). C3e-L2: above. The chip conditions hold: candidates go
one way, once; the slot sends nothing but committed values and focus.

**Recheck 92cef9e4e taken in.** R-L1: Tab also goes *into* a field slot: Mail marks
each field slot focusable, so it is a Pergola focus stop; landing on it, Mail gives
Contacts' field the keys (frescod `OP_WINDOW_FOCUS_EMBED_AT`) and sends limend's
`FocusIn` (limen.md §6). From, To, Cc, Subject and back walk in order (test
`tab_walks_into_and_out_of_the_fields_typed_in_contacts`). R-L2: `focus_from` takes the
nearest focusable in reading order (smallest y, then x) and wraps, not the first in
tree order. contacts-ui has one widget, so `FocusIn` needs nothing more there.

## 15. The deeper-path VM check (2026-12-23, PASSED 30/30)

`scripts/vm-contacts-check.sh`: Contacts launched by the real portcullisd;
Album in its own jail as `_album` with only `store` and `endpoint`
writable and the store under alice's data (`.album/`, 0700); `contacts
import` of five cards (3.0, 2.1 quoted-printable, 4.0 with an Apple
label, a look-alike, a nameless one) giving 3 added, the look-alike and
the nameless card said, decoded as `_contactsdec`; count, find, show,
edit, export (vCard 4.0), delete and restore; root in Contacts' jail
gets no answer from Album. The picker and the field (C3) need Mail in
the VM and come in a second check.

Passed 30/30 on run 4 (main 4f019eb2d, amd64 KVM guest; evidence
`~/atrium-vm/evidence/contacts-2026-12-23-run4/` on girivs-ubuntu). Runs 1
and 2 found Album's service exec path and argv[0] outside jaild's rules
(acb70d6fe, d341f88ba); run 3's failures were the check's own (a card with
only a phone is one Album keeps).

## 16. C3 in Mail, the VM check (2026-12-23, PASSED 19/19)

`scripts/vm-contacts-mail-check.sh` (after `vm-automount-check.sh`, on the
amd64 Vaahana guest) installs Contacts, its decoder and Mail signed, makes
alice's Personal book of three through the decoder, runs frescod, limend as
`_limen` and forum-wm, seeds a Mail account and opens a compose window. It
passed 19/19 on a9fdd001e (run 5): Mail's To and Cc are typed in Contacts'
`contact-field` slots; `contacts-ui` runs as Contacts' uid in alice's
Personal, in a jail whose only extra mount is Album's read-only socket from
Personal Contacts' own folder; the Contacts button opens the picker
("Add people to To", tagged `system: org.atrium.contacts`), and Enter Enter
gives Mail one person; typing "pri" in To's slot tells Mail nothing, and
Enter adds Priya from the book (To shows "Ana Okafor" and "Priya Raman",
names only); no log but the vCard's own names an address; nothing
panicked. The runs fixed jaild refusing the read-only mount of
`/var/run/atrium/album/*/read` (now in `ro_patterns`), and the check itself
(the book is made before limend starts the providers, a fresh Mail store
each run, Mail's lines read from its launch's own output).
