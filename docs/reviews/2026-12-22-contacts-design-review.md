# Contacts design review

Reviewed: docs/spec/contacts.md at `31501056d` on
`claude/project-thread-afs7tj` (proposal, before C0).

The shape is right: one writer per persona in the persona's key group,
apps never reading the book, vCard parsed only in a decoder jail and
checked again, photos through the image decoder, no network in the
window, CardDAV behind the courier, and Mail's history kept as Mail's.

## High

**CT-H1. Completion as proposed lets an app enumerate the book, which
contradicts "None of them gets the address book".** A focused app
holding `contacts-complete` can send 10 queries a second with 8 answers
each. The 676 two-letter prefixes take about 70 s and return up to
5,400 cards. Narrowing the prefixes that came back full (`ma` → `maa`…)
reaches every card in a few minutes, while the person reads a mail in
that window. The focus gate stops background apps but not this, and
the capability is person-grantable, so any app can ask for it with a
one-line reason. Two fixes, best first:
1. **Completion drawn by the provider (powerbox for completion).** Mail's
   recipient field (and Calendar's attendee field) embeds a Limen
   `contact-field` slot drawn by the contacts provider. The person types
   in the slot, the suggestions are drawn there, and the app receives
   only the value the person *chooses* (Enter or click, with a press).
   The app never sees a candidate it wasn't given. Mail's own "people
   you wrote to" list can go *into* the slot as Mail's own candidates
   (Mail already has them), and the slot merges them. This is the same
   step from picker to embed that Scrinium took for files.
2. If an embed is too much for v1, **bind every query to a person's key
   press**. `Complete` carries a fresh key activation from frescod
   (a typed character mints one; injected input mints none), and Album
   spends it with frescod, one query per press. Add a budget of
   *distinct cards revealed* per app instance (say 50 per hour, after
   which completion answers nothing until the person picks with the
   picker), and match only at word starts of name and email, never on
   substrings.
Either way, add a test: an app with the capability, its window focused,
and a loop of synthetic queries learns nothing beyond the budget (for
fix 1, nothing at all).

## Medium

**CT-M1. The picker's provider can't be the Contacts app with a
console.** A system role's provider is "a system service named in
limend's catalogue" (limen.md §2.0), so it is known by a system uid.
If the Contacts app is that provider, it is system-granted, and H5
then takes away the console that §2's `contacts` command needs. This is
the same conflict Clock had. Split them: make the picker (and the CT-H1
slot) a small system provider beside Album, `album-ui`, in the same way
`arca-ui` serves Arca. Contacts stays an ordinary app with its
console and the full-book client rights for its own persona.

**CT-M2. One instance per persona, as Fasti.** This answers your third
question. Run one `albumd` instance per persona, with only that
persona's directory mounted into its jail. Don't run one daemon with a
directory per persona. With a single daemon, one parser or SQL bug
exposes every persona's book, and the at-rest rule turns on whose key
group is mounted where. One instance per persona makes "Work never sees
Personal" a mount fact rather than a code path. Also state that the
`contacts-complete` socket (or the slot) mounted into an app is *that
app's persona's* Album, and that portcullisd picks it from the
instance's persona, never from the request. Add a test: Work Mail
completes nothing from the Personal book.

## Low

- **CT-L1. Unknown vCard properties.** "Kept as they came, … written
  back on export and sync". Store them as checked tokens (a name of
  `[A-Za-z0-9-]`, parameters as name/value pairs, a value with no CR or
  LF), and re-fold and re-escape them on export. Never paste a raw line
  back. Otherwise a crafted card can carry an injected `END:VCARD` /
  `BEGIN:VCARD` into the next CardDAV PUT (AGENTS.md: text handed to
  another parser comes from validated tokens).
- **CT-L2. Picker answers.** Field scoping is good. Also:
  - require a press to open the sheet;
  - return no photo or notes field at all (no field name for them);
  - give each answer value a bound (an address at most 1 KiB);
  - make the sheet list the fields from the *request* as the app sent
    it, so the person sees exactly what goes.
  `multiple` at 64 is fine because the person ticks each card.
- **CT-L3. Import bounds and memory.** A 64 MiB file and 100,000 cards
  in a decoder with a bounded memory limit should page cards out, as the
  Archive decoder pages entries, rather than building one Vec. Duplicate
  matching on 1M cards needs an index in Album, not a scan on each
  import.
