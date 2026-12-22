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