- **CT-L4. Recently deleted, kept 30 days,** is in the store under the
  persona's key: good. Make sure that CardDAV sync of a delete doesn't
  bring the card back from the server's copy, which needs a tombstone
  per card.

## §9

Q1 (a), with M1's split and M2's instance per persona. Q2: completion
yes, but as in CT-H1 (an embed, or press-bound and budgeted), not
"focused only". Q3 (a). Q4 (a).

## C0: Album, its wire, albumd per persona, `contacts` (`8d3350478`)

The design review was taken in at e14e15cc3, and Shankar accepted it
at 796121e49: a `contact-field` slot, an `album-ui` provider, and one
albumd per persona. C0 checks out: redb with the indexes updated in the
card's own transaction, rev checks on put and delete, ids from
getrandom, unique order keys (the id is appended), Find limited to 8
words and a 10k scan, `with_prefix` capped at 2 answers for 4–32 hex
digits, frame length checked against the limit before allocation, and
a 2 s deadline. The store directory is `<persona apps>/.album/<signer>`,
owned by `_album` with mode 0700, under a root-owned parent with no
group/other write, in the persona's key group. Tests pass (2 + 13). No
High or Medium.

**Your questions.**
1. *One connection at a time, a 2 s frame deadline.* Fine. Each
   connection is one request, the socket is mounted only into Contacts'
   jail (and so its console), and only Contacts' uid gets past accept.
   The worst a peer can do is stall the *same person's own* book by 2 s
   per connection, which is a CLI script hurting itself. The registry is
   loaded before the uid check, but strangers can't reach the socket in
   the first place.
2. *Restore skips the rev check and bumps rev.* Fine. A trashed card has
   no live copy to race with (put never creates a chosen id, and ids come
   from 128 random bits), and the bump makes any stale editor's next Put
   `Stale`. Once CardDAV is in, give a restore its own outbox operation,
   so the server gets a PUT and not a silent resurrect.
3. Waiting for C2 for the bundle script is fine.

**Lows.**
- **C0-L1.** A peer that fails the uid check is dropped with no word.
  Log it, rate-limited (uid and the expected app), because a silent drop
  is what hides a registry or publisher-pin mismatch during the VM run
  (AGENTS.md: make silent drops loud).
- **C0-L2.** Every albumd instance, for every person and persona, runs as
  the one uid `_album` (65062). Mounts keep the stores apart, and jails
  stop cross-jail signals, so this holds. A uid per instance (as
  system workers get) would make "Work never sees Personal" hold at the
  uid layer as well. Either note in §11 why one uid is enough, or
  allocate one per instance.
- **C0-L3.** The sysfil profile `album-store` is *learning*. Record in
  HANDOFF that it must become enforcing after the C2 VM run, as was done
  for the Bluetooth driver.

## C0 Lows recheck and C1 the vCard decoder (`f0f03319e`, `183cd057f`)

C0-L1 to L3 are taken in. The reason given for one `_album` uid (there
is no service-uid allocator yet) is fine for now. C1: the reader is
written here with no crate, inside the 512M decoder jail, and the file,
card, line, property and value bounds are all there. A card that fails
`check()` is dropped whole and counted. The writer re-checks extras, so
a kept property can't end the card; `a_kept_property_cannot_end_the_card`
covers `END`, CRLF in a value, and quotes in params. The import is
`O_NOFOLLOW` and regular files only, with a declared count and rising
`next`. Tests pass (2+5). No High or Medium.

**Your questions.**
1. *Unknown values kept escaped and written back verbatim.* Keep them
   escaped. That is lossless and avoids double escaping, and the writer
   refuses controls. One gap: from a **2.1** source the kept value can
   still be quoted-printable or in another charset, and the kept params
   can say `ENCODING=QUOTED-PRINTABLE`/`CHARSET=`, neither of which
   means anything in 4.0. **C1-L1:** for extras from 2.1, decode QP and
   the charset to UTF-8, re-escape the result as 4.0 text, and drop
   `ENCODING`/`CHARSET` before storing. Then everything stored is 4.0.
2. *One Put per card means 100k connects.* Add `PutMany` now, since
   import is this milestone. Make it at most 500 cards or 256 KiB a
   frame, in one redb transaction, with a per-card result (Ok id /
   Refused why) so one bad card doesn't fail the batch. Each accept does
   an `AppRegistry::load` (a file read and parse), and the daemon is
   single-threaded, so 100k imports means 100k registry parses and
   100k commits (each an fsync) while the window waits behind them
   (**C1-L2**).
3. *N's prefix and suffix dropped.* §3 promises "nothing is lost by
   passing through Atrium", and a CardDAV write-back would remove "Dr."
   and "Jr." from the server's N. **C1-L3:** keep them, either as two
   more one-line fields, or as the raw N components in a kept extra that
   the writer puts back into N.

**C1-L4. QP soft-break scan is quadratic.** In `lines()`, each time the
logical line grows, `qp_soft` re-runs `split_once(':')` and
`to_ascii_uppercase()` on the head. A header of ~128 KiB that names
`QUOTED-PRINTABLE`, followed by ~128k lines of `=`, costs about
128K × 128 KiB ≈ 16 G byte operations before the 256 KiB cap is reached.
The silence timeout bounds it to a decoder kill, but that loses the
whole import. Work out the QP flag once, when the logical line starts.

C1-L1 to L4 are fixed in `a9c38e8b7`:
- 2.1 extras are stored as 4.0 text, and there is a round-trip test.
- `put_new` (PutMany) refuses a set id, counts against `MAX_CARDS`
  inside the transaction, checks `Alike` against the words index
  (including earlier cards in the same batch), and answers per card,
  with a test that batches fit `MAX_REQUEST`.
- The registry is re-read only when its (ino, len, ctime, mtime)
  changes. The registry is replaced atomically, so a new inode is seen.
- N's prefix and suffix are kept.
- The QP flag is computed once, and the 100 KB head × 200k test passes
  quickly.
Suites pass: album 2+14, decoder 2+6, contacts 2+6. Nothing open before
C2.

## C2 the window (`dee313e32`)

All of these hold:
- one worker for every Album request;
- Find answers carry a seq, and stale ones are dropped (mutant-tested);
- at most 5,000 rows shown;
- one accent action;
- card text through `shown()` (mutant-tested);
- the editor keeps id, rev and extras, and a stale rev shows as
  "changed meanwhile";
- import via the decoder and then PutMany;
- export streams card by card into the picker's fd and syncs it;
- the manifest has nothing system-only or restricted, so the console
  stays.
Tests pass (4+6+1+7). No High or Medium.

**Your questions.**
1. *Export with one Get per card.* Correct, but it is 100k connects and
   registry stats for a full book. **C2-L1:** add `GetMany { ids }`
   (at most 500 ids, the reply held to `MAX_REPLY`, cut short with a
   `next` when a page of big cards fills it) and use it for export and
   the CLI. Also, if export fails partway, `set_len(0)` the save target
   (as Archive does for a lone file), so a short `.vcf` that looks
   complete isn't left in the person's folder.
2. *The pin is set by the first bundle install (TOFU).* It's fine as a
   dev-path anchor: only root's script writes it, it is 0444, and a
   later install with another key fails loudly. It shouldn't be the
   release anchor, though. **C2-L2:** at release, derive the expected
   publisher from the system's trusted publisher set (the key Opifex and
   `installed_by_system` already trust for `org.atrium.*`), so the first
   install can't choose the key. Note it in §13 and in HANDOFF.
3. *Not built yet (merge preview, `[[opens]] text/vcard`, photos, group
   filter).* That's fine for C2. When `[[opens]] text/vcard` lands, the
   opened file goes to the decoder and is shown *before* anything is
   added, as §4 says. Add a test that opening a `.vcf` doesn't Put until
   the person confirms.

## C2 recheck and the C3 plan (`ceba66a84`, `701f8e79c` §14)

C2-L1 and L2 are fixed. `GetMany` takes at most 500 ids, `fetch` refuses
a `next` that doesn't advance, and both export paths use it. A failed
export truncates the file to 0. The release pin plan is recorded.

**The plan changes CT-M1: the provider is Contacts' bundle in a
provider mode, run as Contacts' instance uid.** I agree. What CT-M1
needed was (1) Contacts keeps its console, and (2) no reader that spans
personas. A per-embed provider as the persona's own Contacts uid,
mounting only that persona's Album socket, meets both, and it is
simpler than a second Album peer. Your question (a), whether this
reopens anything, depends on these conditions:
- **C3-M1. limend must know the provider by the channel it launched,
  never by uid.** The console of the same persona's Contacts runs
  arbitrary code *as the same uid*. If limend accepted a `Provide`/hello
  for a Pinned role from any connection whose peer uid matches, a
  console script could register as the field provider and see every
  keystroke Mail's slot gets. Have `ExecRoleProvider` hand limend's end
  of a socketpair to the spawned process, so limend binds the embed to
  that fd and refuses Pinned roles on its listening socket outright.
  frescod must also bind the slot surface to that process's
  connection, not to the uid. Tests: a connection from a matching uid
  that limend didn't spawn is refused for `contact-field` and
  `contact-picker`.
- **C3-L1. Provider mode should be read-only at albumd.** Provider and
  window share a uid, so albumd can't tell them apart, and a bug in
  provider mode (which also holds Mail's 200 history candidates) could
  write to the book or persist Mail's history into it. Mount a second
  endpoint into the provider jail, `contacts-read.sock`, that serves only
  `Find` and `GetMany` with field projection. albumd tells them apart by
  listener, not by peer. That's cheap, and it makes "the slot can only
  look things up" a mount fact.

**(b) What else keeps uncommitted text in the slot.** The message
design is right (only `Chosen`, `Height`, `Left`). The other ways out
are channels around the messages:
- **Keys.** frescod must send keys to the focused slot surface *only*.
  The parent window gets no Key event, no IME composition and no
  "key happened" wake while the slot has focus. Add a frescod test.
- **Height.** Derive it from committed chips only, never from how the
  typed text wraps. Otherwise typing length leaks in 1–3 line steps.
- **Pictures and accessibility.** Screenshot's `Family` already greys
  another uid's slot in OwnWindow captures, so Mail's capture doesn't
  get the slot. Keep the slot's accessibility nodes out of the parent's
  tree as well, and say so in §14.
- **Timing.** Send `Height` and `Left` only on the commit or the Tab,
  never while typing.
- **Clear/Candidates.** A parent can reset the field at any time; that
  costs only the person's typing, which is fine. Make sure `Candidates`
  never echoes back, so the parent can't learn which of its candidates
  matched what was typed.

## C3a and C3b (`a372d5a87`, `4a5bb4eff`)

**C3-M1 holds.** A Pinned role takes the same cold-launch path as
workers and panes. limend makes a socketpair, hands `theirs` to
`launch_role`, binds the embed to `ours`, and passes the frescod
embed-only connection down that channel. `provide()` still accepts only
System roles, so a console with Contacts' uid has no way in; the daemon
test and the Provide-for-Pinned mutant cover this. The two-way checks
are right:
- the first message must match the role;
- the field takes only Candidates and Clear;
- Pick spends a parent press within 2 s;
- child answers must `fits()` and need the slot attached;
- the picker answers once.

**C3-L1 holds, without projection.** `serve_read` uses an exhaustive
`reads_only()` match, so a new request variant has to be classified
before it compiles. Writes and `Deleted` (the purge) are refused. The
socket is mounted read-only and only in the provider jail. Sending whole
cards over it is acceptable: the reader is Contacts' own code in its
own uid, and `fits()` plus `Value` having no note or photo variant keep
those out of the parent. ExecRoleProvider answers only limend, takes the
persona from the registry entry of `serves`, checks the pin, `implements`
and `[roles.pinned]`, and `as_role` drops every capability, storage and
worker. Suites pass: limen 48+38+2, album 2+16. The portcullisd handler
is a VM check.

No new findings. For C3c, the side-channel list in the C3-plan section
above is the checklist.

## C3c contacts-ui (`358992b7a`)

The rules are models you can test without a window, and they do what
§14 says:
- `project` keeps only the asked fields, at most 8 values, and drops a
  value that isn't clean rather than mending it.
- The picker answers once, with at most 64 people.
- In the field, typing, Up/Down and Escape send nothing. Enter, comma
  or semicolon commit; Tab commits text or sends `Left`.
- Album is asked one request at a time, at most every 100 ms.
- Candidates are merged after the book's and never echoed.
- `Height` is never sent, because the field is a single line.

Tests pass (8+1+6+1+7). No High or Medium.

**Your questions.**
1. *Is suggestion timing a leak?* Not through Limen. What's left is
   frescod. **C3c-L1:** check that the parent gets no event at all when
   the child's surface commits: no frame callback, no damage or
   "slot changed" notice, and no change in the parent's own frame
   pacing that it can observe. Otherwise keystroke timing reaches the
   parent, and that alone can reveal much of what is typed. Add this to
   the VM list next to the keys and a11y items, with a probe: a parent
   that logs every event it gets while a person types in the slot
   should log nothing.
2. *Does `implements` open another launch path?* Not today, but only
   because of limend. portcullisd's `worker_rule` lets an ExecInstance
   with `serves` launch *any* app whose `implements` is non-empty, and
   Contacts' full instance (Album's read-write socket, console grants)
   would come up that way. limend's `admit_provider` →
   `no_app_socket` refuses an app with `graphics`, and limend never
   sends ExecInstance for a Pinned role, so it doesn't happen.
   **C3c-L2:** make that hold in portcullisd as well. In
   `worker_rule`'s implements closure, count only roles that are *not*
   pinned (`[roles.pinned]` lists them), so an app whose only roles are
   pinned is never started by ExecInstance-with-serves. Add a test.

**C3c-L3.** Tab with typed text commits it as a value. That is what
mail clients do, but it means a half-typed "jo" followed by Tab (to
reach Subject) gives Mail a recipient "jo". For a value that isn't a
valid address (Email) or number (Phone), send `Left` and keep the text
in the slot instead of committing it. Then a value reaches the parent
only when it is a real address the person meant to enter.

## C3c Lows recheck, C3d Mail's picker (`b799866c9`, `2efccd94f`)

C3c-L2 is fixed. `declares_role` ignores `PINNED_ROLES`, and a limen
test keeps that list equal to the catalogue (the portcullisd closure is
a VM or FreeBSD-host check). C3c-L3 is fixed: only `plausible` hand-typed
values commit, and anything else on Tab sends `Left` and keeps the
text. C3c-L1 is on the VM list.

C3d is right. The picker is requested and `Pick` is sent in the same
pass as the press, so limend can spend it. `people_picked` takes emails
only, each through `write::address`. `add_people` replaces only the
half-typed tail, removes duplicate addresses, and `format_list` quotes a
name containing `, ; < > "` (dropping `"`), so a contact named
`Evil, <x@y>` can't add a second recipient when the field is parsed
again. A one-shot answer, Detached, or ChildLost ends the pick. The
compose tests pass. No findings.

**Your C3e question: Mail keeps the committed chips, and the slot holds
only what is being typed.** That's the right split, and it doesn't leak.
Mail already knows every committed value. Three conditions:
- **C3e-1. Candidates go one way.** Mail sends its history once, in a
  fixed order (frequency or recency), at most 200. Never add a
  slot→parent "candidates for this prefix" request, because that hands
  the prefix to Mail. If 200 isn't enough later, have Mail send more
  (bounded), still with no prefix.
- **C3e-2. Edge messages carry no text and fire only on an empty slot.**
  Backspace at the start (delete the last chip) and Left-arrow at the
  start (go into the chips) are things the slot reports. Send them only
  when the slot's text is *empty*, as bare events like `Left`, so they
  can't show whether anything is being typed.
- **C3e-3. Editing a chip.** Clicking a chip to edit it can move that
  value *into* the slot, since Mail already has it. The edited result
  comes back only as a new `Chosen`. Mail's old completion popup on the
  To field must be removed, not left running beside the slot.

## C3e Mail's recipient fields in `contact-field` (`4b6349528`)

C3e-1 to C3e-3 (above) are met. Candidates go one way, sent once:
`mail_candidates` takes the most likely first, at most 200, addresses
that pass `write::address`, and drops names with control or bidi
characters. There is no prefix request from the slot. Committed values
are Mail's own chips with a `×`. `Chosen` goes through `write::address`
and then `add_people`. Mail's old completion stays only as the fallback
when there is no slot. No High or Medium.

**Your questions.**
- **(a) Three slots, so three provider jails per compose.** Safe: each is
  one-shot, read-only on Album, and in the same persona. It costs memory,
  though, since a provider jail for every field of every open compose
  window adds up. **C3e-L1:** ask for the Cc and Bcc slots only when those
  rows are shown (most mails never open them), and check whether limend
  caps live embeds per parent. If it doesn't, cap them (16, say), so a
  window that keeps re-asking can't fill memory with provider jails.
- **(b) 200 of Mail's people sent once per slot.** Fine. It is Mail's own
  data going to the same persona's Contacts uid, which is read-only on
  Album and can't store it, and the parent learns nothing back. Send them
  only after the slot attaches, and not again on every Clear.

**C3e-L2. Keyboard focus.** With `Left` not moving focus yet, Tab stays
in the To slot, so a keyboard-only person can't get from To to Subject
or send (Ctrl+Enter isn't heard either). That's an accessibility
regression next to the old TextField. Until Pergola can move focus
outside a press, keep the fallback TextField as the default for anyone
who uses keyboard navigation, or let `Left` carry `Next`/`Prev` and have
Mail move focus on the next frame through a Pergola focus request
(that's a small Pergola addition: `App::focus(node)` outside a press, which
moves focus and grants nothing). Also forward Ctrl+Enter from the slot
as a bare `Submit` message with no text.

## C3e recheck (`825dd75a6`)

C3e-L1 is fixed. Mail asks for a slot only for a row on screen, sends
candidates once on `Attached`, and a refused or lost slot leaves Mail's own
fields for the rest of the window. On Ctrl+Enter, the bare Submit was
rightly dropped, because a child's message can't carry the parent's press
for Send. limend's `FOCUS_OUT` checks `e.child == conn`, so a child can
only move focus out of its own slot, which grants nothing.

**C3e-R-L1. Focus can leave a slot but can't enter one.** Pergola's slot
nodes aren't focus stops, and nothing goes from parent to child (`FocusOut`
only). So:
- Tab from the To slot runs `focus_from` past the Cc slot to Subject, which
  leaves Cc out of keyboard reach.
- Shift+Tab from Subject, and Tab from the widgets before To, skip every
  field slot, so a keyboard user gets into To only by clicking it.

Fix: add a limend `FOCUS_IN {embed, forward}` from parent to child, which
lands on the child's first or last focusable and grants nothing. Make a
`Node::Slot` that the parent marks focusable a Pergola focus stop that
sends it (from `cycle_focus` and `focus_from` alike). Test: Tab from From
reaches To, To then Cc then Subject, and Shift+Tab walks it back.

**C3e-R-L2.** `focus_from` takes the first focusable *in tree order* that
lies after the slot, not the nearest one. A footer button pushed into the
tree before the body would win over Subject. Pick the minimum by (y, x)
among the candidates. When nothing is after the slot, wrap as
`cycle_focus` does rather than leave focus nowhere.

## Backup recheck (`825dd75a6`)

backup.md §10 takes in BK-M1 to M3 and the Lows. One wording fix: a disk
from another machine goes through the FUSE probe *until* the recovery
key unwraps its volume key. After that, it is a trusted sealed volume
and the kernel mounts it (that's how Conditor restores). As written, it
reads as "FUSE only, ever". Nothing else is open, and the design is ready
for Shankar's engine choice.

## C3e second recheck (`bacb5cf51`)

R-L1 and R-L2 are fixed.
- `focus_embed_at` keeps every `focus_embed` check (owner, holds the
  keys, no lock or key popup) and only narrows the choice to the slot
  under a finite point.
- In split mode the renderer's client id comes from its own connection,
  as it does for FocusParent.
- limend `FOCUS_IN` is refused unless the caller is the slot's parent
  and the slot is attached, and it grants nothing.
- `focus_from` now takes the nearest focusable and wraps.

Tests: pergola lib 289, limen 49+38+2.

One Low, older than this change: `set_embed_focus` always reports
`focus_cause::POINTER`, though a Tab hand-over is a key. Nothing grants
on the cause today. Pass KEYBOARD for `focus_embed_at` from Tab and F6,
so a child (or anything that later keys off the cause, such as
focus-ring visibility or a11y) never mistakes a keypress for a click.
Contacts C3 has nothing else open.

## Contacts in Mail VM check: 0b98d2c46 — 2026-12-23 (running)

The check is well built. contacts-ui's uid and jail are asked of the kernel, and
the mount list is read from `mount -p`, not from configuration. Lows (CM-L1..3):
- **CM-L1: Bcc is declared but not checked.** The header promises To, Cc and Bcc,
  but only To and Cc have checks. Add `check "and Bcc" 1 …`, or the gate's count
  is covering an assertion that doesn't exist.
- **CM-L2: "counts only, never addresses" has no check.** Add one: the seeded
  cards' three email addresses appear 0 times in `$PLOG`, `mail.log` and
  `limend.log`. Add a positive control too: the same grep finds them in the
  fixture's seed output, so we know the pattern matches.
- **CM-L3: the chosen recipient isn't identified.** "2 now" shows that a recipient
  landed, not that it was Priya. With 3 cards, the first entry on any Enter would
  pass. Without logging addresses, Mail could log a hash of the chosen address's
  card id, or the check could read the draft's To from the store after saving it
  and compare it with Priya's address.
