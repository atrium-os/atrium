# Mail: Atrium's email app

**Status: accepted 2026-11-16** (Shankar: "Accept as recommended", all of §17 D1–D8 as
recommended, after review additions §6.4, §11.4, §11.7, §12, §12.1, §15). M0 built (codecs, sender checks, HTML, jail format); M1 mail courier built on the host; M2 engine, sync and a minimal window built on the host; M3 full UI built on the host; M4 compose and send built on the host; M5 attachments built on the host; M6 search, lists, screener, Later and notifications built on the host; M7 S/MIME, JMAP and OAuth (Microsoft) built on the host; account setup, background sync and send, and a settings window built on the host; M8 lanes, cards, private addresses and OpenPGP built on the host (big-file links and local assistance wait on platform pieces); DKIM/DMARC lookups through Nuntius built on the host; push by IMAP IDLE and JMAP EventSource built on the host; IMAP and JMAP sync and sending run in a jailed worker; recipient completion from an address book built on the host; quick filters, grouping, and Later's overdue rules, Dropped list, weekly look, flags from other clients and `$Snoozed` built on the host; grouping kept per folder, by lane, and filters saved as smart folders built on the host; server-side search built on the host; the rest of the notification settings (weekend quiet, replies through, the digest, the review's time) built on the host; first-contact and look-alike notes built on the host; notification buttons built on the host; the Ctrl-K command palette built on the host; the medium and narrow window sizes built on the host; the address book's People section built on the host; a scrolling Settings window and the single-key switch built on the host; recipients outside the company pointed out in Work built on the host; company link scanning kept in Work built on the host; export as mbox built on the host; import from mbox built on the host; Junk and Not junk teaching the server built on the host; the person's own rules built on the host; automatic replies for JMAP accounts built on the host; rules and automatic replies on IMAP servers through ManageSieve built on the host; the automatic reply's first day and multi-line text built on the host; a Junk button on the reader, "Always…" rules from the reader and rules run over mail already here built on the host; the palette in compose windows, chips on search results, and other small leftovers built on the host; Open with… for attachments and Report phishing built on the host; icons on the medium window's rail, phishing reports to the company in Work, and files across mail built on the host; search operators sent to the server and rules on JMAP servers through JMAP Sieve built on the host; filters changed on the server kept (with Replace) and the automatic reply through JMAP Sieve built on the host; company domains, import progress and given-up uploads, and the changed filters shown built on the host; ManageSieve passed against Pigeonhole on the host and on the FreeBSD VM; key hints hidden with single keys off, the company's own link scanner and the Files view's counts built on the host; OpenPGP keys listed with Forget, and expired and revoked keys never encrypted to, built on the host; unread counts per lane, S/MIME CAs you add and the certificates list built on the host.
**Asked by Shankar (2026-11-15):** "Let's build specs for an email app for atrium. What can
we do to make the email experience better in addition to all the secure features we do for
atrium?"

**Name.** Plain, per [NAMING.md](../NAMING.md)'s foundation-app rule: **Mail**, binary
`atrium-mail`, bundle `org.atrium.mail`. Its helper processes are `mail-*`.

Related: [arca.md](arca.md) (credentials, couriers), [nuntius.md](nuntius.md) (fetching),
[atrium-navigator-threat-model.md](atrium-navigator-threat-model.md) §2.3, §2.4, §2.10,
§2.11, §2.12 (hostile documents, images, links, deception), [limen.md](limen.md) §2.1
(`doc-viewer`), [opening-links.md](opening-links.md) (Monstrator), [opening-files.md](opening-files.md)
(attachments, quick look), [scrinium.md](scrinium.md) (picker), [folium.md](folium.md) and
[officina.md](officina.md) (attachments, rich text), [sigillum.md](sigillum.md) §10.2
(S/MIME), [personas.md](personas.md) (Work and Personal), [vpn.md](vpn.md) §9.3 (sign-in
pages, tunnels), [tabellarius.md](tabellarius.md) and [tabula.md](tabula.md) (push,
notifications), [insula.md](insula.md) §11 (background work),
[atrium-navigator-legacy-web.md](atrium-navigator-legacy-web.md) §11.8 (why a native mail
app beats webmail), [LICENSING-POLICY.md](../LICENSING-POLICY.md).

## 0. What makes it better, not only safer

Shankar asked for these first. Each is one line; the section that carries it is in the last
column. §17 D1 asks which go into the first release; my recommendation is the **v1** column.

| # | idea | what the person gets | v1? | § |
|---|---|---|---|---|
| E1 | **Undo send, send later, and *Later* that never rots** | a 10 s window to take a message back; send at 8:00 tomorrow; set a thread aside for Reply / Read / Do / Waiting with a time it comes back, auto-closed when you reply or they do, a daily review so nothing flagged is forgotten | yes | §9.3, §11.4 |
| E2 | **Instant search that finds things inside attachments** | type and see results as you type, across all accounts of a persona, including text in PDFs and office files; a saved search becomes a folder | yes | §11.2 |
| E3 | **Conversations that read well, or a plain timeline** | per folder: threads or strictly chronological messages; quick filters (Unread, To me, Needs reply, Has attachment); optional grouping by date, sender or account; quoted text and signatures folded, a "new since you last looked" line, every file in the thread in one strip at the top | yes | §11.1, §11.7 |
| E4 | **One-press unsubscribe and a newsletter lane** | a real unsubscribe button (RFC 8058) on every list mail, newsletters read with the Navigator's reading settings (text size, dark, comfortable) | yes | §11.3 |
| E5 | **Quiet notifications** | alerts only for people and threads you are in; everything else waits for the times you pick ("9:00 and 17:00"); no storm of pings after a network drop or sleep, one silent catch-up summary instead; quiet hours per persona (no Work mail after 19:00); a sound per account | yes | §12 |
| E6 | **Screener for first-time senders** | mail from someone new waits in a "New senders" list until you press Accept once; nothing from them bothers you before that | yes, off by default | §11.3 |
| E7 | **Attachments as first-class things** | quick look without opening an app; "every file from Priya"; save straight into the right persona's folder; big files sent as a share link instead of 25 MB of base64 | yes (share links later) | §8 |
| E8 | **Setup with just an address, usable in seconds** | type your address, sign in, done: servers found by autodiscovery; the inbox usable in seconds while the rest fills in politely, no gigabyte downloads; import mbox/Maildir; export everything any time | yes | §5.1, §6.4, §6.5 |
| E9 | **Keyboard-first, offline-first, fast at a million messages** | every action has a key and a command palette; everything works on a plane; lists scroll smoothly at any size | yes | §15, §6 |
| E10 | **Lanes computed on the machine** | People / Updates (receipts, shipping, travel) / Newsletters, sorted by rules you can read and change, never by a cloud | later | §11.3 |
| E11 | **Cards for invites, receipts and trips** | a calendar invite shows Accept / Maybe / Decline in the message; flights and orders become a short card | invites v1, cards later | §14 |
| E12 | **Private reply addresses** | a different address per site or sender on your own domain, and replies go out from the address the mail came to | later | §13.3 |
| E13 | **Thread summaries, on this machine only** | a three-line summary of a 40-message thread, by a local model, never sent anywhere; opt-in | later | §11.5 |

The security work is in every section, but the list above is what a person notices in a
week of use. None of it needs a server of ours.

## 1. Short answer

- **Mail is a native, jailed Pergola app**, one instance per persona (Mail · Work,
  Mail · Personal). It never renders a webmail page and runs no script from any message.
- **It never holds a password or token.** IMAP and SMTP connections are made by an Arca
  **mail courier**: a jail per account endpoint that does TLS and authentication with the
  secret, then carries the session for Mail's sync process, refusing any command that would
  log in again. JMAP is HTTP, so the existing courier serves it unchanged.
- **Nothing that parses a hostile message has network.** A sync process (network only to
  its courier) moves raw messages into the local store; a **parse jail** with no network
  and no files decodes MIME, checks DKIM/DMARC, and turns HTML into an Atrium document;
  the Navigator's document worker shows it in a Limen `doc-viewer` slot.
- **Remote content is off.** No remote image, font or style is fetched unless the person
  asks, per message or per sender; then everything is fetched once through Nuntius, without
  cookies or referrer, and kept with the message, so reading it again tells nobody. Hidden
  pixels are never fetched at all.
- **Links show where they really go** (redirect wrappers and tracking parameters peeled
  off for display), and open through Monstrator on a press in Mail's own chrome.
- **Who sent it is shown from what was verified**: the domain that DKIM/DMARC proved, a
  first-time-sender note, look-alikes of people you write to, and a mismatched Reply-To.
- **Attachments never run.** They open through the opening-files rules (quick look, the
  type's default app, a narrowed descriptor) and save through Scrinium with their origin.
- **S/MIME signing and encryption** with keys on tokens (Sigillum) or in Arca; OpenPGP
  later with a permissively licensed library.
- **Everything is local-first**: a full offline copy, local search, local rules, local
  lanes. Mail talks to the person's own mail servers and to nothing else of anyone's.

## 2. What exists that Mail builds on

| need | existing piece | gap Mail adds |
|---|---|---|
| secrets | Arca: items with a bound recipient, couriers per endpoint (arca.md §5), app-held as a fallback (§4.3) | the mail courier: IMAP/SMTP session courier (§5.2) |
| fetching remote content | Nuntius: jailed, address-pinned, no LAN, `net-fetch-sites` | none; Mail's engine holds a Nuntius |
| showing HTML safely | `navigator-normalize`, the document profile, the jailed document worker, Limen `doc-viewer` | a `doc-viewer` load with resources supplied by the parent and a "no remote" mode (§7.3) |
| opening links | Monstrator, `LINK` presses, `[[links]] schemes = ["mailto"]` | Mail declares `mailto`; Mail sends `https` links to the Navigator (opening-links.md §7 "links into the Navigator" still to build) |
| attachments | opening-files (types, `[[opens]]`, quick look), Folium, Officina converters in throwaway jails | open from a descriptor that is not a file in a folder (§8.2) |
| saving | Scrinium picker, `EMIT_FD`, persona places | none |
| signing | Sigillum §10.2 `identity.certificate`, Arca keys (`arca_sign`, `arca_decrypt`) | S/MIME glue (§10) |
| work and personal | personas: an instance per persona, persona Arca, persona route | nothing new; Mail follows the instance model |
| notifications | Praeco + Forum toasts | notification actions (tabula.md §5.5) for Archive / Reply |
| background | insula.md §11 resident background | none; sync runs as Mail's resident background |
| rich text compose | `officina-text`, Tabula HTML subset | a compose profile (§9.1) |

The test mail app (`org.test.mail`, used by `navigator-confined-vm.sh`) shows the
`mailto:` path works end to end. Mail replaces it as the system's `mailto` app; installing
it still sets no default (opening-links.md §4.4) except on a fresh system where it is the
only mail app and Atrium ships it.

## 3. Threats

Who attacks a mail app, and what they want.

1. **A hostile message** (anyone can send one): code execution through MIME, charset,
   HTML, CSS, image or attachment parsers; or reading other mail through a bug.
   *Answer:* every parser runs in a parse jail or the document worker, one message at a
   time, no network, no files, no other message (§7.1). Mail's own process never parses
   message bytes.
2. **Tracking** (senders and their mail-service vendors): open pixels, unique remote image
   URLs, tracked links, read receipts. *Answer:* no remote fetch without asking; hidden
   images never; links shown peeled; MDN read receipts never sent automatically (§7.4).
3. **Phishing without a bug**: display-name spoofing, look-alike domains, "your password
   expires" pages, invoice fraud by a changed Reply-To. *Answer:* sender shown from
   verified facts, warnings drawn by Mail's chrome (never by the message), the destination
   of every link shown before it opens (§7.5, §7.6).
4. **Credential theft**: the mail password is the recovery path for every other account
   (legacy-web §11.8.2). *Answer:* the password or token lives only in Arca and the
   account's courier jail; Mail and its sync process never see it (§5.2).
5. **A hostile or compromised server** (the person's own provider, or a man in the middle):
   malformed IMAP responses, STARTTLS stripping, a fake server from autodiscovery.
   *Answer:* the IMAP/SMTP client parser lives in the sync jail, which holds only that
   account's mail; implicit TLS by default, STARTTLS only when required and never
   downgraded; autodiscovered servers are shown and confirmed when they are not under the
   address's own domain (§5.1).
6. **Attachments that run**: macros, scripts, shortcuts, disguised executables.
   *Answer:* opening-files §1: nothing runs from a file; Officina keeps macros inert;
   a type mismatch between the name and the bytes is shown (§8).
7. **Cross-persona leaks**: work mail forwarded to a personal address by mistake, a work
   attachment saved into personal folders. *Answer:* the instance model of personas.md;
   crossings need the persona switch and a press (§13).
8. **Mail as a spam cannon** (a compromised Mail sends mail as the person). *Answer:*
   sending needs a press in the compose window, except scheduled sends the person set up,
   and the courier rate-limits submissions (§9.4).

What this does not cover: the person's provider reading their mail (use S/MIME or
OpenPGP, §10), and a sender who writes a convincing lie in plain text.

## 4. Processes

```
               frescod ── Mail window (Pergola) ──┬── doc-viewer slot (Navigator document worker, jailed, no network)
                                                  └── pdf-viewer / quick look slots (Limen)
   atrium-mail (UI) ──── Aqueduct ────▶ mail-engine (store, index, rules; no network, parses nothing)
                                            │            │                 │
                                            │            │                 └─ Nuntius (remote images, autodiscovery, WKD), on request only
                                            │            └─ mail-parse (one per message batch; no network, no files; MIME, DKIM, HTML → document)
                                            └─ mail-sync (one per account; resident background; only socket: its courier)
                                                         └─ Arca mail courier (jail per endpoint; TLS + AUTH with the secret; relays the session)
```

| process | runs as | holds | network | parses hostile bytes |
|---|---|---|---|---|
| `atrium-mail` | the instance's app uid | the window, drafts being typed | none | no: gets parsed, bounded structures from the engine |
| `mail-engine` | same uid, own jail inside the app's tree | the store and the index | none (asks Nuntius) | no: stores raw blobs by hash, reads only its own index |
| `mail-sync` | a per-account uid | that account's protocol state | its courier socket only | server responses (IMAP/JMAP/SMTP), within one account |
| `mail-parse` | an ephemeral jail, per batch of one account's messages | the message bytes it was given | none | yes: all of MIME, headers, charsets, HTML, DKIM |
| document worker | the Navigator's `doc-viewer` provider | one converted document and its image blobs | none | yes: the document, images, fonts |
| mail courier | `_arca-courier` range (arca.md §5.4) | one endpoint's secret, after TLS | that endpoint's addresses only | the server's greeting and auth replies |

Why the engine is separate from the UI: the UI is the process that a bug in Pergola or a
pasted HTML snippet would reach first; the engine holds every message. Keeping them apart
means the window process can be restarted (or crash) without the store, and the store
process never handles input or drawing. It is one extra process per instance, not per
message.

`mail-parse` is per batch, not per message: a jail costs about 50 ms (threat model §2.4),
and sync brings thousands of messages at first. A batch is messages of one account only,
up to 64 messages or 32 MiB, so a hostile message can at worst misreport its batch
neighbours from the same account, which the sync process already holds. The engine
re-parses a message alone, in its own jail, when the person opens it (§7.1), so what the
person reads was never decoded next to another message.

## 5. Accounts and credentials

### 5.1 Adding an account

1. The person types their address (and nothing else, usually).
2. The engine looks up settings, in this order, through Nuntius and the system resolver:
   - JMAP session resource at `https://<domain>/.well-known/jmap` (RFC 8620 §2.2).
     Require Core and Mail capabilities and a primary account that advertises Mail.
     The API, upload and download URLs must use the discovery HTTPS origin because
     Arca binds the sign-in to that origin. If these checks fail, continue discovery;
   - Mozilla-style autoconfig at `autoconfig.<domain>` and `<domain>/.well-known/autoconfig`,
     with the full address percent-encoded as one query value on the autoconfig host.
     Parse the bounded response as XML with DTD processing disabled. Ignore comments and
     decode character references in attributes and text. Select the first provider block with
     usable TLS entries for both protocols. A response can also list both entries directly under
     `clientConfig`. Skip incomplete entries and keep both endpoints in the same block.
     For Microsoft OAuth2, the selected IMAPS and submission endpoints must match the pair Arca binds.
     If they differ, continue discovery through the remaining sources;
   - SRV records `_imaps._tcp`, `_submissions._tcp`, and `_submission._tcp` (RFC 6186, RFC 8314).
     Ignore malformed targets and port zero before ranking endpoints;
   - the MX host's provider, matched against a small built-in table (Gmail, Microsoft 365,
     iCloud, Fastmail, Proton Bridge, Yahoo) for OAuth endpoints and quirks.
   Results not under the address's own domain or its MX's provider are shown ("Mail for
   you@example.org is handled by mail.hostingco.net") and need a press; the Thunderbird
   ISPDB is not fetched (it is a third party learning every address added).
3. Sign-in: a password typed into **Arca's credential field** (Limen `credential` slot),
   or an OAuth sign-in in a Navigator sign-in page (§5.3) for providers that
   need it. Mail never has the value.
4. Arca stores the item bound to the endpoint (`imaps://imap.example.org:993`,
   `submissions://smtp.example.org:465`, or `https://jmap.example.org`), under the
   instance's Arca persona. One item can be bound to both the IMAP and SMTP endpoints when
   they share a password; the binding list is shown in Arca's UI.
5. The first sync starts (§6.4): the inbox is readable in seconds, and the rest fills
   in behind without slowing anything.

### 5.2 The mail courier (new Arca work)

Today an IMAP client must hold its password (app-held, arca.md §4.3) because the courier
speaks only HTTP. Mail would be the most valuable app-held secret on the machine, so this
spec proposes the courier learn the three mail protocols' login step (§17 D2):

1. `mail-sync` asks courierd for a courier to `imaps://imap.example.org:993`. The courier
   is labelled with that endpoint, the person and persona (arca.md §5.3–5.4).
2. The courier connects (address pinned, pf passes only that endpoint), completes TLS
   (implicit TLS on 993/465; STARTTLS on 143/587 only if the account says so, and then the
   courier refuses to continue without TLS), and checks the name.
3. **Only now** it asks Arca for the item and authenticates: `AUTHENTICATE PLAIN` (or
   `XOAUTH2` / `OAUTHBEARER`, refreshing the access token at the token endpoint through an
   HTTP courier first) for IMAP; `AUTH PLAIN` / `AUTH XOAUTH2` for SMTP submission.
4. On success it wipes the item and becomes a **relay**: plaintext protocol from
   `mail-sync` over a socketpair, TLS to the server. In the client direction it runs a small
   fixed parser that tracks command tags and literals (`{n}`, `{n+}`) and refuses
   `LOGIN`, `AUTHENTICATE`, `STARTTLS`, `UNAUTHENTICATE` (IMAP) and `AUTH`, `STARTTLS`
   (SMTP). Refused means the connection ends and arcad logs it as an exact anomaly
   (arca.md §10).
5. The session ends with the TCP connection. A new connection is a new login.
6. **What mail-sync sees first** (fixed in M0): for IMAP, the courier sends
   `* PREAUTH [CAPABILITY …] …` with the capabilities the server announced after login, so
   the session looks pre-authenticated; for SMTP, the server's post-login `EHLO` reply.
   `mail-proto` has no LOGIN, AUTHENTICATE, STARTTLS, COMPRESS, AUTH or EHLO of its own.

What a compromised `mail-sync` gets: an authenticated session to its own account, which it
already had. What it can't get: the password, a session for another account, or a login
from somewhere else later. A Google/Microsoft OAuth refresh token never leaves Arca either.

The relay parser is small, fuzzed and allocation-bounded (the same rules as arca.md §5.1's
request schema). It does not parse server responses beyond the greeting and the auth
reply.

JMAP needs none of this: it is HTTP with a bearer token or Basic, so `mail-sync` uses the
existing courier with a slot-filled `Authorization` (arca.md §4.3 class 2), and the push
channel (EventSource, RFC 8620 §7.3) is one long-lived courier request, which the
courier passes on one event at a time (arca.md §5.5).

### 5.3 OAuth providers

Gmail and Microsoft 365 want OAuth 2.0 for IMAP/SMTP. Sign-in: authorization code with PKCE
in a Navigator sign-in page; the final redirect is caught by Arca's courier (as vpn.md §9.3
catches a SAML token), which exchanges the code at the token endpoint with the PKCE
verifier Arca generated. Mail sees "signed in" and the account name, nothing else.

**The catch** (§17 D4): Google lets a mail client use the `https://mail.google.com/` scope
only after verifying the client, including a yearly third-party security assessment.
Microsoft needs only an app registration (and tenant admin consent where an organisation
requires it). Until Google verification exists, Gmail works with an app password (needs
2-Step Verification on the account), which Arca stores like any password.

Development decision (2026-11-20): defer project registration. Test the
first screen against the local TLS provider; a future operator can supply
a public native-client ID for a live test. Mail asks Arca for an opaque
session ticket and sends it to Navigator's sheet. The local callback gate
also exercises account creation. When the sheet signals completion, Mail
presents its ticket and account address to Arca, then stores the returned
IMAP and SMTP item references. The fixture uses a fixed demo identity.
An operator testing real accounts must verify which account the provider
authorized when the user changes accounts in the sign-in sheet. See the
[development gate](navigator-islands.md#development-registration-and-mails-first-screen).

#### Local refresh-rotation gate

Mail requests the `arca-courier` capability in its signed manifest. After
consent, Portcullis mounts the launcher’s socket directory into the jail.
Mail connects to that socket and requests a courier. It runs with
`network = "none"` and needs no mount privilege.

For Microsoft accounts the sync, search, push and submission paths pass both
stored item references to a courier restricted to the provider’s TLS token
endpoint. Arca binds the exchange to the signed Mail persona. The app gets
a short-lived, single-use handle for a specific IMAP or submission endpoint.
That endpoint’s courier exchanges the handle for an access token after TLS
and uses XOAUTH2. The submission courier negotiates STARTTLS first.

The arm64 gate uses `test-assets/mail-oauth/rotation.py` on the host. The
local callback account supplies the initial synthetic refresh grant. The
fixture invalidates each previous grant immediately, generates a fresh
bearer on each exchange and accepts each bearer once. Under the Mail fixture
identity, `rotation-check` opens the persisted account through the production
connection path and requires an authenticated NOOP response from both
servers. Restarting Arca between passes checks the durable grant. The
fixture exercises authenticated protocol sessions without sending mail.

#### Local inbox and submission gate

The host TLS fixture accepts `--mailbox` after its run directory. Start
from the callback snapshot containing the saved local account and its
initial fixture grant. Serve the token endpoint, IMAP and SMTP on the
restricted fixture network. Launch the production Mail bundle with its
signed sync worker. The inbox contains one message from Robin Vale with
subject “Greenhouse visit” and body “Please bring the blue notebook.”
Verify both the list and the reader. In a new compose window enter
`robin@school.test`, subject “Notebook confirmation”, and body
“The blue notebook is packed.” Press Send and let the undo interval expire.

The fixture saves the SMTP envelope and unstuffed DATA in a new
`received-*` directory for every acceptance. Verify the envelope separately
from the MIME headers and decoded plain-text part using:

```sh
python3 test-assets/mail-oauth/mailbox_fixture.py "$run" ada@outlook.com robin@school.test \
    'Notebook confirmation' 'The blue notebook is packed.'
```

The 2026-11-20 arm64 Tessera run displayed the incoming body and accepted
one matching submission. The test exposed overlapping To, Cc and Subject
inputs. Compose now draws them at their row coordinates and retains their
focus ancestry for address completion. The Send test clicks and types in
the fields. The guest reported a private VNET with only loopback for Mail
and `allow.nomount`. Screenshots, worker evidence and the captured message
are under `~/atrium-vm/evidence/mail-inbox-send-20261120/` on the Mac.

#### Reauthentication with a populated inbox

On the arm64 Tessera guest the local provider accepted two refreshes for the stored account,
then revoked its current grant and returned `invalid_grant`. Mail kept “Greenhouse visit”
(UID 41) readable, including its cached body. **Settings → Sign in again** opened Navigator’s
development sign-in sheet. Its page jail had IPv4 and IPv6 disabled. The fixture verified
the sign-in cookie and PKCE exchange. Arca replaced the existing account’s grant and Mail
checked that both endpoint references matched before waking sync.

The fixture exposed “Greenhouse reopened” (UID 42) only after redemption. Both messages
appeared together and the original reader stayed open. A Compose send from
`ada@outlook.com` to `robin@school.test` produced one SMTP delivery. The independent
MIME and envelope check matched the subject “Reconnected report” and body “Mail works again.”

To repeat with the stored development account, run the local callback provider and the
rotation fixture with `--reauth` in the same run directory. Supply the callback server’s
port and CA in `callback.port` and `callback-ca.pem`. After UID 41 is visible, create the
empty `revoke` file there and request sync. Complete the sign-in sheet, check UID 42,
and use the inbox gate’s envelope verifier after the fixture records SMTP acceptance.

#### Cancelling and retrying a revoked account

With the development provider, revoke the grant after UID 41 is cached. Open **Sign in
again**, wait for the first screen, and press **Cancel sign-in** in Navigator’s sheet.
The sheet owns this control outside the page worker’s bounds. Mail invalidates the
ticket with Arca and returns to the account list. A new attempt gets a fresh ticket.

On the arm64 Tessera guest the page jail disappeared after Cancel. The provider log
contained no authorization callback or code redemption at that point. A manual sync
was refused again, and opening “Greenhouse visit” displayed “Please bring the blue
notebook.” After retry, one callback and one PKCE redemption unlocked UID 42, and both
messages appeared in the inbox. SMTP accepted one “Retry report” from `ada@outlook.com`
to `robin@school.test` with the decoded body “Sent after cancelling sign-in.” Database
copies from before revocation, after cancellation and after delivery each contained one
account with the same account ID and the same IMAP and submission item references.

If Navigator cannot open the sheet, reports a failure, or loses its Limen connection
during sign-in, Mail asks Arca to discard the pending ticket and closes the account
setup form. It displays the cause and reports when Arca cannot confirm cancellation.
Retrying from the existing account requests a new ticket for the same two item references.

### 5.4 What Mail knows about an account

The address, display name, server names, which protocol, a colour, the persona, and
whether the courier last logged in. Nothing secret. Removing an account deletes its local
mail (crypto-erase once Tessera keys exist per persona) and its Arca items, after a press.

## 6. Sync, store and offline

### 6.1 Sync

- **IMAP**: IMAP4rev2 (RFC 9051) or rev1 with `CONDSTORE`/`QRESYNC` (RFC 7162) for cheap
  resync, `IDLE` for push, `UIDPLUS`, `MOVE`, `SPECIAL-USE`, `LITERAL+`, `OBJECTID` where
  offered. Without QRESYNC it falls back to UID ranges and flags diffs. `COMPRESS` is not
  used: the courier's command filter (§5.2) must read every command.
- **JMAP** (RFC 8620, 8621): `Email/changes`, `Mailbox/changes`, push via EventSource;
  `EmailSubmission` with `FUTURERELEASE`-style holds where the server has them.
- **SMTP** submission (RFC 6409, RFC 8314): 465 implicit TLS preferred, 587 only with
  STARTTLS that the courier insists on.
- **Not supported**: POP3; Exchange ActiveSync and EWS (Microsoft retires EWS for
  Exchange Online; 365 accounts work over IMAP + OAuth); proprietary APIs. §17 D3.
- One `mail-sync` per account, run as Mail's **resident background** (insula.md §11.3) so
  new mail arrives with the window closed. With `IDLE`/EventSource the radio sleeps between
  messages; without either it polls every 5 minutes on mains, 15 on battery.
- Offline actions (move, flag, delete, send) are queued in the engine as ops and replayed
  in order; a conflict (message gone on the server) drops the op and says so in the
  activity line.

### 6.2 The store

- **Raw messages are the source of truth**, kept as blobs by content hash in the
  instance's data folder (Tessera CAS dedups the same mail in two folders or two
  accounts of one persona). Each is a byte-exact RFC 5322 message as the server gave it.
- **The index** (the engine's): per message the parse jail's bounded summary (§7.1): ids,
  folder, flags, dates, from/to/cc as parsed addresses, subject, a preview, the part tree,
  thread ids, authentication results, list headers, and the extracted text for search.
  Rebuilt from the raw blobs at any time by re-parsing in jails.
- **How much is kept offline**: by default, the list entry (headers, flags, preview) for
  every message, message text for the last 90 days, and attachments only once opened
  (then cached, within a per-account limit). *Keep everything offline* is a switch, and
  then it fills in only under the §6.4 rules. See §6.4 for how a new account fills in.
- **At rest**: in the persona's volume (personas.md §4), so a named persona's mail is
  encrypted with that persona's key once Tessera encrypts.

### 6.3 Size goals

- 1,000,000 messages in one account: list scroll at the display rate, a folder of 200,000
  opens under 100 ms, search results as you type under 50 ms for the first page.
- First sync of any account, even 50 GB on the server: the inbox's newest messages
  listed within 5 s and readable as soon as opened, after under 5 MB of download; the
  machine stays responsive throughout (§6.4).

### 6.4 First sync of a new account (Shankar 2026-11-16)

Shankar: "Normal clients download gigabytes and slow to a crawl." They do because they
treat a new account as a copy job: every folder, every message, every attachment, as fast
as possible, with the UI waiting behind it and the index rebuilt as it goes. Mail treats it
as **making the account usable first, then filling in what's worth having, politely**.

**Stage 1: usable in seconds (foreground, small).**
- Folder list, then the **inbox only**: for the newest 200 messages, flags, envelope,
  structure and size (IMAP `FETCH (FLAGS ENVELOPE BODYSTRUCTURE RFC822.SIZE)`, plus the
  server's `PREVIEW` (RFC 8970) where offered; JMAP `Email/query` + `Email/get` with
  `preview`). About 1–2 KB a message, so well under 1 MB.
- These go through a parse jail like everything else (envelopes are hostile text too).
- The list shows at once; opening a message fetches its text parts (not attachments) on a
  connection kept free for the foreground, so a click is never queued behind bulk work.

**Stage 2: headers for everything (background, light).**
- List entries for the rest of the inbox, then Sent, then other folders by recent
  activity, newest first, in pages of 500. A message's headers are a few KB; 100,000
  messages is a few hundred MB at most, usually far less.
- **Each message once**: where the server gives stable ids (IMAP `OBJECTID` `EMAILID`,
  Gmail `X-GM-MSGID`, JMAP ids), a message in several folders or labels is fetched once.
  On Gmail, Mail syncs *All Mail* once and reads labels (`X-GM-LABELS`), instead of
  downloading every message again for each label, which is where most of the gigabytes
  in other clients come from.
- Search works from the start: on local headers, plus server-side search
  (IMAP `SEARCH`, JMAP `Email/query`) merged into the results for anything not yet local,
  marked "on server".

**Stage 3: message text for the recent window (background, idle-time).**
- Text parts only (`BINARY.PEEK[part]` / `BODY.PEEK[part]` for text parts, JMAP
  `bodyValues`), last 90 days, newest first. Attachments are not fetched. Text is usually
  a few percent of an account's size; attachments are most of it.
- Indexed for search in small batches as it arrives.

**Stage 4 (only with *Keep everything offline*): the rest.**
- Older text, then attachments, only on mains power, on a network atrium-net doesn't mark
  metered, while the machine is idle; paused otherwise.

**Being polite to the machine and the network:**
- **The UI never waits on sync.** The engine serves the window from what is stored; sync
  writes in small transactions; index updates are batched and incremental.
- **Low priority everywhere**: sync and its parse jails run in the low-weight background
  class (insula.md §11), so typing, scrolling and other apps win. Bulk downloads use at
  most 2 connections (plus one for the inbox's IDLE and one kept for the foreground),
  well under provider caps (Gmail allows 15), and back off on `[THROTTLED]`, `[LIMIT]` or
  slow responses.
- **Bandwidth**: background sync yields when anything in the foreground is using the
  network, and has a ceiling (default: half of measured throughput); on a metered network
  only stages 1 and 2 run.
- **Battery**: stages 3 and 4 wait for mains unless the person says otherwise.
- **Resumable**: progress is saved per folder (UID or state checkpoints), so sleep, a
  dropped network or a restart continues where it stopped.

**What the person sees:**
- Before anything big: "This account has 48 GB on the server. Mail will keep about
  1.2 GB here: everything listed, the last 3 months' text, attachments when you open them."
  with *Change* (window, keep everything) and nothing to confirm otherwise.
- A quiet line under the folder list while it fills in: "Getting older mail: back to
  March 2021 (12,400 of 48,000)", with *Pause*. No spinner blocks anything.
- Opening an old message or attachment that isn't local fetches just that one, at once.

### 6.4a Mail at rest: ACCEPTED 2026-11-25 (Shankar accepted D-at-rest-1 to 3 as recommended)

Shankar asked whether downloaded mail is encrypted on the device, and whether that is
secure enough. The review thread's adversarial assessment (project files
`reviews/mail-at-rest-assessment.md`, checked against code at 8a9b5c7aa) found the
following.

**The design is the right level.** Mail's store (`$HOME/.local/share/atrium-mail` in the
jail root, so in Mail's overlay) is in Personal's key group or the named persona's
(tessera-encryption.md E6). The keys are after-first-unlock, as for mail on Android and
iOS. Another app or another persona cannot read it, and there is no cross-persona dedup
oracle.

**As built, it is not secure enough**, for three reasons:

1. **It fails open, silently.** portcullisd's `ensure_app_data` (home.rs `encrypt_dirs`,
   `volumes()`) launches the app with plain app data in several cases:
   - atrium-volumes is unreachable;
   - it answers an error or something unexpected;
   - the send fails;
   - it reports `encrypted: false`.

   Only an explicit refusal stops the launch. A named persona's mail can therefore be
   written in plain text, and neither the person nor Mail learns of it.
2. **Nothing asks the kernel** whether the store is actually sealed.
3. **Swap is plain.** Swap is on the unencrypted internal disk
   (tessera-encryption.md §11). Under memory pressure, Mail's decrypted pages, its
   workers' tmpfs and the sealed attachment memfds can be written there in the clear.

Two smaller points:
- Core dumps land in the same domain only because of where the process's working
  directory happens to be. `RLIMIT_CORE=0` is set only for jails with a syscall filter.
- Blob sizes and times are visible offline. §3 already accepts this, and it is not
  changed here.

The proposal (A1–A5 below) closes these gaps. A2 and A3 are not Mail-only. On
acceptance, A1 and A4 move to portcullis.md and A2 and A3 to tessera-encryption.md,
and this section keeps the Mail parts.

**A1. Fail closed (portcullisd).** On a machine whose Tessera volume has key groups, a
launch whose data folders don't come back `encrypted: true` is refused. This applies to
every persona, Personal included, and every error path refuses: unreachable, error,
unexpected reply, failed send, `encrypted: false`. The person sees one line: "Mail can't
start: its encrypted storage isn't available (atrium-volumes: …)".

A machine without Tessera keys (the UFS dev VM, a plain test image) opts out in
root-owned config: `plain_app_data = true` in `/etc/atrium/volumes.policy.toml`.
portcullisd then logs it on every launch and passes it on to the app (A2). A product
image ships without the opt-out.

Two refinements (review):
- **Who decides "has key groups" is the kernel**, not the config. portcullisd asks
  `TESSERA_IOC_GROUP_INFO` on the person's `~/.atrium`. If the kernel reports a key
  group there, `plain_app_data` is ignored and logged as ignored. A dev config copied
  onto a product image then cannot switch encryption off.
- **Migration (the first login after E6).** atrium-volumes answers `waiting` for folders
  in use that it will move at the next login. For Personal, a launch with `waiting`
  folders goes ahead for that one login, with A2's plain-store fact and line. A named
  persona's launch is refused while its folders are waiting. This is a new persona's
  first use, with nothing to migrate, so refusing costs nothing. A second login that
  still reports `waiting` for Personal refuses like any other failure.

**A2. Ask the kernel, and tell Mail.** `TESSERA_IOC_GROUP_INFO` already answers, for a
directory, its quota domain, the domain's key group and whether the group is open
(unjailed root only). Two uses:
- After `ensure_app_data`, portcullisd asks it about the app's data folder, and refuses
  the launch unless the folder is in the expected group and the group is open. This is
  the A1 check done against the kernel, not against atrium-volumes' reply.
  portcullisd opens the folder with `O_DIRECTORY | O_NOFOLLOW` and asks on that
  descriptor, never by path. The overlay belongs to the app's uid, so a link planted
  in it on an earlier run must not redirect the question. The descriptor it checked
  is the one whose path it mounts.
- portcullisd passes the verified answer to the app as a read-only launch fact (sealed,
  or plain under the opt-out). The SDK exposes it as `atrium_sdk::storage::sealed()`.

Mail uses it in two ways:
- In a plain store it shows a standing line in Settings and under the account list:
  "Mail on this device is not encrypted".
- It refuses to add or sync a named persona's account into a plain store. Personal still
  works, with the line shown.

The app cannot ask the kernel itself, because the ioctl is root-only and the jail has
no device. So the answer comes from portcullisd, which asked the kernel.

**A3. Swap and dumps (tessera-encryption.md §11, base system).**
- Swap is encrypted with a fresh key each boot. Recommended: GELI one-time
  (`/dev/<swap>.eli`, `onetime`), which is FreeBSD-native and needs no Arca key.
- Kernel crash dumps stay off until `dumpon -k` is configured, which §4.3 already
  requires.
- Rejected alternative: no swap at all. It's simpler, but a desktop with 8 GB and a
  browser needs swap.
- Atrium's swap is a file on the internal Tessera volume, not a partition. So the
  shape is `md` over the swap file with GELI one-time on top (fstab
  `md99.eli none swap sw,file=/var/swap,late`). The gate must grep the swap file's
  blocks on the raw device, not the `md` device.
- The compressed-RAM tier (atrium-zram, atrium-memory-pressure.md) is RAM and is
  fine. If it ever gains writeback to a backing device, that device is swap and needs
  the same one-time key.

**A4. No core dumps from apps (jaild).** Every app jail, and every worker and one-shot
jail started for an app (Mail's parse, sync and office-copy workers hold the same
plaintext), gets `RLIMIT_CORE=0` (hard), not only filtered jails. The only exception is a debug launch (`allow_proc_debug`),
which already accepts that its memory is exposed. Mail keeps decrypted mail in memory
and should never dump it.

As built (2026-11-25): portcullis.md "No core dumps from jails".

**A3 as built (2026-11-25, not run on a VM yet).** Atrium images have no swap of their
own today (the devroot's fstab has none). The swap that exists is zram's backing store
(atrium-zram-v2.md §4.5), which holds written-back pages in the clear. So:
- The atrium-zram rc.d script hands zram the backing partition only under GELI
  one-time (`geli onetime -d -e AES-XTS -l 256 -s 4096`, a fresh random key each boot),
  as `<backing>.eli`. If GELI fails, zram runs with no backing store; it never gets the
  plain partition. A plain or `.eli` swap on that partition is turned off first.
- Every start reports any other swap device that is neither zram0 nor `.eli` as plain
  swap. Swap listed in fstab must be `/dev/<part>.eli` (swapon(8) makes it one-time).
  A swap file (`md` over a file) would take the same `.eli` shape; nothing makes one.
- The devroot sets `dumpdev="NO"` until `dumpon -k` is set up.

**A5. A gate that proves it (scripts/mail-at-rest-vm-check.sh, on Tessera).** It syncs a
synthetic account (the JMAP fixture) whose message carries a unique marker in four
places: the subject, the body, an attachment and a search term. The gate then:
- asserts that portcullisd's kernel answer for Mail's Work store is sealed and open;
- greps the raw Tessera device for the marker and finds nothing;
- forces memory pressure with Mail open on the message, then greps the swap device and
  finds nothing;
- confirms the store is unreadable from another persona's Mail and from another app;
- logs out and greps the device again.

Two negative controls show that the probes work:
- The same run with A3 swap encryption off finds the marker in swap.
- A run under the `plain_app_data` opt-out finds the marker on the device, and Mail
  shows the plain-store line and refuses to sync the Work account.

The marker is a long random token in each of the four places, and the attachment is
stored uncompressed. If Tessera compresses or packs blobs, a short marker could be
missed even in plain text. The plain-store control proves the grep finds it in this
layout, and the gate fails if that control does not find it.

**A5 as built (2026-11-25): `scripts/mail-at-rest-vm-check.sh`, 46/46 on an arm64
Tessera guest** (runs 7–10; evidence `~/atrium-vm/evidence/mail/at-rest-2026-11-25/`, run 10
the final one, with main's tessera_fs.ko built with the C decoders against the guest's
9f2eed03a kernel). `build`
cross-builds the guest half's binaries; `run` copies them to a disposable guest and runs
`guest`. People's homes are a Tessera volume on an md (`/home`, key groups) and a fresh
one that never gets a group (`/home/a5plain`). What differs from the plan above:
- The message comes in through Mail's own JMAP sync and engine, with real parse jails, from
  an in-process JMAP server (`mail-engine/examples/at_rest_seed.rs`), run as root against
  the Work overlay while Mail is stopped (the overlay's folders above it are root's 0700).
  The marker is a 34-character search term: subject, body, a 7bit text attachment and its
  name, and a saved search.
- Controls: the marker is on Mail's own (decrypted) overlay volume (C3), and the same marker
  in a plain file on the same volume is found on both raw devices under it (C7, C8).
- The opt-out run is on `/home/a5plain` with atrium-volumes down; on `/home` the same
  opt-out is refused and logged IGNORED.
- Swap: a probe holds the marker in 64 MiB of incompressible pages, so they reach zram's
  backing store raw, and is pushed out with Mail open on the message. Through
  `vtbd2.eli` (one-time) the raw disk holds none; the same run on the plain disk finds
  16384. Mail's own pages are zstd-compressed in the backing store, so only the probe can
  show the layer works.
- Cores: the ATRIUM kernel at 9f2eed03a writes no core at all ("other error", on Tessera and
  tmpfs), so the control is the kernel's reason: root's process was refused for "other
  error", Mail's for "coredumpsize limit is 0".
- Logout and a second device grep are not in it.

<a id="a5-rust-module"></a>

**Rust decoder module for A5 (host build, 2026-11-27).** The last recorded guest run
passed 46/46 on Atrium `e1840947b` with the C module (SHA-256
`8c41a61a3303fdd1f90057c1c3d6898716badc96d9af9efcc7a7da68eb05b82b`).
Its A1 check matched the staged module to the boot module. The plain controls found
the marker on both raw devices and 16,384 times on the plain swap backing disk.
See `~/atrium-vm/evidence/tessera/latch-no-clear-2026-11-25/a5-run1/gate.log`.

The Mac built the default, non-LTO Rust decoder module from Atrium `e29285651`
(same Tessera sources as that C run) for the arm64 **ATRIUM** development kernel
`9f2eed03a36c`, ELF build ID `8004f97d78996b08c6b98cfb0d0d6fce61bbbd94`.
The host buildenv supplied the cross tools. A private copy of that kernel revision’s
`sys` supplied the headers, with the patched Rust KPI at `7f9efe4` and
`nightly-2025-07-23`. Running FreeBSD config for ATRIUM and generating the selected
interface headers supplied bindgen’s prerequisites. The generated configuration
matched the archive kernel’s embedded configuration byte for byte.

Module SHA-256 is `31c28979e83b23e4a314f02c2377a0c2d13cee84138dda4e89037f17cd269998`.
The linked module defines all 43 decoder functions declared in `tessera_rs.h` and
`tessera_vop_mknod`. The kernel exports all 317 symbols the module imports.
All 20 host decoder unit tests passed. The module, build recipe, logs and symbol lists
are in `~/atrium-vm/evidence/mail/a5-rust-host-2026-11-27/`.

**Guest acceptance (2026-12-01, Vaahana arm64 HVF).** Verified on disposable `cp -c`
clones of the `ATRIUM` `9f2eed03a36c` Tessera arm64 guest (`navigator-i0-tessera`,
kernel ELF build ID `8004f97d78996b08c6b98cfb0d0d6fce61bbbd94`) with a 6 GiB
`a5-zram-backing.raw` virtio disk (`VM_SSH_PORT=2251` under
`/private/tmp/vaahana-mac-heavy.lock`):
- First verified `scratch/mail-a5-rust-20261127/tessera_fs.ko` (`e29285651`, SHA-256
  `31c28979e83b23e4a314f02c2377a0c2d13cee84138dda4e89037f17cd269998`, ELF build ID
  `55d184fc784c6f5b29b57bc2f6353775f989a5a6`): all 317 undefined imports resolved against
  the guest kernel, A1 matched the staged module to `vtbd0p3:/boot/kernel.atrium/tessera_fs.ko`,
  and `scripts/mail-at-rest-vm-check.sh` passed **46/46** (`MAIL_AT_REST_EXIT=0`:
  `128,800` bytes written to `vtbd2.eli`, `0` marker copies on raw `a5-zram-backing.raw`,
  plain controls `1`+`4` raw and `16,384` plain swap).
- Rebuilt the non-LTO Rust-decoder module on `w10/tessera-a5` (including `9e70a0fa4` and
  the `tessera_fs_inherit_parent` BSD gid-inheritance fix in `tessera_fs.c`; SHA-256
  `2438f582cf90ff6cda48ebf8a87257c0026812e952010423711e8b86c383ee69`, 43 `tessera_rs_*`
  entry points, 0 missing kernel symbols, 4 oversized frames <= `BASELINE=5`).
  `scripts/mail-at-rest-vm-check.sh` (`--offline` in `cb()` for workspace lockfile
  parity) passed **46/46** (`MAIL_AT_REST_EXIT=0`: A1 SHA-256 match, `107,711` bytes
  written to `vtbd2.eli`, `0` raw copies, plain controls `1`+`3` raw and `16,384` plain
  swap). Evidence is in `~/atrium-vm/evidence/w10-a5-rust-20261201/` on the Mac.

**Not proposed:** evicting the whole store at screen lock (a while-unlocked class). That
would stop background sync, which writes new mail while the screen is locked. If it is
wanted later, the right shape is a Tessera "complete unless open" class: writes allowed
while locked, reads only when unlocked, through a public-key wrap. That is Tessera
work, not Mail's.

**Order:**
1. A1 and A2 (portcullisd, SDK, Mail's line and refusal) together, since A1 without A2
   would refuse on every dev VM.
2. A4.
3. A3.
4. A5 last, because it needs all of the above.

**As built, A1 and A2 (2026-11-25, host and FreeBSD cross checks only; no VM run
yet).** The launcher side is in portcullis.md "App data fails closed" and the kernel
question in tessera-encryption.md §13.2; Mail's side is here:
- `atrium_mail::at_rest::may_keep` is the one rule: sealed keeps every persona; plain
  or no answer keeps only a persona known to be Personal. An unknown persona refuses.
- The sync thread (`accounts::start`) asks portcullisd for the persona itself when the
  store is not sealed (five tries over about fifteen seconds), and runs no pass when
  refused. `Syncer::refused` carries the reason; a server search answers with it.
- Settings shows the plain-store line under ACCOUNTS (in the danger colour for a named
  persona, with the reason), and Add (and Microsoft re-sign-in) stays off until
  `keeps_here()` allows it. The main window shows the line at the foot of the sidebar
  and tells the refusal once as a note.
- After the review thread's pass: the migration allowance is recorded at first use
  with the boot it is in (spent by logout or any later boot); the override asks the
  volume (`TESSERA_GROUP_INFO_VOLUME_GROUPS`) and fails toward "has groups"; the
  visible folders follow the same rule; and sealed needs atrium-volumes' `encrypted`
  as well as the kernel's answer (tessera-encryption.md §13.2).
- **Not closed until the kmod is deployed:** `TESSERA_GROUP_INFO_VOLUME_GROUPS` is in
  tessera_fs.c (5a7cd289b) but not built or run. Until a kernel with it runs, the
  override is the per-person test (a group on one of the person's folders), so a person
  whose group isn't made yet on a volume that has other groups can still get plain
  under a stale `plain_app_data`.
- Differences from the text above: the SDK crate is `atrium-storage`
  (`atrium_storage::app_data()`, `ATRIUM_APP_DATA=sealed|plain`); the launch error is
  portcullisd's ("… app data is not encrypted, so the app does not start: …"), not a
  Mail-worded line.

Decisions (all accepted as recommended, 2026-11-25):
- D-at-rest-1: fail closed for Personal too, not only named personas, with the one-login
  migration allowance in A1. Recommended yes.
- D-at-rest-2: GELI one-time swap. Recommended yes.
- D-at-rest-3: refuse to sync a named persona's account into a plain store.
  Recommended yes.

### 6.5 Import and export

- **Import** mbox and Maildir from a file the person picks (Scrinium picker, read-only
  descriptor), parsed in parse jails, written into a local folder or uploaded to an
  account with IMAP `APPEND` or JMAP `Email/import`. The mbox reader checks headers
  in batches of at most 64 messages. It buffers up to 32 MiB of complete messages per
  batch or handles one larger message alone. The reader bounds each physical line
  by the remaining 64 MiB message budget plus room for mbox quoting and line ends.
  It drains oversized lines through their newline, counts the oversized message
  once, and resumes at the next envelope separator. It queues in file order, reports
  progress every 500 processed messages including refusals, and preserves complete
  messages read before an I/O error. For an account, each new queue entry is checked
  by Message-ID against synced mail, queued imports and accepted uploads awaiting
  mailbox sync. The parse jail supplies Message-IDs for older queue entries before
  the next import or upload. After upload acceptance, Mail atomically removes the
  retryable queue row and retains its Message-ID across restarts until mailbox sync
  indexes it for that account. Cancelling or discarding a queued upload releases
  its queue identity. For JMAP, Mail verifies the upload account, media type, byte
  count and blob ID before requesting `Email/import`. Mail requires a single
  successful outcome for the expected account and creation ID before using the
  returned Email ID to retain the original Message-ID as an account-scoped import
  alias. Mail accepts a different stored blob ID if the server repairs the message.
  Before the first mutation, Mail saves the original JMAP account, endpoint,
  destination mailbox, upload blob and Email state with the queue row. It
  sends `Email/import` with that state as `ifInState`. A lost or malformed
  acknowledgment leaves the receipt and queue row intact across restarts.
  If the Email state is unchanged, Mail can replay the original conditional
  request. A delayed original and a replay cannot both succeed at that state.
  If it changed, Mail checks one complete page of at most 32 changes since the
  saved state and accepts only one newly created Email in the destination
  mailbox with the uploaded blob ID or byte-exact readback (at most 8 MiB
  across candidate downloads). If proof is unavailable, Mail keeps the row
  and never retries with a fresh state. A first-attempt explicit refusal lets
  Mail prepare a fresh attempt. Older failed rows without a saved state are
  held for review. Try again leaves those rows on hold and counts only
  rows queued for another pass. Readback uses the
  message's actual headers, and a mailbox move preserves the alias. Mail
  releases it on a destruction report only after validating the changes page
  and its chained reads for the requested account and starting state. A fetched
  Email reported as destroyed invalidates the page. Each sync processes at most
  64 change pages and saves the last applied state for the next sync. To
  recover omitted deletions, each sync checks a rotating page of at most 32
  tracked Email IDs, subject to the server's advertised limit. The presence
  check requests IDs only. A complete, unambiguous response for the right
  account can release aliases for the requested IDs in `notFound`. A failed
  presence check keeps those aliases and lets ordinary sync continue.
  IMAP preserves both fields of a valid single-message APPENDUID and matches
  readback by destination mailbox, UIDVALIDITY and UID. If readback preserves the
  original Message-ID, the ordinary index takes over. When exact readback shows
  a rewritten header and a valid OBJECTID `EMAILID` or Gmail `X-GM-MSGID`, Mail
  binds the original Message-ID to that account-scoped object. The alias survives
  a restart and follows the object across mailbox moves and UID changes. Readback
  preserves the server's actual headers. Earlier location aliases can bind after
  an exact fetch of their recorded UID. If Mail sees the move before any exact
  readback, it keeps the original location alias. A missing APPENDUID keeps the
  Message-ID fallback. One stable object per sync is checked with `UID SEARCH`
  across the account's listed selectable mailboxes, including labels skipped by
  the ordinary Gmail sync. The fallback searches at most 16 selectable mailboxes
  and brackets each sweep with read-only UIDVALIDITY, UIDNEXT and EXISTS checks.
  With LIST-STATUS, Mail inventories at most 64 selectable mailboxes and searches
  at most 32 nonempty mailboxes. Matching inventories with complete UIDVALIDITY,
  UIDNEXT and MESSAGES counters bracket the sweep. Empty mailboxes need only
  those counters. Each nonempty mailbox requires an exact search and a matching
  read-only checkpoint. Exceeding either budget retains the alias. An unreadable listed mailbox
  or a missing previously known mailbox prevents release. An explicit
  `NonExistent` hierarchy name can be included without searching it. A positive
  result, changed counter, incomplete or contradictory search response, or an
  exceeded budget retains the alias. The sync worker supplies the verified list
  of mailboxes, and the store rechecks it against known folders in the same
  transaction that releases the alias. A folder learned during the sweep keeps
  the alias if it falls outside the proof. The cursor persists per account.
  Mail cannot discover a mailbox the server has never exposed to that account.
  A negative sweep establishes absence within its verified scope.
  Account-wide deletion requires evidence for any possible move destination
  outside that scope. To qualify a deployment, the operator identifies
  every namespace that can receive the object through a move and supplies either
  a complete, consistent server-side lookup by stable object ID across that
  scope or an authoritative destruction record for the same account and
  object. A server inventory is evidence only for the namespaces and
  permissions it actually covers. [RFC 7377 §2.2](https://www.rfc-editor.org/rfc/rfc7377.html#section-2.2)
  permits search to omit inaccessible mailboxes, and [RFC 6154 §2](https://www.rfc-editor.org/rfc/rfc6154.html#section-2)
  permits a special-use `\All` mailbox to omit messages.

  Qualify the coverage on a dedicated test account with two controls. First
  move a tracked object to an operator-verified mailbox hidden from the
  client and confirm that the client reports no match while the server
  evidence still finds that same object. Then destroy a separate tracked
  object from the full covered scope and verify the server evidence records
  its absence or destruction. Capture the stable ID, the account and
  namespace scope, and the client and server results for both controls.
  Keep the account-wide result unresolved when any possible destination
  or lookup is unaccounted for.
- **Export** a folder, a search, or everything as mbox or Maildir through the picker's Save.
  Mail never makes it hard to leave.

## 7. Reading

### 7.1 Parsing a message

The engine hands a parse jail raw bytes and gets back, per message, a **bounded summary**
in a fixed postcard schema: headers it needs (decoded, RFC 2047, charset-converted to
UTF-8), addresses (RFC 5322 + RFC 6532), the MIME tree with part types, sizes and names,
the text parts as UTF-8, list and unsubscribe headers, iCalendar parts, and the
authentication result (§7.5). For a message being opened it also returns the HTML body
already converted into an Atrium document (below) and the `cid:` parts it refers to.

- Limits: 64 MiB per message, 1,000 MIME parts, nesting 32, header block 1 MiB, a line
  998 bytes for headers per RFC (longer ones are folded, not refused); refusing over that
  is shown as "This message is too large to show; you can save it."
- Charsets: the WHATWG encoding set (`encoding_rs`); unknown is shown as Latin-1 with a note.
- TNEF (`winmail.dat`) is unpacked in the same jail into its attachments.
- Libraries are memory-safe Rust and permissively licensed (`mail-parser` or own,
  `encoding_rs`, RustCrypto for DKIM); no C mail libraries.
- Anything the summary schema can't hold is dropped. The engine checks every length and
  count again on receipt and retires a jail that lies.

### 7.2 Plain text

`text/plain` (and `format=flowed`, RFC 3676) is drawn by Mail itself with Pergola: quote
levels as bars, links found by a conservative linkifier (scheme `https`, `http`, `mailto`
only), signatures after `-- ` folded. No document worker needed; most mail people write to
each other takes this path and it is fast.

When a message has both, the HTML part is shown by default (most senders only design that
one); a per-sender "prefer plain text" switch exists.

### 7.3 HTML

1. The parse jail runs `navigator-normalize` on the HTML part: no script (there is no script
   engine in this lane at all), no forms that submit, no `<meta refresh>`, no `<base>`
   pointing elsewhere, no iframes/objects/embeds, CSS limited to the document profile.
   Every remote reference (images, CSS `url()`, fonts, `background`) is rewritten to an
   opaque resource id and listed separately with its original URL.
2. The engine stores the converted document with the message, so opening it again does
   no work and fires nothing.
3. Mail requests a `doc-viewer` embed (Limen §2.1) and loads the document as a blob.
   **New in the role** (small, added at the end per Limen's versioning):
   - `Load` gains `remote: Never | Provided`: with `Never` the child fetches nothing, ever
     (it can't today anyway: the document worker has no network, the parent supplies blobs);
   - `Provide { id, blob }` gives the child a resource it may show (a `cid:` part, or a
     remote image the person allowed); unknown ids stay as placeholders of the declared size;
   - `LinkActivated` already exists and is used as is (§7.6).
4. Mail sets the theme. **Dark mode works on HTML mail** because the document was
   normalised: the worker can invert backgrounds and text it can reason about, and keeps
   images as they are. Reading settings (text size, comfortable width) come from the
   Navigator's reader controls.
5. Placeholders for blocked images keep the layout from jumping when they load.

### 7.4 Remote content and tracking

The Navigator's rule "viewing fires no tracker" (threat model §2.12) applied to mail, where
it matters more: a remote image in a mail is mostly there to learn *that you opened it,
when, and from where*.

- **Default: nothing remote is fetched.** A bar in Mail's chrome (not in the message) says
  "12 pictures not loaded" with **Load pictures** and **Always for this sender**.
- **Never fetched, even after Load**: images the parse jail marks as hidden or tiny
  (≤ 3 px either side, `display:none`, zero opacity, off-canvas, 1×1 by declared size), and
  remote CSS and fonts (layout uses the system fonts and the inline CSS only).
- **When the person loads pictures**: the engine fetches them all at once through its
  Nuntius, with no cookies (Nuntius never has any), no `Referer`, an honest generic agent
  string, no client hints. Results are decoded only in the document worker and **kept with
  the message**, so a second view, a reply or a search fetches nothing.
- **Per sender** "always load" applies only when that sender passes DMARC (§7.5), so a
  forged From can't turn on loading.
- **Option, off by default**: load pictures through a Crypta tunnel (vpn.md) so the
  sender sees the tunnel's address, not the person's.
- **Read receipts** (`Disposition-Notification-To`, MDN) are never sent automatically;
  the person can press "Send receipt" in the bar.
- **Calendar invites and `List-Unsubscribe` URLs** are never fetched to "preview" them.

Not done, and why: fetching every image at arrival through a relay (what some platforms do
to blur open times) needs a relay service someone runs; Atrium doesn't have one, and fetching
from the person's own address at arrival tells the sender that the mailbox is live.
§17 D5 asks whether a Crypta tunnel should be the default when one exists.

### 7.5 Who sent it

What Mail shows comes from what was checked, never from what the message says about itself.

- **DKIM** (RFC 6376) verified in the parse jail, with the keys looked up by `mail-sync`
  through the system resolver (only `TXT` for `<selector>._domainkey.<domain>` and
  `_dmarc.<domain>`, DNSSEC-validated by local-unbound where signed). **DMARC** alignment
  (RFC 7489) and **ARC** (RFC 8617) from forwarders the person trusts.
  Mail selects key records by their `p` tag. A signature or key record
  with duplicate tag names cannot verify. A key’s declared type must match
  the signature algorithm. The key’s `h` and `s` tags must permit SHA-256
  and email respectively when present. A signature’s `i` domain must match
  or be a subdomain of its `d` domain. The key’s `t=s` flag requires an
  exact match. A signature with a `q` tag must list `dns/txt`. Mail
  rejects unreadable timestamps, expiry at or before signing time, and
  signatures past their expiry before requesting a key.
  The signed-header list must contain complete field names and at most
  64 entries. Mail accepts folding around the separators. A malformed or
  over-limit list cannot verify against a partial set of headers.
  The signature, body hash and public key must decode completely as
  standard Base64. DKIM allows folding whitespace and optional padding.
  Malformed encodings and trailing data cannot verify.
  A selector may contain multiple DNS labels. Mail checks each label and
  rejects lookup names longer than 253 characters before requesting a key.
  For the sender badge, Mail looks up only DKIM keys whose signing domain
  could align with the From domain. Repeated queries for the same key reuse
  the first answer within the message.
  The parser streams canonicalized body bytes into the DKIM digest and
  reuses whole-body hashes for signatures using the same canonicalization. A signature with a shorter signed length is checked
  against its own prefix and cannot grant a verified-sender badge.
  Each message can use up to six distinct DKIM key lookups. The parse
  worker reserves up to two separate DMARC lookups for the From domain
  and its organizational domain.
  The engine enforces the same limits independently and allows a fresh
  budget only for the next submitted message. Header-only and attachment
  requests grant no resolver lookups.
  [RFC 6376 §3.1](https://www.rfc-editor.org/rfc/rfc6376.html#section-3.1)
  [RFC 6376 §§3.2, 3.5 and 3.6.1](https://www.rfc-editor.org/rfc/rfc6376.html#section-3.5)
  If a valid DKIM signature needs relaxed alignment, a failed policy lookup
  leaves the sender check pending and Mail retries when the message is opened
  again. Mail checks the organizational domain after a successful lookup
  finds no policy at the From domain. Multiple DMARC records or duplicate
  or invalid `adkim` tags leave the alignment mode unknown. Mail retries
  those checks on open. A valid signature from the exact From domain aligns
  under either mode.
  Mail requires a single From field with one parsed mailbox before showing
  a verified-sender badge. Multiple authors or duplicate From fields leave
  the sender unverified while the message stays readable.
  [RFC 5322 §3.6.2](https://www.rfc-editor.org/rfc/rfc5322.html#section-3.6.2)

  The version 7 index upgrade marks saved verified verdicts pending in one
  transaction. On opening a downloaded message, Mail checks it again even
  if it already has a cached document. The upgrade reads index summaries
  and makes no DNS queries.
- **Provider results** require explicit trust in the account’s delivery
  boundary. The receiving MTA must remove outside claims to its own
  `authserv-id` before delivery, and Mail must obtain that ID independently
  of message headers. The parse worker accepts only the first
  `Authentication-Results` field, a single DMARC result, and one
  `header.from` domain matching the message’s sole From mailbox. A local
  verified signature takes precedence. A provider pass can cover a missing
  key or an unsigned message, but cannot override a failed aligned signature.
  Mail leaves provider trust disabled for configured accounts and rejects
  provider verdicts returned by the parser. Mail preserves original headers
  when importing messages into folders, including Inbox. An authenticated
  IMAP or JMAP fetch can therefore return archive bytes with a provider-shaped
  header. Before enabling trust for an account, verify that the provider
  protects its authentication claims across SMTP ingress and mailbox writes
  such as IMAP APPEND and JMAP import, or supplies authenticated delivery
  metadata separately from the message bytes.
  [RFC 8601 §§4.1 and 5](https://www.rfc-editor.org/rfc/rfc8601.html#section-4.1)

  Base JMAP returns message headers and accepts uploaded raw messages through
  `Email/import`. Gmail documents a direct mailbox insert path alongside
  its scanned import path. These interfaces provide no documented guarantee
  that a returned `Authentication-Results` field came from delivery.
  [RFC 8621 §§4.1.3 and 4.8](https://datatracker.ietf.org/doc/html/rfc8621#section-4.8),
  [Gmail message methods](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages#methods)

  **Qualifying a deployment.** Use a dedicated receiving test mailbox on
  the intended provider or tenant, an authorized external sender under a
  controlled domain, and a fresh Mail index. Obtain the accepted
  `authserv-id` and the authoritative ingress route from the receiving
  operator or deployment configuration. Record which inbound connectors
  and authenticated mailbox-write paths are enabled for that account.

  1. Send a message with one From mailbox through the normal external SMTP
     ingress. Use an aligned DMARC pass carried by SPF alone, with no aligned
     DKIM signature, so Mail's local DKIM check cannot account for a positive
     provider result. Match the SMTP acceptance and receiving-side delivery
     record to the Inbox copy using a unique Message-ID and, when available,
     the receiver's queue ID. Fetch the original bytes through the same
     IMAP or JMAP path Mail will use.
  2. Confirm that the receiver added the first `Authentication-Results`
     field, with the independently configured identity, exactly one
     `dmarc=pass` result, and a `header.from` matching the sole From mailbox.
     In an isolated parser check, replay those bytes with and without the
     configured identity. Expect a provider-attributed verification only
     with the identity. Keep account-level trust disabled during qualification.
  3. Run an external-ingress negative control with an untrusted claim to the
     receiver's identity and no aligned authentication. Check the receiver's
     own rejection or quarantine record, or confirm in the retrieved bytes
     that the receiver removed or replaced the outside claim and supplied no
     trusted pass. Correlate the result with receiving-side evidence.
  4. Exercise every enabled mailbox-write path from a separate client,
     including IMAP APPEND and COPY or MOVE into Inbox, JMAP import and
     mailbox changes, and any provider-specific write API in scope. Confirm
     from a fresh index and the fetched bytes or protected metadata that
     these writes cannot acquire the verdict reserved for SMTP delivery.
     A matching header that survives a direct write disqualifies header-only
     trust even while current Mail correctly displays the message as unverified.

  Retain test message IDs, the SMTP and delivery outcomes, and only the
  synthetic evidence needed to compare the controls. If a route or write
  path cannot be qualified, keep trust disabled for that account until the
  deployment exposes a way to prove delivery provenance independently of
  the message bytes.

- Successful DKIM and DMARC TXT answers are cached in the persona’s Mail
  index across restarts until their remaining DNS lifetime expires, capped
  at six hours for positive answers and one hour for empty answers. Mail
  uses zero-lifetime answers for the current check only. Opening an older
  index drops cache rows that lack DNS lifetimes. The cache holds up to
  4,096 names and is shared by the reader and sync. Expired answers,
  resolver failures and records timestamped ahead of the current clock
  trigger a fresh lookup.
- **The header** shows the name, and always the verified domain next to it: "Priya Nair ·
  example.com ✓". A failing or missing check shows the address in full with "not verified".
  A display name that contains an address or a domain different from the real one is shown
  as the real address only.
- **First contact**: "First message from this address" when the persona has never
  received from or sent to it.
- **Look-alikes**: a sender whose domain is confusable (UTS #39 skeleton) or one edit away
  from a domain the person corresponds with gets "Looks like example.com, but is
  examp1e.com", in Mail's chrome. Internationalised domains are shown as punycode when they
  mix scripts (Monstrator's rule).
- **Reply-To** that differs from From's domain is shown in the reply header: "Replies go to
  billing@other.example".
- **Not BIMI** for now: logos need certificate checks and fetches for decoration; the
  verified domain carries the same information.

### 7.6 Links

- A press on a link in the body comes to Mail as `LinkActivated { url }` (Limen, only after
  a press in the child). Mail shows a **link bar** under the message: the destination's
  scheme and registrable domain in bold, the path in light text, *Open* (Enter) and *Copy*.
  The press on *Open* is Mail's `LINK` press for Monstrator (opening-links.md §5), so the
  Navigator (or the `mailto` handler, which is Mail) opens it.
- **Peeled for display**: known redirect wrappers (Microsoft Safe Links, Proofpoint
  URLDefense, Mimecast, Google `/url?q=`, common ESP click trackers whose target is in the
  query) are unwrapped to show the real destination. Tracking parameters (`utm_*`, `fbclid`,
  `gclid`, `mc_eid` and a short list) are removed from the link that opens. In a named
  persona with "keep company link scanning" on (the default for Work), the wrapped link is
  what opens; the person still sees the real destination.
- **Mismatch**: a link whose visible text is a URL or domain different from its destination
  shows both in the bar, the destination first.
- §17 D6: whether links from verified known senders open on the first press, without the bar.

### 7.7 Messages Mail keeps out

Spam is the server's job; Mail shows the server's Junk folder and teaches it (moves to Junk
set `$Junk`/`$NotJunk` keywords where supported). Mail adds its own warnings (above) but
doesn't run a spam classifier of its own in v1.

## 8. Attachments

### 8.1 Seeing them

- Shown as a strip with name, type icon (SVG, from the types table), size, and the type
  detected from the bytes (atrium-types, opening-files T1). A name that disagrees with the
  bytes ("invoice.pdf" that is a ZIP with a script) is shown as what it is.
- **Quick look** in a Limen slot (pdf-viewer for PDF via Folium, doc-viewer for HTML and
  text, Officina converters for office files, the picture viewer for images, Player for
  audio/video with no network), in Mail's window. The slot gets a read-only sealed memfd,
  not a path.
- **All files in a thread** at the top of the conversation; **all files from a person** and
  a Files view across the persona's mail. Files and searches with `has:attachment` show
  one tile per attachment with its file icon, name and size. Tiles use Pergola's raised
  card surface and primary text color for both labels. A press opens the source
  message. Up and Down move between source messages. Visible tiles for locally stored,
  unencrypted PNG, JPEG, GIF and WebP attachments get bounded thumbnails from an unplaced
  Limen doc-viewer. The original is passed on a sealed memory descriptor. Mail keeps the
  resulting pixels in a small in-memory cache and uses the file icon while waiting or if
  extraction, decoding or the viewer fails.

### 8.2 Opening and saving

- **Open and Open with…** Mail's capability-free parser worker handles incoming MIME.
  Mail checks the attachment name and leading bytes with atrium-types. Only a
  recognized type whose family permits app handlers is eligible. Open uses a default
  handler. Open with… asks portcullisd for eligible installed handlers and marks the
  default. Showing or cancelling the menu transfers no attachment bytes.
- **Broker checks.** On selection, portcullisd identifies Mail by its peer UID and
  checks its installed manifest for `open-attachments`. It accepts a basename and one
  memory descriptor, verifies the seals against writes and size changes, and reads the
  header itself. It rejects a type mismatch or an ineligible handler, checks launch
  policy, and spends a Fresco press token bound to the caller before delivery.
- **Read-only delivery.** The selected app receives the descriptor in its own jail,
  with Capsicum rights limited to read, seek and stat. Mail creates no temporary
  pathname. The memory file lasts until its last descriptor closes. An editor saves a
  separate copy through the picker. The recipient's own capabilities govern what it
  can do with the bytes after reading them.
- **Content safety.** Type detection identifies a handler. A correctly identified PDF
  can still contain hostile content. Ordinary Open and Open with… deliver the original bytes.
  Mail performs no malware scan. The UI must not describe a recognized file as scanned or safe.
- **Persona routing.** Portcullis resolves the caller's owner and persona from the
  authenticated peer UID. It selects the document channel for that handler instance,
  launching it in the same persona if needed. If delivery fails, Mail reports the
  refusal. An explicit transfer across personas follows personas.md §6.
- **Save** goes through Scrinium's picker (Save target, persona places only), with the
  origin written to `atrium.origin` ("mail: from priya@example.com, 2026-11-15") like a
  Navigator download.
- **Nothing runs**: executables, scripts, shortcuts, disk images and installers are shown
  and savable but no "Open" is offered (opening-files §1). Mail also excludes Atrium app bundles from
  Open and Open with…. Installation of a saved bundle follows the installer’s signature checks.
- **Encrypted ZIPs and PDFs** ask for their password in Arca's field (Officina O7a's path).

#### 8.2.1 Open sanitized copy

**What opens.** Offer *Open sanitized copy* for an attachment that passes §8.2's
type checks as HTML, PDF, DOCX, ODT, XLSX, ODS, PPTX or ODP. Mail keeps the original attachment
in the message and opens the completed copy in the persona’s default PDF handler.
Both `invoice.html` and `invoice.pdf` produce `invoice-sanitized.pdf`.

**HTML input.** Process the attachment itself through the parse jail's HTML
profile (§7.3). Load the normalized document into the jailed Navigator
`doc-viewer` through Limen. Use Navigator's native document scene, lay it out at
paper width, and invoke its Officina PDF writer in a dedicated sanitized-export
mode. Emit laid-out text with bundled fonts, supported vector paint and locally
supplied images decoded under a budget and re-encoded from pixels. Preserve text
selection where the writer has a glyph-to-text mapping. Omit remote resources,
including previously cached ones. The worker receives only the document and its
approved resources, with no network, mailbox or secret-store access.

**What gets stripped.** Drop scripts, event handlers, frames, embedded objects,
forms and controls, media, external references and source metadata. Retain a link's
displayed label as ordinary text. Suppress the URI annotations that ordinary
printing emits. Build the PDF from allowed paint operations only, without PDF
actions, forms, attachments, source HTML, source fonts or original image streams.
A displayed address or misleading sentence can still appear as text. This action
makes a passive copy and makes no malware-scan claim.

**PDF input.** The reader explains “PDF and Office copies are page images. Search and text
selection are lost.” Mail sends the sealed attachment to Limen’s fixed
`pdf-sanitizer` worker, `org.atrium.folium.sanitizer`. The jailed Folium binary
renders the crop and rotation of each page on white at 144 dpi. Its writer
emits a fresh catalog and page tree with one RGB image per page. Visible words
and addresses become pixels. The copy drops text layers, accessibility tags,
fonts, active actions, metadata, embedded files and prior revisions.

The initial profile accepts simple fills and strokes, printable ASCII text in
the built-in Helvetica, Times-Roman and Courier faces, and axis-aligned 8-bit
DeviceGray or DeviceRGB images with raw or Flate samples. Export requires each
content stream and drawing operation to pass the stricter Folium checks. Forms,
annotations, optional content, encryption (including an empty user password),
repaired page trees, unsupported drawing or image codecs, and exceeded budgets
refuse the entire conversion. Limits include 16 MiB of source, 64 pages,
8 million output pixels per page and 24 million across the document.

**DOCX and ODT input.** Mail hands a sealed copy of the selected part to its
one-shot `office-copy` worker. Portcullis starts the worker in its own jail.
It enters Capsicum before reading the input and needs no mailbox, network,
file picker or external font directory. The first profile supports minimal
text documents with paragraphs and automatic pagination. DOCX also supports
bold, italic and a break before a paragraph. The worker checks package identity
and the XML structure before calling Officina’s importer. It compares the
source paragraphs to the model, paginates with the pinned fonts, and draws
each glyph outline on white at 144 dpi. An incomplete import, missing glyph,
clipped outline or unaccounted page item refuses the entire document.

Plain documents saved by Officina can also carry its default stylesheet and
page setup. The worker reconstructs the package from its paragraphs and requires
every uncompressed part to match. Tables, pictures, hyperlinks,
custom styles, headers and footers, fields, tracked changes, macros and
encrypted packages currently cause refusal, including when only the last page
uses the feature. Limits include 8 MiB of input and inflated package data,
4,096 paragraphs, 64 pages, 8 million pixels per page, 48 million pixels in
total, and 32 MiB of output. The jail returns a bounded list of page dimensions
and compressed RGB samples. Mail checks the exact pixel length for every page
and writes a fresh image-only PDF with the same page writer as Folium.
Search, selection and accessibility text are lost.

**XLSX and ODS input.** The same jailed Officina worker produces a snapshot
of the workbook as saved. Each worksheet starts on a new page in tab order.
Its name appears on every page, including an otherwise empty sheet. A sheet
extends to its last cell, merge or chart. Wide or long sheets paginate down
and then across. Text, numbers, booleans, supported number and date formats,
cell sizes, simple styling and merges become 144 dpi page images.
Mail identifies formula results as saved values. The worker requires an
explicit, typed cache on each formula cell and removes the formula before
import. A cached zero remains zero. The copy loses formulas, search,
selection and editing.

Minimal unstyled XLSX and ODS packages have a strict cell reader. Richer
packages must match the supported workbook reconstructed by Officina,
including relationships, chart parts, cached series and styles.
This is a conservative subset of both formats. Desktop applications can
produce valid files outside it. Two-dimensional column, bar, line, area,
scatter, pie and doughnut charts are eligible when their anchors, labels,
legend, local series and every plotted point fit. A shortened series,
clipped label, chart or merge crossing a page boundary, hidden or very-hidden
sheet, hidden range, print area, unsupported format or drawing, macro,
encryption or missing cache refuses the whole workbook. No external resources
are fetched. Limits include 24 worksheets, 4,096 rows and 256 columns per
sheet, 100,000 cells during import, eight series per chart, 64 points per
series, and the Office worker's workbook-wide pixel and byte limits.
Mail receives compressed RGB samples only after the final page is complete.

**PPTX and ODP input.** The jailed Officina worker returns one 144 dpi image
per slide in presentation order and at the original slide proportions, including
blank slides. The initial profile covers Officina's stock blank layout, plain
text in rectangular frames, solid rectangles, supported static master and
layout decorations, and local static PNG pictures. PPTX pictures can use a
rectangular crop. Officina reports ODP picture crops as incomplete, so those
decks are refused. Silent supported transitions and speaker notes are omitted.
The reader explains the loss of notes, text search and selection.

The Title Slide and Title and Content profiles use Officina's stock templates
and can be mixed with blank slides. PowerPoint placeholders resolve through the
matching layout and master. ODP must account for the corresponding master page
and saved presentation styles. The worker preserves paragraph alignment,
spacing, wrapping, supported bullets and numbering, and mixed sizes, weights,
italic, solid colors and supported text decorations. The profiles accept the
stock Officina text font families and the stock bullet font through Atrium's
font mapping. Empty layout prompts stay out of the output. Rich text and
decorations must fit inside their frames, including the final slide.

The worker reconstructs the static deck and compares all package parts,
relationships, styles and slide XML before drawing. Valid decks with custom templates, unsupported text effects or incompatible
producer markup can be refused. Hidden
slides, builds, audio or video (including posters attached to a video),
external objects, encryption, missing parts, unknown paint operations and
text that cannot be drawn completely refuse the whole deck. Limits include
64 slides, 8 million pixels per slide, 48 million pixels overall and a
32 MiB output. Mail receives pixels only after the final slide succeeds.

**Delivery and failure.** Return a completed, sealed, read-only PDF descriptor.
Apply §8.2's broker checks and same-persona routing to that descriptor. If conversion
outlasts the activation token, ask for a fresh press to open the completed copy.
Bound input, decoded pixels, layout time, pages and output bytes. On refusal,
timeout, worker failure or truncated output, explain that the copy could not be
created and deliver neither a partial PDF nor the original.

**Acceptance check.** Use an HTML fixture with selectable text, a local picture,
a labelled link, a form, script and a remote picture. Verify the generated PDF
renders the text and local picture, the remote request count stays zero, and PDF
object inspection finds no URI annotations, actions, forms or embedded files.
Verify a same-persona PDF handler receives the sealed PDF, an unsupported input
has no action, and an over-budget conversion delivers no descriptor.

### 8.3 Sending big files

Over a size the account allows (from `SIZE` / JMAP `maxSizeUpload`, default 20 MB), compose
offers "Send as a link" to a network share the person set up (network-shares.md: WebDAV,
SMB, SFTP) or a JMAP blob link where the server supports it. Later, not v1 (E7).

## 9. Writing

### 9.1 Compose

- A compose window per message (a Pergola window, so several drafts side by side), or
  inline in the thread for replies.
- Rich text uses `officina-text` with a **mail profile**: paragraphs, bold/italic/underline,
  links, lists, quotes, inline images, simple tables; sent as `multipart/alternative` with a
  plain text part generated from it. A "plain text only" setting per account and per
  recipient.
- **Recipient field**: completion from the persona's address book (§14.2); a recipient
  outside the account's domain in a Work persona is coloured; replying to a
  first-contact or look-alike sender shows the same note as on reading.
- **Drafts** saved every few seconds to the engine (and to the server's Drafts folder), so a
  crash loses nothing.
- **Attachments** from the Scrinium picker (read-only descriptor), drag and drop (Tabula),
  or the clipboard. Forgotten-attachment check: "attached" in the text with no attachment
  asks once.
- `mailto:` links arrive from Monstrator as `LINK` on Mail's document channel and open a
  compose window filled from the link. Monstrator already shows scheme only; Mail shows the
  whole prefilled message before anything is sent and never sends from a link. A `body=`
  that is long or has hidden characters is shown, not hidden.

### 9.2 Identities

Per account one or more From addresses (aliases), signatures per identity, and **reply from
the address the mail was sent to** (E12) by default.

### 9.3 Undo send and send later

- **Undo**: a sent message waits in the engine for 10 s (setting: 5–30 s) before the
  courier submits it; *Undo* puts it back into compose.
- **Send later**: on JMAP servers with submission holds, or SMTP servers that offer
  `FUTURERELEASE` (RFC 4865), the hold is on the server, so the machine can be off.
  Otherwise the engine keeps it and Mail's resident background sends it on time; if the
  machine was off it asks on next start: "2 messages were due while this computer was off.
  Send now?"
- Every send is logged in the activity line with the time it really left.

### 9.4 Sending is a press

A message leaves only on a press of *Send* in its compose window (frescod activation token,
spent by the engine), or because the person scheduled it. The mail courier caps submissions
per account (60 an hour by default, raisable in settings) so a compromised Mail can't spam
the person's contacts quietly; going over shows a notice.

## 10. Signing and encryption

### 10.1 S/MIME (v1)

- **Signing** with a certificate on a smartcard or token through Sigillum §10.2
  (`identity.certificate`: chooser and PIN each time, or the card session decision 7
  allows), or a software certificate Arca holds (`arca_sign`). The persona's tokens only.
- **Encrypting** to recipients whose certificates Mail has seen in their signed mail or in
  the address book; the session key is wrapped per recipient and for the sender.
- **Decrypting**: the parse jail finds the recipient info, Arca or the card unwraps the
  content key (`arca_decrypt`, or the card through Sigillum), and the parse jail decrypts
  the content with it. Neither Mail nor the parse jail sees a private key.
- **Verifying**: signature and chain checked in the parse jail against the system trust
  store and the person's added CAs; result shown in the header ("Signed by Priya Nair,
  certificate from Example CA"), never as a padlock drawn by the message.
- Decrypted messages are stored encrypted (as received) and decrypted again on view; the
  search index holds their text only in a named persona's encrypted volume, or not at all
  (setting, default: index).
- Mail's CMS, X.509 and MIME processing stays in Rust. Arca uses FreeBSD
  base OpenSSL for the private-key operation.

#### Legacy RSA key transport with Arca

Mail can write RSAES-PKCS1-v1_5 envelopes. Its installed Arca reader
supports the fixed OAEP profile in §16. As a result, even a Sent copy
using the sender’s enrolled RSA certificate can be unreadable on this
software-key path. Signature verification is a separate operation.

Legacy receiving is disabled. The following design defines the proposed
receive-only path and its verification gate.

- **Explicit local open.** Mail may offer **Open legacy S/MIME message**
  when the selected, fully downloaded message has a supported legacy
  envelope. The user confirms that action on a trusted Arca sheet in
  the same persona. The sheet identifies the account and message without
  treating the outer mail headers as authenticated. Merely selecting a
  message, reopening a window, fetching mail, indexing or rendering a
  preview never requests legacy key use. Each new open needs a new
  confirmation.
- **Profile and routing.** The first profile covers CMS `EnvelopedData`
  carrying `id-data` with AES-128-CBC or AES-256-CBC and one unambiguous
  match for a dedicated legacy certificate belonging to the selected
  account in this persona. The jailed parser validates the envelope and
  its bounds from the same immutable local bytes throughout the open.
  Mail selects the route from the validated algorithm identifier.
  Mixed or ambiguous matches, unsupported parameters, and an envelope
  addressed only to an OAEP key stay closed. OAEP failure ends the OAEP
  attempt without invoking legacy RSA. Legacy failure ends the legacy
  attempt without trying OAEP, another key, or another persona.
- **One failure outcome.** Authorization, enrollment, provider, unwrap,
  content decryption, and parsing failures after the action all leave
  the message closed with **Couldn’t open this legacy S/MIME message.**
  Cancellation dismisses the sheet and keeps the message closed. Mail
  gets only the completed local view or the generic outcome. It never
  receives an intermediate decryption result or logs a cryptographic
  failure reason.
- **Local view.** The first version renders only bounded local text
  from the decrypted message. It keeps the stored message encrypted
  and discards the view on close, session lock, or persona switch.
  The open does not trigger remote requests, receipts, notifications,
  indexing or automatic mailbox changes. An unsigned message remains
  unsigned. A valid inner signature is required for a verified-sender
  indicator.

The disposable verification bundle adds explicit synthetic open, enroll
and forget actions in Mail Settings. It uses the signed Mail launch’s
persona, two synthetic received messages and the jailed Arca daemon’s
trusted-UI dispatch. The ordinary bundle omits these actions and role
grant. The trusted sheet names the fixed synthetic Work account.
Opening a message never enrolls a key. The signed gate covers
enrollment and forget cancellation, refusal before enrollment and after
forgetting, successful opening after enrollment and re-enrollment, and
Personal refusal. Management actions start no reader. The open checks
verify clean reader exit.

The synthetic Settings action selects the local fixture account and
message and hashes the complete stored bytes before requesting the
sheet. Arca reserves those bytes and the selected account and message
IDs. The sheet shows the account and binds the press to this snapshot.
The jailed reader extracts MIME from the reserved bytes. The action resolves its outcomes locally, without selecting
or refreshing the regular reader. The signed gate seeds an
unread copy of each fixture in each persona and checks the flags and
mailbox-operation queue after each outcome, including the repeated
timing runs. In the regular
reader, opening an unread conversation queues a Seen update
independently of whether the message decrypts. A legacy preview must
keep its request and outcome outside that update, HTML rendering and
remote-picture loading. A mailbox provider can observe ordinary read
activity. The production gate must verify that the legacy action itself
adds no outcome-dependent mailbox changes or external activity.

The selected local message supplies the account association for the
sheet. The proposed JMAP path also requires an Arca-authenticated
receipt binding the exact downloaded bytes to an authenticated account
instance and generation. The trusted sheet shows the verified sign-in
and service. Mail's address and database ID remain local labels. Mail
must persist a removal intent, stop offering the preview, and obtain
Arca's revocation acknowledgment before deleting local account data.
A pending removal survives restart and retries against the same
instance. A newly added account gets a fresh instance.

The next disabled synthetic batch should exercise the JMAP proof and
receive receipt, then inject failures between the revocation fence,
worker cancellation and local cleanup. Include a real signed Work
launch, a second account in Work, and a Personal control. Verify refusal
for a substituted account or message, a shared account, a stale
challenge, an imported copy, a restarted removal and a recreated
persona. Verify the approved account still previews its own received
fixture while unrelated accounts retain their own access. No live
provider or mailbox writes are needed for this batch.

See [Arca §9.2.1](arca.md#921-proposed-legacy-smime-receive-operation),
[RFC 8017 §6](https://www.rfc-editor.org/rfc/rfc8017.html#section-6),
and [RFC 3218](https://www.rfc-editor.org/rfc/rfc3218.html).

### 10.2 OpenPGP (later)

With `rpgp` (MIT/Apache; Sequoia is LGPL and out per LICENSING-POLICY.md), keys in Arca
(key class, use-not-read), Autocrypt headers and WKD lookups (through Nuntius) for finding
keys, and an "encrypt when every recipient has a key" switch. Outbound PGP/MIME
includes Autocrypt-Gossip keys for visible To/Cc recipients inside the encrypted
entity. It excludes the sender and Bcc-only recipients, and caps added headers at
256 KiB. §17 D7.

### 10.3 What the person sees

One line under the subject: *Signed by…*, *Encrypted*, *Signature not valid*, or nothing.
Encryption in compose is a lock toggle that is available only when every recipient has a
key, with the reason when it isn't.

## 11. Organising

### 11.1 Conversations

- Threads by `References`/`In-Reply-To`, falling back to subject within 14 days; JMAP
  `threadId` when the server has it. Splitting and merging by hand.
- Quoted text below the new text is folded with a "show quoted" line; signatures and
  long legal footers folded too.
- "New since you last looked" line in long threads; jump to it on open.
- A thread's files at the top (§8.1).

### 11.2 Search

- Local full-text index in the engine (a permissively licensed Rust index such as
  `tantivy`, or own), over headers, text, and **text extracted from attachments** in jails
  (Folium for PDF, Officina converters for office files; images not OCR'd in v1).
- Operators: `from:`, `to:`, `subject:`, `has:attachment`, `filename:`, `before:`/`after:`,
  `is:unread`, `in:`, `larger:`; plain words otherwise. Results as you type.
- **Saved searches** show as folders (smart folders), per persona.
- Server-side search (IMAP `SEARCH`, JMAP `Email/query`) only for mail outside the offline
  window.

### 11.3 Senders and lists

- **One-press unsubscribe**: `List-Unsubscribe-Post` (RFC 8058) is done as a POST through
  Nuntius with no cookies, after a press; a `mailto:` unsubscribe opens a prefilled
  compose; a web-only one opens in the Navigator. Afterwards "Block future mail from this
  list" moves later ones to Trash.
- **Newsletter lane**: mail with `List-Id` / `List-Unsubscribe` from senders the person
  hasn't written to; read with reading settings; one view of "all newsletters, newest
  first", independent of folders.
- **Screener** (E6, off by default, offered at setup): mail from addresses the persona has
  never received from or written to goes to *New senders*; Accept once moves the sender's
  mail to the inbox and remembers; Refuse files future mail under *Screened out*. The
  screener is a local rule; nothing bounces.
- **Lanes** (E10, later): People / Updates / Newsletters from readable local rules over
  headers (`List-Id`, `Precedence`, known transactional senders, schema.org types), editable,
  never a cloud classifier.

### 11.4 Later: flags, snooze and reminders that don't get forgotten (Shankar 2026-11-16)

Shankar: "flags, reminders, look later in a way that we won't mark them and forget about
them." The usual failure is a flag with no date: it is easy to set, nothing ever brings it
back, and after a month the flagged folder is a second inbox nobody reads. So in Mail
**nothing set aside is without a time it comes back**, and **anything set aside has to be
closed, not just left**.

**One action, *Later*** (key `l`), replaces flag, star, snooze and pin. It asks two things
in one small sheet, both with defaults so it is one press when you're in a hurry:

- **What for**: *Reply*, *Read*, *Do*, or *Waiting* (for someone else). Default: *Reply*
  when the last message is to me, *Read* for lists and newsletters.
- **When**: *This evening*, *Tomorrow morning*, *This weekend*, *Next week*, a date, or
  *Someday*. *Someday* is still a date: 30 days out, when it asks again.
  An optional one-line note ("send Priya the numbers") is shown when it comes back.

**What happens:**

- The thread leaves the inbox (unless "keep in inbox" is on for that kind) and goes to the
  **Later** list in the sidebar: *Overdue*, *Today*, *Upcoming*, *Waiting*, by date. Its
  count is always shown; overdue ones are marked.
- **At its time it comes back** to the top of the inbox with its note and when it was set
  aside ("Set aside Mon: send Priya the numbers"), and a notification if the person wants
  one. Quiet hours apply (§12): a Work item due on Saturday comes back on Monday morning.
- **Closing is automatic where Mail can tell**: a *Reply* item closes when you send a
  reply in that thread; a *Waiting* item closes when someone replies (the follow-up of
  §9, "remind me if nobody replies in N days", is a *Waiting* item set on send); a *Read*
  item closes when the message has been open and scrolled to its end. *Do* items close
  only with *Done* (key `d`).
- **New mail in a set-aside thread** brings it back at once if the new message is to me
  and from a person; otherwise it waits for its date.

**So they don't rot:**

- **Daily review** at a time the person picks (default: the start of the persona's
  working hours, or 9:00): one notification, "3 due today, 2 overdue", which opens the
  Later list with one-key answers on each row: *Done* (`d`), *Later again* (`l`, with the
  same choices), *Drop* (`x`, no longer needed). Nothing else is asked.
- **Pushed-back count**: an item moved again three times is marked "pushed back 3 times"
  and the review asks *Do it now*, *Drop*, or *Make it someday*. No silent infinite snooze.
- **Overdue items don't pile up quietly**: after 7 days overdue an item is asked about in
  the review on every day until it is answered; after 30 it moves to *Dropped* with an
  undo, so the Later list stays a list of real things.
- **Weekly look** (optional, Friday afternoon by default): everything due next week and
  everything *Waiting* for more than 7 days, so chasing people is a habit.

**Where it is stored**: in the engine, per persona, with the thread's message ids, kind,
date, note and history. The server sees `\Flagged` on the newest message (so phones and
webmail still see it as flagged) and, for snoozed threads, the `$Snoozed` keyword and a
hidden, Mail-managed `Snoozed` folder so other clients show it gone. Mail creates the
folder only when needed and uses `Atrium Snoozed` if the name is already taken. Only
the Inbox copies Mail set aside are moved. On a successful sync once due or brought
back early, Mail returns those copies to their original Inbox and clears
`$Snoozed`. Other JMAP mailbox memberships stay in place. IMAP accounts need native
`MOVE`; local Later and the keyword still work when server moves are unavailable.
The folder is hidden in Mail’s sidebar. A thread flagged elsewhere arrives
as a *Reply* item due tomorrow morning, so even flags from another client get a date.

**Later** is per persona: the Work list shows only Work mail, and the review respects each
persona's quiet hours.

### 11.5 Local assistance (later, opt-in)

Thread summaries and "draft a reply" by a model that runs on this machine only, if Atrium
has one; nothing leaves the machine; off by default; never on encrypted mail unless the
person turns that on. §17 D1 lists it as later.

### 11.6 Rules

Local rules (from/to/subject/list → folder/flag/label/notify) in the engine, and
**ManageSieve** (RFC 5804) for servers that have it, so rules run when the machine is off.
Vacation replies through Sieve or JMAP `VacationResponse`. (Built: §16, "Filters on IMAP
servers through ManageSieve".)

### 11.7 Views: conversations or messages, filters, grouping (Shankar 2026-11-16)

- **Conversations or messages, per folder.** A toggle in the list header: *Conversations*
  (one row per thread, sorted by its newest message, with a count and every participant)
  or *Messages* (one row per message, strictly chronological). Default: Conversations for
  the inbox and ordinary folders; Messages for Sent, Drafts, Trash, Junk and the
  newsletter lane, where threads add nothing. The choice is remembered per folder and per
  saved search. A conversation shows messages from every folder (Sent included) unless
  "this folder only" is on.
- **Sort**: newest first (default), oldest first, sender, subject, size; unread first as
  an option.
- **Quick filters**: chips above the list, combinable: *Unread*, *Flagged*, *To me*
  (I'm in To, not Cc or a list), *From people* (not lists or automated senders), *VIPs*,
  *Has attachment*, *Needs reply* (I was asked something in the last message and haven't
  answered: a thread whose last message is to me and not from me), *Snoozed back*. Typing in
  the search field narrows the same list; any filter set can be saved as a smart folder
  (§11.2).
- **Grouping** (optional, off by default): section headers by *Date* (Today, Yesterday,
  This week, Earlier this month, by month after), *Sender* (all of one person's mail
  together, newest sender first), *Account* (in the unified inbox), or *Lane* (People /
  Updates / Newsletters, once lanes exist, E10). Sections fold, and a folded section keeps
  its unread count.
- **Everything is local**: filters, grouping and sort run in the engine's index, so they
  are instant and work offline; nothing is written to the server except what the person
  does to messages.

## 12. Notifications

- Through Praeco, drawn by Forum (tabula.md §5). A post is readable without opening Mail
  (Shankar 2026-11-16, tabula.md §5.4): the whole subject as the title (wrapped, not cut),
  sender and verified mark as the subtitle, and the first 2 KiB of the new text (quoted
  text and signature removed, plain text from the parse jail) as the body, which the toast
  expands to in place. Locked: "Mail · 3 new" only. Logged out or someone else's session:
  nothing. Screen shared: no titles or bodies. Encrypted mail: "Encrypted message from …".
- **Quiet by default** (E5): notify for mail from people (not lists, not automated
  senders) and for threads the person has written in; everything else is counted, and a
  digest notification comes at the person's chosen times.
- **VIPs**: always notify (except in quiet hours, below, unless the person lets them through).
- **Sounds per account** (Shankar 2026-11-16): each account, and VIPs, can have its own
  sound, chosen from the system's set of notification sounds (or none). Mail names the sound
  in the Praeco post; Praeco/Forum play it through Lyra at the notification volume. Mail
  never ships or plays a sound file of its own, and a message can't pick one.
- **Quiet hours per persona** (Shankar 2026-11-16): a schedule per persona, for example
  Work: weekdays 9:00–19:00, so no Work mail notifies in the evening or at weekends.
  Outside the schedule mail still syncs and the badge count still updates, but nothing
  pops up or sounds; what arrived is in one summary at the start of the next working
  period. Switches: "let VIPs through" (off by default) and "let replies in my threads
  through" (off). The schedule is kept in the instance's settings and shown in Curia's
  notification page beside Atrium-wide Do Not Disturb, which always wins.
- **Actions** (Archive, Mark read, Reply) on a one-message notification, through Praeco's
  notification actions (tabula.md §5.5): each action id names its message, so a press
  that starts Mail, or comes after a restart, still acts on the right one.
- Per persona; the persona badge comes from Forum (personas.md §7), not from Mail.

### 12.1 No storm of pings after a gap (Shankar 2026-11-16)

Shankar: "Tons of pings when new mail arrives suddenly, maybe due to a network
disconnection. Very annoying. Same with meeting reminders that suddenly show up." The
cause is a client that notifies for everything it *learns about* rather than for what is
*new to the person now*. Mail's rules:

- **Only fresh mail pings.** A message notifies individually only if the server received
  it within the last 10 minutes when Mail learns of it. Anything older (it arrived while
  the machine slept, the network dropped, or the server was slow) never pings one by one.
- **Catch-up is one summary, silent.** After a reconnect, wake from sleep, or any sync that
  brings more than a few older messages: one notification, "While you were away: 23 new,
  4 from people (Priya, Arun…)", no sound, replacing any earlier summary rather than
  stacking. The People ones are listed in it; the rest are counted.
- **Never for bulk work**: the first sync of an account (§6.4), a resync after the server
  reset its ids (`UIDVALIDITY` change), mail moved between folders, imports.
- **Bursts collapse.** More than 2 notifications within 30 s for a persona become one
  grouped notification that updates in place ("5 new messages"); at most one sound per
  minute per persona, however much arrives.
- **Already read elsewhere, no ping.** If the message is `\Seen` by the time Mail would
  notify (read on the phone), it doesn't; if it is read elsewhere after notifying, the
  notification is withdrawn from Forum's list.
- **Late reminders go quiet.** A *Later* item (§11.4) or an invite reminder (§14.1) that
  comes due while the machine was asleep or offline is shown once, silently, in the next
  summary ("Due while you were away: send Priya the numbers"). A reminder for a meeting
  that has already started more than 5 minutes ago, or has ended, never pops up; it is in
  the history only. Several overdue reminders are one summary, not one each.
- **Quiet hours win** (§12): what arrives inside them is in the next working period's
  summary, also silent.

**For every app, in Praeco** (Shankar 2026-11-16: "Yes, system wide"): these rules are
now tabula.md §5.3, so a calendar or chat app can't storm either. Mail sets the event time
on every post.

## 13. Accounts across personas

### 13.1 One instance per persona

Following personas.md: Mail · Personal and Mail · Work are separate instances with
separate stores, Arca personas, routes (a Work VPN applies to Work mail) and tokens. The
unified inbox covers the accounts of one persona only. A person with only Personal sees
none of this.

### 13.2 Crossing

Forwarding a Work message to a Personal account's address is not blocked (it's mail), but
Mail shows "This goes outside Work" when the recipient isn't in the Work persona's known
domains. Dragging a Work attachment into a Personal app goes through the persona crossing
rules (off by default).

### 13.3 Private reply addresses (later)

With a custom domain that has a catch-all, Mail can make an address per sender or site
(`shop-xyz@me.example`), remember it, and reply from it. Hosted alias relays (the "hide my
email" kind) are Loculus's aliased-identity item (loculus.md), out of scope here.

## 14. Calendar invites and people

### 14.1 Invites

Mail parses a bounded invitation summary in its parse jail. **Review in Calendar…** opens the selected calendar part in the same persona. Calendar compares a proposed move with the saved meeting. **Accept…**, **Maybe…** or **Decline…** returns a choice to the Mail message that started the review. Mail shows the sending identity, organizer, proposed time and response before **Send response**. Cancel leaves the outbox empty. Mail revalidates the original request and queues the single-recipient iTIP reply atomically with its revision receipt. The receipt survives delivery and restart. [Calendar invitation review and synthetic gate](calendar.md#711-reviewing-an-invitation-from-mail)

Mail keeps parsed scheduling revisions in the inbox for review. Positive-sequence organizer requests, cancellations and scheduling replies bypass the individual and burst notification paths. A polling gap of at least one minute opens a catch-up period for scheduling mail. Deliveries dated at or before that boundary share one low-urgency summary, including pages synchronized later. A same-persona Calendar review compares the selected one-off change with the accepted meeting and remembers the highest reviewed revision. [Calendar meeting changes](calendar.md#723-reviewing-repeated-organizer-changes)

For unopened one-off updates, Mail queues full verified inbox candidates and retries delivery after a restart. The isolated parser checks the selected scheduling part and identifies the invited account address. The signed Calendar update capability lets Mail deposit a proposal for its own persona and receive a delivery receipt. Mail preserves the unread flag. The user still reviews and confirms each outgoing response in Mail. [Unopened meeting updates](calendar.md#724-unopened-updates-to-an-accepted-meeting)

Before queueing a one-off RSVP, Mail compares eligible inbox updates with the reviewed invitation. A newer verified revision replaces the Send action with **Review latest invitation**. The sheet shows the reviewed and latest times or the cancellation. The button spends its own display activation to open the specific replacement delivery in Calendar. The original response choice expires with the sheet. [Late changes at Send](calendar.md#725-a-meeting-changes-while-the-rsvp-is-open)

A change to one occurrence gets the same final-Send check using its original recurrence ID. Equivalent zoned identifiers match across deliveries and previous RSVP receipts. The outgoing reply carries the property from the reviewed invitation. Updates to another date leave this response available. [A single occurrence changes before Send](calendar.md#726-a-single-occurrence-changes-before-send)

When a verified “this and future meetings” cancellation arrives during an occurrence RSVP, final Send shows the inclusive cutoff in the organizer’s clock and offers to review that cancellation in Calendar. Mail checks the original recurrence ID, so an earlier meeting moved beyond the cutoff can still receive an individual reply. [Range cancellation during an RSVP](calendar.md#727-a-range-cancellation-arrives-while-an-occurrence-rsvp-is-open)

For a grouped cancellation, Mail checks the original slot and the revision attached to that slot. If the date is covered, the paused confirmation offers to open the batch in Calendar. An unlisted occurrence keeps its own Send action, including when its proposed time matches a cancelled meeting. [Grouped cancellation during an RSVP](calendar.md#728-a-grouped-cancellation-arrives-while-an-occurrence-rsvp-is-open)

A verified weekly request that skips the occurrence being answered pauses Send and links to Calendar’s skipped-date review. Mail compares the original slot against the organizer’s exclusions and checks for a newer revision before queueing the reply. [Weekly exclusions during an RSVP](calendar.md#729-a-weekly-invitation-skips-the-occurrence-being-answered)

Recurring requests show the organizer’s scope again at final Send. Mail derives the original occurrence independently from the selected part and includes that occurrence identifier in an individual reply. Duplicate detection separates each occurrence from its siblings and the whole series. An organizer cancellation opens Calendar’s removal review and has no Send action. [Calendar scopes and synthetic gate](calendar.md#712-reviewing-a-recurring-meeting-or-cancellation) A bounded series also shows the count or end time and the number of included moves. The selected part binds the reviewed limit and every original occurrence to a whole-series response. [Grouped review](calendar.md#713-weekly-invitations-with-an-end-and-included-moves)

For a cancellation listing several dates, Mail binds each original occurrence and its individual revision to the Calendar review. Calendar offers one local removal and one Undo for the group. [Grouped cancellations](calendar.md#714-reviewing-several-cancelled-occurrences)

For a weekly request with `EXDATE`, Mail binds the skipped slots to the selected delivery and includes their count in response review. Calendar shows each date and resolves any local move privately. A whole-series reply addresses the organizer and contains only the attendee’s series response. [Reviewing skipped dates](calendar.md#715-reviewing-dates-skipped-by-a-weekly-invitation)

For a weekly range update, Mail binds the original slot and `RANGE=THISANDFUTURE` to response review. The organizer receives one RSVP with that same recurrence identifier and range. Calendar keeps the list of affected local dates within the selected persona. [Changing this and future occurrences](calendar.md#716-changing-this-and-future-occurrences)

A directly delivered range cancellation carries the organizer’s cancellation method and original cutoff to Calendar. Calendar reviews the affected dates and offers one local Undo. Mail sends no response for a cancellation. [Cancelling this and future occurrences](calendar.md#718-cancelling-this-and-future-occurrences)

A newer verified request at the original cutoff or a later original slot can reopen the remaining weekly meetings for review. Mail binds the response to the requested restart slot. Saving is local. If the person chooses to respond, Mail receives the original range scope and RSVP. Calendar keeps the private appointment choices. [Reinstating a cancelled range](calendar.md#719-reinstating-a-cancelled-range) · [Restarting partway through a cancelled range](calendar.md#720-restarting-partway-through-a-cancelled-range)

A separately delivered request for one occurrence can bring back that date inside a cancelled interval. Mail verifies the exact recurrence ID on the response. Calendar retains the decision about any private copy. [Bringing back one meeting](calendar.md#721-bringing-back-one-meeting-inside-a-cancelled-interval)

A cancellation and later reissue of that meeting use the same original recurrence ID. A response to the reissue uses its new sequence and single-occurrence scope. Standalone appointments stay in Calendar. [Cancelling and reissuing a restored meeting](calendar.md#722-cancelling-and-reissuing-a-restored-meeting)

### 14.2 People

Mail keeps a per-persona **address book**: addresses the person wrote to or replied to,
plus imported vCards, with S/MIME certificates seen and "always load pictures" choices.
CardDAV sync and a Contacts app are a separate spec (§17 D8).

### 14.3 Structured cards (later)

schema.org JSON-LD in HTML mail (orders, flights, reservations) parsed in the parse jail
into small fixed cards, shown only when DMARC passes for the sender's domain.

## 15. Layout (Shankar 2026-11-16: "what should be the UI layout to make it intuitive")

Mockup: `docs/design/mail-layout-mock.html` (an HTML sketch in the visual-language tokens,
not Pergola; screenshot in project files `mail/mail-layout-main.png`).

### 15.1 Principles

- **Three columns people already know** (places, list, reader), so nothing has to be
  learned before the first day; what is new (Later, verified senders, the link bar) sits
  where the familiar thing was.
- **One obvious next step per message**: Reply, Later, or Archive ("done"). Archive is the
  primary action, not Delete, so the inbox empties without fear; everything is undoable for
  10 s from an in-window undo bar.
- **Search is the main way to find things**, so it is the widest control at the top, over
  the list and reader, with operator hints as you type.
- **Trust is shown in Mail's chrome, never inside the message**: the verified domain on
  every sender, warnings in a band above the body, the remote-pictures bar, the link bar.
  The message body is a framed slot (Limen) that can't draw over any of them.
- **The persona is the system's**: frescod's strip shows the persona chip and forum-wm the
  coloured frame (personas.md §7); Mail never draws them.

### 15.2 The main window

The sidebar and its folded rail use Pergola’s chrome surface. Unread counts use
semibold primary text, with the danger color for overdue Later items. The empty reader
uses the secondary text token for “Choose a message to read”. Message list previews
and dates use the primary text token at the same size as the sender and subject.

```
┌ strip: Mail · [Work] ─────────────────────────────────────────── (frescod) ┐
│ [Write]   [ Search mail and attachments…   from: has:attachment ]   Ctrl-K │
├──────────────┬──────────────────────────┬──────────────────────────────────┤
│ Inbox     12 │ Inbox  [Conversations|Msgs]│ Subject, in full                │
│ Later 2!· 3  │ (Unread)(To me)(Needs reply)│ people · 4 messages · 2 files   │
│ Waiting    4 │ TODAY                     │ [Reply][Reply all][Fwd][Later][Archive][⋯]│
│ Drafts     1 │ ▌Arun, Priya ✓acme   09:41│ [files strip]                    │
│ Sent         │  Q4 numbers for the…      │ older messages, one line each    │
│ VIEWS        │  preview line…            │ ── new since you last looked ──  │
│ Newsletters  │ Lena ✓partner  08:15 📎   │ Arun ✓acme.example → Priya, you  │
│ New senders  │ …                         │ [3 pictures not loaded · Load]   │
│ Files        │ YESTERDAY                 │ ┌ body (jailed doc-viewer) ────┐ │
│ SAVED        │ Sam  ✓acme  Later·today   │ └──────────────────────────────┘ │
│ ACCOUNTS ▸   │ IT Helpdesk  not verified │ [link bar: Opens dash.acme… Open]│
│ ✓ up to date │                           │ [Reply to Arun and Priya…      ] │
└──────────────┴──────────────────────────┴──────────────────────────────────┘
```

- **Sidebar (left, 224 pt, collapsible to icons):** what needs the person first: *Inbox*
  (all accounts of this persona), *Later* (with the overdue count in red), *Waiting*,
  *Drafts*, *Sent*. Then *Views* (Newsletters, New senders when the screener is on, Files,
  later the lanes), *Saved searches*, and *Accounts* with their server folders, folded by
  default because most people never need them. At the bottom one quiet sync line (§6.4)
  with *Pause*.
- **List (middle, 400 pt):** the folder name, the Conversations/Messages toggle (§11.7) and
  the filter chips; date group headers; rows of three lines: sender(s) with the verified
  domain and count, time and any Later chip; the subject in full (wrapping to two lines,
  not cut at one); one preview line. Unread is bold, the selected row has the accent bar.
  Hovering a row shows Archive and Later at its right edge; a two-finger swipe does the
  same (right = Archive, left = Later).
- **Reader (right, the rest):** the subject in full and who is in the thread; one toolbar
  with keys shown on the buttons; the thread's files; older messages collapsed to one line
  each; the "new since you last looked" line; the newest message open with its sender line,
  trust notes, pictures bar and body; the link bar appears at the bottom when a link is
  pressed (§7.6); a reply box always at the bottom ("Reply to Arun and Priya…"), which grows
  into the full composer in place, so replying never opens a new window.

### 15.3 Other screens

- **Compose a new message** opens a separate window (so it can sit beside the mail it
  draws on); a reply stays inline and can pop out. To, Cc/Bcc on demand, Subject, the
  editor, attachments as chips, and *Send* (with *Send later* on its arrow). The From line
  shows the identity and persona.
- **First run**: one field, "Your email address", then the sign-in (Arca's field or the
  provider's page), then straight into the inbox while §6.4 fills in. Server settings only
  behind "Set up manually".
- **Later list**: grouped *Overdue / Today / Upcoming / Waiting*, each row with its note and
  `d` / `l` / `x` (§11.4). The daily review opens here.
- **Empty inbox**: says so plainly, with what is due in Later next; no illustrations.
- **Settings** in a sheet inside Mail (accounts, signatures, notifications, quiet hours,
  pictures, the screener); Atrium-wide things (Do Not Disturb, default mail app) stay in
  Curia.

### 15.4 Sizes

All in points (resolution-independence.md). Wide (≥ 1200 pt): three columns. Medium
(800–1200): the sidebar folds to icons. Narrow (< 800): one column at a time, list then
reader, with Back. Reading width in the reader is capped (about 80 characters) and
centred, so wide windows don't make long lines.

### 15.5 Keyboard and accessibility

- Every action has a key, shown on its button; a command palette (Ctrl-K) for the rest;
  the common single-key set (j/k next/previous, e archive, r reply, a reply all, f forward,
  l later, d done, / search, # delete, z undo) on by default with a switch.
- Undo for every list action (archive, delete, move, Later) for 10 s.
- Pergola accessibility tree for every pane; the doc-viewer child's tree joins it through
  Limen (limen.md §9). Focus order follows the columns; screen readers hear the verified
  domain and any warning before the body.

## 16. Pieces and build order

| piece | where |
|---|---|
| mail courier (IMAP/SMTP auth + relay, command filter, submission cap) | `arca/` (courierd, new courier kind) |
| `mail-proto`: IMAP, SMTP, JMAP client state machines (sans-I/O, fuzzed) | new crate `mail/mail-proto` |
| `mail-parse`: MIME, charsets, DKIM/DMARC/ARC, TNEF, iTIP, HTML via `navigator-normalize`, summary schema | `mail/mail-parse` + jail runner |
| `mail-engine`: store, index, ops queue, rules, search, Nuntius client | `mail/mail-engine` |
| `mail-sync` | `mail/mail-sync` |
| `atrium-mail` UI | `atrium-mail/` |
| `doc-viewer` additions (`remote`, `Provide`) | `limen/`, navigator document worker |
| `OpenAttachment` | portcullisd, atrium-open |
| autodiscovery | `mail/mail-engine` |

Build order (each step has a VM gate, `scripts/mail-vm.sh`, against a local Dovecot or
Stalwart in the cloud VM, and later a real account):

1. **M0** `mail-proto` and `mail-parse` on the host: IMAP/SMTP/JMAP codecs, MIME and the
   summary schema; fuzz targets; a corpus of real and hostile messages (the usual MIME
   torture tests, charset traps, header bombs).
   *Built 2026-11-16 (host-tested):* `mail/mail-parse`: own RFC 5322/2045–2047/2231
   parser into a bounded `Summary` (headers, encoded words, tolerant address lists with a
   "display name looks like an address" flag, MIME tree with IMAP part paths and body
   ranges, base64/QP, WHATWG charsets via `encoding_rs`, UTF-7 never decoded, dates,
   list/unsubscribe/receipt/automated flags, previews without quotes and signatures;
   bidi, zero-width and control characters dropped from every shown string; hard limits
   refuse, soft limits cut); 20 tests, fuzz 1.3 M runs clean. `mail/mail-proto`: IMAP
   decoder (literals across any split, typed responses and codes incl. QRESYNC
   `VANISHED`, `THROTTLED`, Gmail `X-GM-*`, `EMAILID`, `PREVIEW`, modified UTF-7 names)
   and typed command encoder (QRESYNC `SELECT`, `UID FETCH`/`STORE`/`MOVE`/`EXPUNGE`,
   `APPEND` with LITERAL+ or synchronising literals, `SEARCH` whose text is always a
   string or literal, flags validated), SMTP reply decoder, EHLO caps and a submission
   state machine (SIZE, 8BITMIME, SMTPUTF8, FUTURERELEASE `HOLDFOR`, partial recipient
   refusal, RSET on failure, dot-stuffing); 12 tests, fuzz IMAP 0.5 M and SMTP 0.7 M
   runs clean. *Rest of M0 built 2026-11-16:* DKIM (rsa-sha256, ed25519-sha256; rsa-sha1
   and `l=` partial bodies never verify), DMARC alignment by the PSL, the provider's
   topmost `Authentication-Results`, verdict Verified/NotVerified/Pending; iTIP invitations;
   TNEF unpacking; HTML through navigator-normalize (`mail-parse::html`: everything that
   acts or fetches stripped, every picture and CSS `url()` an opaque resource id with its
   source, hidden or tiny remote pictures found on the resolved cascade, removed and never
   loadable, fonts never loadable; output renders with zero profile refusals); the fixed
   engine ↔ jail format `mail/mail-schema` (postcard frames ≤ 65 MiB, batches ≤ 64
   messages/32 MiB, `Query`/`Answer` for TXT lookups limited to `_domainkey`/`_dmarc` and
   6 per message, and `check()` the engine runs on every frame: lengths, counts, part
   ranges inside the message, a Verified domain that must be From's); the runner
   `mail-parse-jail` (loads the pinned fonts, `cap_enter`, serves stdin/stdout). Tests:
   lib 8, parse 20, DKIM 4, HTML 6, jail end to end 3; fuzz `html` clean. JMAP codecs
   move to M7.
2. **M1** the mail courier in Arca (auth, relay, filter), against a local IMAP/SMTP server;
   test that `LOGIN` after auth kills the session and is logged.
   *Built 2026-11-17 (host-tested):* Arca learned the mail schemes (`imaps`, `submissions`,
   and `imap`/`submission` that must STARTTLS; never with a partition) in recipients,
   courier labels and courierd requests; arcad `courier_op::LOGIN` (account + secret,
   Password/OAuth items only, only to a mail-scheme courier for exactly that endpoint)
   and `ANOMALY` (logged as `ANOMALY courier:imaps://host:port/… refused-command LOGIN`,
   first token only, never a value). `arca-courier` runs a mail session when its label is
   a mail scheme: client hello `u32 LE 17 | u8 1 | item[16]`; connect, TLS (STARTTLS
   with anything sent in the clear before it refused and pre-TLS capabilities ignored),
   then `LOGIN` from Arca, `AUTHENTICATE PLAIN` (SASL-IR or continuation) / `AUTH PLAIN`,
   greeting `* PREAUTH [CAPABILITY …]` or the post-login EHLO reply without AUTH,
   STARTTLS, SASL-IR, COMPRESS, CHUNKING, BINARYMIME, LOGINDISABLED; EHLO name is an
   address literal. The relay filter (`mail_filter`) refuses `LOGIN`, `AUTHENTICATE`,
   `STARTTLS`, `UNAUTHENTICATE`, `COMPRESS` / `AUTH`, `STARTTLS`, `BDAT`; holds client
   bytes after a synchronising literal until the server's `+` (or its answer, after
   which they are commands again) and after `DATA` until the 354 (pipelined replies
   counted); lines ≤ 64 KiB, literals ≤ 80 MiB, held ≤ 64 KiB. Tests: arcad 3, courier
   8 against scripted TLS IMAP/SMTP servers (LOGIN/STARTTLS/AUTH/BDAT after login
   refused and logged and never reach the server; smuggling through a refused literal or
   refused DATA caught; wrong password, locked Arca, wrong certificate with Arca never
   asked); fuzz `mail_filter` 4 M runs clean (forwarded bytes always a prefix of the
   client's). Not yet: XOAUTH2/OAUTHBEARER (with §5.3), a VM run against Dovecot.
3. **M2** engine + sync: read-only IMAP sync into the store, the index, plain-text reading in
   a minimal Pergola window; jailed parse batches.
   *Built 2026-11-17 (host-tested):* `mail/mail-store`: the index in redb (accounts,
   folders with their sync checkpoints, messages, (folder, UID) locations with flags, a
   newest-first list key, server-id dedupe), message bytes as SHA-256-named blobs written
   to a temporary file and renamed, checked on every read. An `index.redb` that is zero
   from start to end (Mail stopped while redb created it; redb writes the magic last) is
   renamed to `index.redb.unborn-<unix time>`, logged, and created again; any other file
   without the magic, including one whose first page alone is zero, is refused and kept. `mail/mail-sync`: the session
   over the courier's PREAUTH socket, `ENABLE QRESYNC`, folders with SPECIAL-USE roles
   (Gmail: only Inbox, Sent and All Mail walked), every folder opened with `EXAMINE`; the
   staged first sync of §6.4 (the inbox's newest 200 headers, then all headers in pages of
   500 newest first, then whole messages ≤ 2 MiB in the 90-day window), resumable from
   checkpoints after every page; resync by QRESYNC (`VANISHED` and changed flags in
   `SELECT`), else CONDSTORE `CHANGEDSINCE`, else all flags and a UID diff; UIDVALIDITY
   change resets the folder. `mail/mail-engine`: sync's sink, which parses each page in
   parse jails in batches (≤ 64 messages / 32 MiB, every frame checked) and writes each
   batch in one transaction; a headers-only batch makes a signed message's sender check
   *Pending* until its body comes, not a failure; `open` parses a message alone in its own
   jail for reading. `mail/atrium-mail`: the window of §15.2 at M2's size: places (each
   account's folders with counts), the list (sender and time, subject, preview; unread
   bold; the selected row with the accent bar; rows read from the index a page at a time
   as they come into view), and the reader (subject, sender, recipients, date, the plain
   text wrapped to an 80-character column; notes for headers-only and HTML-only
   messages); j/k and the arrows move and open. Tests: store 2, sync 1, window 2+1
   headless (a press on a row, j/k, an empty folder), and end to end against a real
   Dovecot over TLS through the real courier and real parse jails: 305 messages in 5
   folders, stage 1 first, 50 texts in the window, resync after a delete, an arrival
   and a flag change, then a pass that changes nothing. Not yet (DKIM/DMARC lookups came
   in M8, through Nuntius): sync and engine as separate jailed processes over
   Aqueduct with the window reading through the engine, jails started by jaild, fetching a
   text on open and fetching only the text part, IDLE in a loop, the narrow layouts of
   §15.4, a VM run with frescod.
4. **M3** the full UI: three panes, conversations, HTML through `doc-viewer`, remote content
   bar, sender line, link bar through Monstrator, keyboard set. Mail becomes the `mailto`
   app.
   *Built 2026-11-17 (host-tested):* **Conversations** (§11.1, §11.7): threads in the store,
   joined by Message-ID, References and In-Reply-To in any arrival order (merging when a
   late message links two), else by base subject within 14 days for a Re:/Fwd: only; each
   folder lists them under their newest message; Conversations or Messages per folder,
   remembered, messages by default for Sent, Drafts, Trash and Junk. The reader opens the
   newest and the unread, folds the rest to one line, marks where the new ones start, and
   dedupes a message that is in two folders. **Plain text**: quote levels, a conservative
   linkifier (https, http, mailto), the quoted tail and the signature folded, format=flowed
   undone. **Sender line** (§7.5) from the checks, never the message: the verified domain
   with ✓, else the address and "not verified"; a display name that is an address or a
   domain is replaced by the address; "Replies go to …". **HTML** (§7.3): the jail's
   document is kept with the message (opening again parses nothing) and shown in a
   `doc-viewer` slot under the message's header lines, one message at a time; the
   message's own pictures (cid:, data:) go to the child by Limen's new `Provide { id }`
   (limen.md §2.1) with their real sizes read in the jail. **Remote pictures** (§7.4): the
   bar "N pictures not loaded · Load pictures", "Always for this sender" only for a
   verified sender; Mail has no network, the press is fetched by Mail's own Nuntius
   fetcher (`net-fetch`) on a thread, kept with the message, and provided to the open
   viewer; the jail reads a loaded picture's size from its first 64 KiB, so a remote
   background is drawn once loaded. Hidden-picture fixes found on the way: the first rule
   of the normalizer's style block was skipped, and an `<img>` the normalizer drops is now
   never fetched. **Link bar** (§7.6): a press shows "Opens https://dash.**acme.example**/q4"
   with Open (Enter, Mail's press for Monstrator, with its activation token), Copy and
   Escape; Safe Links, URL Defense v2/v3, Google /url and the common social redirectors
   are peeled (Mimecast keeps its target server-side, so the bar says so); `utm_*` and
   click ids are removed from what opens; the jail lists each link's visible text so a
   text naming another site is shown beside the destination. **Keyboard set**: j/k, the
   arrows, Home/End, e archive, # delete, z undo, Enter and Escape on the link bar;
   opening reads. List actions apply to the index at once and become ops sync carries to
   the server after the 10 s undo window (UID STORE, UID MOVE, or COPY and a UIDPLUS
   expunge of that UID only); a refused op puts the index back; a leaving message stays
   known to sync so it isn't fetched again. **`mailto`**: Mail's `atrium.toml` declares
   `[[links]] schemes = ["mailto"]`, `net-fetch` and no network of its own. Tests: store
   5, parse jail and HTML, engine pictures with a fake Nuntius, the Dovecot end-to-end
   test (now with read, archive, delete and undo reaching the server), window 5 headless
   (conversations, HTML framing and the pictures bar, the link bar opening through a fake
   Monstrator, archive/delete/undo), links 4. Not yet: r/a/f (compose is M4), l/d and /
   (Later, Done and search are M6), the Ctrl-K palette, the narrow layouts of §15.4,
   persona-specific link scanning (§7.6), first-contact and look-alike notes (§7.5), and a
   VM run with frescod (frescod doesn't build on the Linux host).
5. **M4** compose and send: rich text, drafts, undo send, send later, identities, `mailto:`.
   **Built 2026-11-17 on the host** (`7db04ce1`, `7914ac9b`, `8f000be4`, `4ef936c4`,
   `641c2e88`, `478acadc`, `af5c213a`). **Writer** (`mail-compose`): RFC 5322 messages from a
   draft: folded headers, RFC 2047 words for names and subjects, IDNA domains, plain text as
   quoted-printable, an HTML alternative, attachments, a Message-ID from 16 random bytes, the
   date in UTC, no `User-Agent`, no Bcc header; every typed header field cleaned of line
   breaks and control characters. Replies (Reply-To first, "Re:" once, never to oneself, a
   reply to one's own sent message to its recipients), forwards, quotes, threading headers.
   `mailto:` links (RFC 6068): only to/cc/bcc/subject/body/in-reply-to, notes for what was
   dropped, a hidden copy, hidden characters (removed) and a long body. The Drafts copy
   (`write_draft`) keeps Bcc and leaves out half-typed addresses. **Sending** (§9.3):
   `mail-sync::submit` sends over a courier submission session (the courier's greeting is
   the post-login EHLO reply), pipelined, with a FUTURERELEASE hold when the server offers
   one; the engine's outbox holds the written message and its draft, waits out the undo
   window (10 s, 5–30), is claimed so Undo can't reach it after, retries transient failures
   (1, 2, 4 … minutes, at most an hour), stops for the person on a permanent failure or
   when Mail stopped mid-send (it may have gone: never sent twice), holds Send later itself
   when the server can't, and asks about scheduled sends that came due while the machine
   was off. After sending, a copy goes to Sent (`\Seen`) unless the provider files it.
   **Drafts**: saved by the window every 3 s, copied to the server's Drafts (`\Draft`)
   after 30 s at rest, each copy replacing the last (the old one deleted once sync has seen
   it); sending or discarding removes every copy. **Identities** (§9.2): per account From
   addresses with signatures; a reply comes from the address it was sent to (E12);
   changing From swaps the signature. **Compose window**: a Pergola window per message
   (From, To, Cc, Bcc, Subject, the text), Send only with a press's activation token
   (Ctrl+Enter counts), Send later (in an hour, tomorrow 08:00, Monday 08:00; local time,
   see M8), Discard, the forgotten-attachment question once; the main window
   has Write (c), Reply (r), Reply all (a), Forward (f) and a "Sending… Undo" toast whose
   Undo opens the message again; `mailto:` links arrive on the document channel; drafts
   whose windows were open reopen at start. **Rich text**: `RichTextEditor` (one page as
   wide as the window, growing with the text) kept to a mail profile (paragraphs,
   headings, B/I/U/strike, web and mail links, lists, quotes), sent as
   `multipart/alternative` with a plain part from the same paragraphs; drafts keep Mail's
   HTML and reopen as rich text; a Plain text switch. **Quoted originals** (`4d27ed1d`):
   a reply or forward of an HTML message shows the original under the text in a jailed
   doc-viewer slot, as the reader does (the Navigator's `DocumentView`), with Remove; it is
   sent in a cited blockquote with its formatting, kept to a safe set of elements (no
   pictures, styles, forms or attributes but web and mail links), and as "> " lines in the
   plain part; switching to plain text folds the quote into the text. Tests: compose 6 + 4 round trips
   through Mail's own parser, sync submit (scripted server), store outbox and drafts, engine
   compose starts, the Dovecot end-to-end test now with Dovecot's submission service
   through the real courier to a test relay (every recipient, no Bcc header, filed in Sent,
   drafts copied and replaced, Send later held locally), window compose 2 headless.
   **Not yet**: the app runs no sync or send loop of its own (no account setup §5.1 yet,
   so deliver/copy_drafts are called by tests), so the press's token isn't spent by a
   trusted spender (§9.4 needs the separate engine process) and the courier's hourly cap
   isn't reached; attachments in compose (M5 picker), address completion (§14.2; built later, see M8), per
   recipient plain text, inline images and tables in the profile, a link button, time
   zones, and a VM run with frescod.
6. **M5** attachments: quick look, `OpenAttachment`, Save via picker, attachment search
   text. **Built 2026-11-18 on the host.** The parse jail lists a message's attachments
   (a `winmail.dat` replaced by its files, pictures no HTML shows, forwarded messages) with
   their first 4 KiB, and a new `Attachment` op decodes one alone, with its text when it is
   text; the engine keeps the list with the converted document, keeps names and text per
   message for M6's search, and gives a saved copy's origin. The reader shows a row per
   attachment: type icon, name, kind and size from the bytes (atrium-types), a name that
   lies or a program said in warning colour with no Open; Quick look draws text itself and
   embeds `doc-viewer` (HTML, pictures), `pdf-viewer` and `media-player` in a slot under
   the list; nothing is ever written to a temporary file: viewers and apps get a sealed,
   read-only memfd. **`OpenAttachment`** (portcullisd): only for an app whose installed
   manifest holds the new `open-attachments` capability (Mail's does); the descriptor must
   be a regular file sealed against write, grow and shrink; portcullisd decides the type
   from its bytes and name, refuses programs, shortcuts and names that lie, narrows it
   read-only, spends the press last and hands it to the person's default app (or the
   first that opens the type). **Save**: Limen's picker gained a Save target
   (`Kind::Save`, a name and an origin); Scrinium makes a new file in the picked folder
   (never over another: "q4 (2).csv"; never through a link; 0644), writes
   `atrium.origin`, and hands it over for writing; Mail writes the bytes. **Compose**:
   Attach… opens the picker over the window (several files), each file's type from its
   bytes, a row each with Remove, a warning over 20 MB; a forward carries the original's
   files. Tests: jail listing and decoding, engine list/decode/index/origin, picker save
   filter, Scrinium save target and `create_new`, window strip and quick look, compose
   attach and forward. **Not yet**: Open with… (another app than the default), office
   files in quick look (Officina converters), encrypted ZIP/PDF passwords via Arca, "all
   files in a thread / from a person" and the Files view (built 2026-11-19), the picker over home
   places (homes.md W4: today it shows sticks and shares), attachment text from PDFs and
   office files, and a VM run with limend, Scrinium and portcullisd.
7. **M6** search, smart folders, unsubscribe, newsletter lane, screener, snooze, follow-up,
   notifications. **Built 2026-11-18 on the host.** **Search** (§11.2): our own inverted
   index in the store's redb (no tantivy), over from, to, subject, text, file names and
   attachment text, each term with the fields it is in; operators `from:` `to:`
   `subject:` `filename:` `has:attachment` `is:unread` `is:flagged` `in:` `before:`
   `after:` `larger:` `smaller:`; the last word matches word starts while typing. In the
   window `/` (or the sidebar's search box) takes the keys, results from every folder come
   as you type, Enter or Down go to them, Escape clears then closes; a result is read and
   archived where it was found; *Save* keeps it as a place under *Saved searches*.
   **Lists** (§11.3): the best unsubscribe from `List-Unsubscribe` (RFC 8058 one press,
   else `mailto:`, else web); one press is a POST through a Nuntius fetcher of its own;
   `mailto:` opens a filled message to send; web goes to the link bar. Then "Block future
   mail from this list": later ones go to Trash on arrival. **Arrival rules** in the
   engine run on mail new to the index: addresses written to (from Sent), list mail into
   the newsletter lane, blocked lists, the screener, Later. **Newsletters** view: list
   mail from senders not written to, every folder. **Screener**: when on, someone new
   (not written to, accepted, or heard from before it was on) is held under *New
   senders*, local only; *Accept* releases their mail and lets later mail through,
   *Refuse* keeps it under *Screened out*; off releases everything. **Later** (§11.4): `l`
   opens a sheet (Reply, Read, Do, Waiting; this evening, tomorrow morning, this weekend,
   next week, someday, keys 1–5); the conversation leaves the inbox (held locally),
   `\Flagged` goes to the server, and it comes back at its time; a reply sent closes a
   *Reply* item, an answer closes a *Waiting* one, mail to the person from a person
   brings it back at once and list mail waits with it; setting it again counts as pushed
   back (shown from 3); `d` is Done; the *Later* view lists items soonest first and
   overdue ones colour the sidebar count. **Follow-up**: *Remind me* in compose (3 or 7
   days) makes a *Waiting* item when the sent copy reaches Sent. **Notifications**
   (§12, §12.1) through Praeco's v0 post: fresh mail (10 min) from a person or in a
   conversation the person wrote in, one by one; lists and automated mail counted only;
   more than 2 in 30 s grouped; older mail after a gap one silent summary replacing the
   last; nothing for a first sync; withdrawn when read elsewhere; the Later review once a
   day after 09:00 ("1 due today, 2 overdue"). Store schema 6. Tests: index and query
   language, saved searches, list rules and screener, Later rules and follow-up,
   notification rules, and window tests for search, unsubscribe/block/screener and Later.
   **Not yet**: a settings page (screener switch, review time, quiet hours, sounds,
   VIPs), times in the person's time zone (built later, see M8), Later notes typed in the sheet,
   the weekly look and the 7/30-day overdue rules, `$Snoozed` and a server *Snoozed*
   folder, (quick filters and grouping, §11.7, built later, see M8), server-side search outside the offline
   window, Praeco's longer posts and event times (tabula.md §5.3–5.4, so freshness uses
   the message's date), notification actions, and a VM run.
8. **M7** S/MIME with Sigillum tokens and Arca certificates; JMAP; OAuth (Microsoft first).
   **S/MIME built on the host (2026-11-17)**: new crate `mail/mail-smime` (RustCrypto
   `cms`/`x509-cert`/`der` and ring; no OpenSSL; holds no private key): a detached
   signature checked with its chain to the roots given (RSA PKCS#1/PSS 2048–8192, ECDSA
   P-256/P-384, SHA-2 only; SHA-1 refused; issuers must be CAs; validity at the signing
   time when that is not in the future; extended key usage must allow email; From must be
   one of the certificate's addresses), detached signing around an outside signer (ECDSA
   `r||s` made DER; the signature is checked before it is sent), `EnvelopedData` with
   AES-256-CBC and RSA PKCS#1 v1.5 key transport (EC recipients refused by name), reading
   AES-128/256-CBC, and BER from streaming senders. Checked against OpenSSL both ways
   (its streamed signature and envelope verify and decrypt here; ours verify and decrypt
   with `openssl cms`). The parse jail checks `multipart/signed` against the roots the
   engine sends (the system's `/etc/ssl/cert.pem`, same as Nuntius; bare-LF copies are
   checked as CRLF) and reports signer, issuers and state; the engine holds a jail's claim
   to From and to the certificate's hash (mail-schema). The reader shows "Signed by Grace
   Hopper <grace@…> · certificate from …", or why not, and the signature part is never
   listed as a file. Valid signers' certificates are kept per address (store schema 7,
   4 per address) and used to encrypt. Compose has **Encrypt** (on only when every
   recipient's certificate is known; the person's own certificate is added so the Sent
   copy stays readable) and **Sign** (when sigillumd is there): Sigillum gained
   `CertPurpose::MailSign { from }` (sigillum.md §10.2; only apps in
   `SIGILLUM_MAIL_SIGNERS`), the certificate is picked and the token signs the digest of
   the CMS signed attributes on Sigillum's sheets. Decrypting: the jail says which of the
   person's certificates the message is for and hands out the wrapped key; whatever holds
   the key unwraps it; the jail decrypts and parses the inside. The content key is kept in
   memory for the session only, and nothing of an encrypted message's inside is stored or
   indexed (stricter than the setting above, until persona volumes are encrypted). Tests:
   mail-smime 5, jail 4 more (signed, claims, encrypted), engine 3, window 2, compose 2,
   sigillumd 1. **Not yet**: unwrapping with the token (Sigillum needs a decrypt op and the
   PKCS#11 host's allow-list a decrypt mechanism) or with an Arca-held key (`arca_decrypt`,
   `arca_sign`), so the reader says it can't decrypt yet; the person's added CAs (built 2026-11-19, below); opaque
   signed-data (`smime-type=signed-data`) and AuthEnvelopedData (AES-GCM); revocation
   (OCSP/CRL); a certificates page (seen certificates, forgetting one; built 2026-11-19, below); Bcc recipients
   show in the envelope's recipient list (as in other clients).
   **Arca key transport:** The parse worker recognizes the RSA-OAEP
   S/MIME profile with SHA-256, MGF1-SHA-256, an empty label, and
   AES-128-CBC or AES-256-CBC. It checks the content fields and identifies
   recipients among the account’s known certificates. Mail derives the
   canonical RSA public-key fingerprint from the selected certificate and
   asks [Arca §9.2](arca.md#92-mail-smime-content-key-unwrap) to unwrap the
   bounded key using the caller’s launch persona. Mail checks that the
   returned key length matches the cipher before opening the content in the
   parse worker. The trusted Arca operator can provision a paired DER
   certificate and key. Mail obtains only the persona’s public certificates
   and selects those that match the receiving account’s identities. This
   lets Mail recognize the certificate before any signed message has been
   indexed. Mail Settings opens Arca’s trusted **Add S/MIME identity**
   sheet. It selects a DER leaf certificate and a separate unencrypted
   RSA PKCS#8 key using Scrinium in the verified launch persona. Mail
   receives a public outcome, and the newly registered public certificate
   is eligible for the receiving account when its address matches. The
   Arca reader's legacy RSA compatibility decision is in §10.1.
   **JMAP built on the host (2026-11-18)**: `mail-proto::jmap` (session resource,
   request builders, bounded readers of every answer, RFC 3339 dates) and
   `mail-sync::jmap::Client` over the caller's HTTP (the HTTP courier, which adds the
   `Authorization`, so sync holds no credential). It fills the same `Sink` as IMAP:
   each mailbox is a folder named by its path, a message gets a local UID in each
   mailbox it is in, and the JMAP id is its server id, so one message in two mailboxes
   is one message. First sync is headers first (§6.4): each mailbox's newest messages
   (up to 5,000, pages of 256) listed from the `headers` property with no download,
   then a text pass downloads whole messages under 2 MiB for the text window, inbox and
   Sent first, 200 a pass. Resync is `Email/changes` (moves, flags, new, destroyed);
   `cannotCalculateChanges` reruns the bounded header scan. First sync and refresh
   validate the account on the mailbox inventory, initial Email state, and each
   chained query and read. Each query page accounts for every returned ID and
   advances by query IDs, including any reported missing by the read. Validated
   pages can add headers immediately. A failed refresh preserves the previous
   Email state and mailbox locations. Mail removes superseded locations only
   after all pages validate. The text window and post-snooze readback also
   validate the account and exact requested ID coverage before any download
   or local write from that reply. A requested ID reported in `notFound`
   is skipped. A rejected post-snooze read leaves the server-side move in
   place so the next incremental sync can reconcile it. The person's
   changes go as one `Email/set` (several changes to one message are one patch); delete
   from the last mailbox destroys. Mail checks the acknowledgment's account and
   requires exactly one result for every requested update and destruction. An
   invalid reply keeps queued changes pending and prevents snooze readback.
   A complete mixed reply settles queued actions by operation outcome and reads
   back only acknowledged snooze updates. Send: upload, `Email/import` into Sent (seen),
   `EmailSubmission/set` as the matching identity, with `HOLDUNTIL` when the server's
   `maxDelayedSend` covers a send-later time, else the engine holds it
   (`Engine::deliver_jmap`). Mail verifies the account and import creation ID,
   then saves the server Email ID, JMAP account and endpoint, identity, envelope,
   and expected release window in the outbox before dispatching submission.
   The submission acknowledgment must match the account and creation ID.
   A returned Email ID must match the saved import. Explicit refusals stop
   the send. Failures known to occur before the mutating import can retry
   under the normal policy. A lost or invalid mutating reply, a lost worker
   reply, or a restart during an in-flight send leaves the outbox item held.

   On sync, Mail checks up to 16 held sends with saved evidence per account
   using only `EmailSubmission/query` and `EmailSubmission/get`. It rotates
   through held rows between passes. A unique record must match the saved
   account and endpoint, Email ID, identity, envelope (including Bcc), and
   expected release window. Pending and final records acknowledge server
   acceptance and clear the outbox item. Canceled records stop it with a
   cancellation reason. Per-recipient delivery uses separate optional
   status. Missing, pruned, ambiguous or mismatched records, and older rows
   without a verified Email ID, stay held. Reconciliation never uploads,
   imports or resubmits.

   The sidebar’s **Send status** view shows JMAP send subjects with
   **Awaiting confirmation**, **Canceled by server**, or **Accepted for sending**.
   A held row says the message may already have been sent and has no Retry
   action. The view refreshes when sync changes an outcome. Acceptance covers
   a successful submission acknowledgment or a matching pending or final
   submission record. Recipient delivery remains a separate status. Mail
   keeps the subjects of the 24 most recently confirmed sends across app
   restarts. A held send joins the top of the history when Mail confirms
   acceptance, even if it was queued earlier. Removing an account clears
   its acceptance history. An acknowledgment received after removal
   cannot recreate a history entry or record the outgoing recipients.
   The existing acceptance and cancellation records carry over on upgrade.

   The store keeps the Email state per account. Test: the
   engine with real jails against an in-process JMAP server (first sync, one message in
   two mailboxes, a large one by headers only, archive + read made on the server, changes
   from elsewhere, a too-old state, send with Bcc only in the envelope, refused sender).
   **OAuth built on the host (2026-11-18)**: `arca-courier::oauth` with Microsoft
   (authorization code + PKCE S256, `response_mode=query`, redirect to Microsoft's
   `nativeclient` page for the sign-in sheet to catch, state checked, the provider's
   error code only). An OAuth item's value is a grant record (provider, client id,
   refresh token). The mail courier, after TLS to the mail server, gets it with `LOGIN`
   (which now says password or OAuth), refreshes at the provider's fixed token endpoint
   through the fetch rules, gives a rotated refresh token back to Arca (new arcad
   `REFRESHED` op: only an OAuth item of that courier's endpoint, and only the token may
   change, not the provider or client id), and logs in with `XOAUTH2` (IMAP with or
   without SASL-IR, SMTP `AUTH XOAUTH2`; a failure's JSON challenge answered empty). A
   refresh token the provider refuses (`invalid_grant`) ends the session with "Sign in
   again" before any login. Tests: courier OAuth end to end over TLS (token endpoint,
   IMAP, SMTP STARTTLS, rotation, refused grant, unknown provider), arcad 1, unit 3.
   **Not yet** for JMAP and OAuth: the sign-in sheet in Navigator that opens the URL and
   catches the redirect, and storing the first grant (an arcad op for the sign-in, with
   the PKCE verifier kept in Arca); Atrium's Microsoft app registration (client id);
   pf rules letting a mail courier reach its provider's token host; account setup in
   the app; JMAP push (EventSource), `Mailbox/changes`, fetch on open for large JMAP
   messages, removing messages destroyed while a state was too old; JMAP over the HTTP
   courier for real (only the in-process server so far); OAUTHBEARER; Google (§17 D4).
   **Day-to-day use built on the host (2026-11-18)**, before M8. *Account setup*
   (`mail-sync::setup`): settings from the address, in order a known provider (Google,
   Microsoft, iCloud, Fastmail, Yahoo), JMAP's well-known session (checked as a JMAP
   session), autoconfig (`autoconfig.<domain>`, then the domain's `.well-known`), SRV,
   the MX's provider (shown as "handled by …", which needs a press), else a guess
   (`imap.`/`smtp.`, said to be one); lookups through Mail's own Nuntius fetcher. The
   password is typed into Arca's own field (Limen `credential` role in the settings
   window) and a new arcad app op `KEEP_FOR` redeems that field's handle into Password
   items for the account's servers (IMAP and SMTP, or the JMAP host) in Mail's persona,
   available after first unlock; Mail gets only the item ids, kept with the account's
   settings in the store (`account_config`). *Sync and send loop*: `Engine::pass` runs
   one pass for an account (IMAP: sync, drafts to the server after 30 s, due sends,
   copies to Sent unless the provider files them itself; JMAP: sync and sends over the
   HTTP courier with the item as a bearer) and keeps how it went (up to date, sign in
   again, failed and why). The app runs passes on a thread of its own with its own
   engine over the same store, at the next due send or every 5 minutes, and at once
   after a send, `g`, or a new account. *Settings window* (`,`, the sidebar, and by
   itself when there is no account): accounts with their state, add, remove (second
   press; local mail goes), screener per account; notifications on/off, quiet hours
   (local time; what came in is summed up afterwards), VIPs (notify through quiet hours
   if chosen, and always count as a person). Tests: a configured account syncs and sends
   in one pass against Dovecot through the couriers; arcad keeps a typed password for
   IMAP and SMTP without the app seeing it; settings window without a display; quiet
   hours, notifications off and VIPs in the notifier. **Not yet**: DNS SRV/MX from the
   app (Nuntius is HTTP only, so those steps find nothing), removing an account's Arca
   items with it (built later: arcad `DELETE_FOR`, see M8), the OAuth sign-in sheet (Microsoft accounts are found but can't be
   added; SRV and MX came later with Nuntius lookups), JMAP needing an API token as its password (bearer only; an API host other
   than the session's is refused; uploads up to 1 MiB), IMAP IDLE (built later, see M8).
9. **M8** later items: OpenPGP, lanes, cards, private addresses, big-file links, local
   assistance.
   **Built on the host (2026-11-18)**: lanes, cards, private addresses and OpenPGP.
   *Lanes* (E10, `19720979`): People, Updates and Newsletters as views, sorted by the
   person's own rules first (`from:@github.com updates`, `list:… newsletters`,
   `subject:…`; up to 500, readable in Settings), then VIPs, people they wrote to,
   lists, automated mail and machine-looking senders; the last message of a
   conversation says which lane and why, with "Always …" to make a rule. *Cards*
   (§14.3, `7c4acfbe`): the jail reads schema.org JSON-LD for orders, deliveries,
   flights, trains, buses, hotels, tables, events and rental cars into a bounded card
   (no URLs kept; 16 fields of 200 characters), shown above the text only when the
   sender is verified (so in practice once DKIM lookups are wired). *Private
   addresses* (§13.3, E12, `ba95fba5`): with a catch-all domain of the person's own,
   Settings makes `site-k3qx@domain` per site (copied for pasting), remembers addresses
   first seen in new mail with their sender, replies come from the address written
   to, the reader says which address it came to and warns when it came from someone
   else, and one turned off sends its mail to Trash. *OpenPGP* (§10.2, `f6bb3e47`):
   new crate `mail/mail-pgp` over rpgp (MIT/Apache; all 153 dependencies' licences
   checked). The jail takes one `Autocrypt:` header per message, only for a key whose
   address is From, and sends it in its own frame; the engine keeps 3 keys per address
   (a key for the person's own address only from their Sent folder). The jail checks a
   PGP/MIME signature at opening with the sender's keys (bare-LF copies as CRLF); a
   message read before its key arrived is parsed again once it is there. The reader
   says "Signed with OpenPGP by … · key 89AB CDEF …", or no key, wrong address, or not
   good. Encrypt uses S/MIME when everyone has a certificate, else PGP/MIME (RFC 3156,
   SEIPD AES-256) when everyone has a key, with the person's own key for the Sent copy
   (learned from their sent mail, or pasted in Settings). Tests: jail 2, engine 2,
   mail-pgp 1, schema 1, window and settings. **Not yet**: reading PGP/MIME encrypted
   mail and signing with OpenPGP (the private key belongs in Arca, which has no OpenPGP
   ops; the reader says so), inline PGP, Autocrypt's prefer-encrypt and receiving gossip, key
   expiry and revocation and a keys page (built 2026-11-19, below); cards need DKIM lookups to show;
   lane counts (built 2026-11-19, below) and notifications per lane. *Big-file links* need a share-link service
   (Loculus or Crypta) and *local assistance* a local model service, neither of which
   exists yet.
   **DKIM and DMARC lookups built on the host (2026-11-18)** (Shankar: "DNS lookups through
   Nuntius"): Nuntius gained a `Lookup` request for TXT, SRV and MX (nuntius.md §3.6;
   `nuntiusd` asks the system resolver over sockets connected before its sandbox). The
   engine answers the jail's `Query` through it (`mail_engine::dns`): the DKIM record with
   a key, or the `v=DMARC1` record; a name with none is answered empty, so the sender is
   *not verified* rather than pending forever; a failed lookup leaves it *pending*, and a
   pending message is checked again when opened (the new verdict is kept). The
   per-persona index reuses fresh answers even after restart. Mail fetched
   headers-only asks nothing. Both the sync thread and the window have a fetcher
   for this, opened when first needed. Account setup now gets SRV and MX through the same
   request. Tests: engine 1 (verified with one lookup for two messages, no key published,
   a resolver that doesn't answer then a recheck on opening), fetcher 3, wire 1.
   **Tessera verification (2026-11-20)** used the Work persona, jailed Nuntius,
   and the parser worker against local-unbound with synthetic records. The gate
   verified a split Ed25519 TXT key and relaxed alignment, rejected a tampered
   body, an absent key and a strict alignment mismatch, and confirmed cache
   reuse. The private guest firewall blocked direct jail-to-host DNS. The gate
   used a temporary UDP/53 redirect scoped to the fixture fetcher and resolver.
   A follow-up run passed all six cases with the stock PF and NAT rules and an
   upstream resolver on a separate LAN. With the commissioned local-unbound
   setup, the copied 127.0.0.1 resolver address refers to the fetcher’s own
   VNET loopback and TXT lookup failed. Portcullis now passes a restricted
   host UDP socket to ordinary non-VPN fetchers for record lookups
   (nuntius.md §3.6). The six-case gate passed against local-unbound on
   127.0.0.1 with the stock firewall and NAT rules and no redirect.
   Provider-header validation and worker tests are in place. The account
   path still needs a verified delivery boundary and an explicitly trusted
   authentication service ID before it can enable provider results.
   **Push by IMAP IDLE built on the host (2026-11-18)**: each IMAP account that signs in
   gets a watcher on a courier connection of its own (`mail_engine::accounts::watch_inbox`),
   waiting in `IDLE` on the inbox and renewing it every 25 minutes (RFC 2177's 29, the
   courier's 31-minute limit). A change the server reports wakes the sync thread for that
   account alone; several wakes at once are one pass. A server without `IDLE` is polled
   every 5 minutes as before; a failed connection is retried after 1, 2, 4, 8 then 15
   minutes; a watch is restarted when the account's servers or sign-in change, and
   stopped when the account is removed or needs signing in again. With push for every
   account, a full pass (sends, drafts, other folders) runs every 30 minutes instead of 5.
   Tests: Dovecot 2 (a new message is reported within seconds; shutting the connection
   ends the watch), app 2 (a watcher wakes its account and stops; a server without IDLE
   is polled). The window's "Get mail" still runs a pass at once. Microsoft sign-in waits
   for Navigator's sign-in sheet (Shankar, 2026-11-18).
   **JMAP push built on the host (2026-11-18)**: the HTTP courier passes an event
   stream on one event at a time, secrets masked (arca.md §5.5). A JMAP account's
   watcher listens on the session's `eventSourceUrl` for `Email`, `Mailbox` and
   `EmailDelivery` with a ping a minute; when the account's states move it wakes a pass
   for that account (once on connecting too, since the first states may be news). A
   stream the server ends is opened again, unless it ended within 30 seconds, which
   backs off like a failure; a session without an event source is polled. Tests:
   courier 1 (events split across chunks, the token masked inside one), engine 1 (state
   changes only, other accounts ignored, no event source, a stream ended), app 1. **Not
   yet**: IDLE on folders other than the inbox, mains/battery intervals, a VM run of
   either push against real servers.
   **Removing an account removes its sign-in (2026-11-18)**: arcad has a new app op,
   `DELETE_FOR` (`endpoint | id`), for the app's own items bound to a server (Arca's
   plain `DELETE` reaches only items whose recipient is the app). When an account is
   removed, Mail asks Arca to delete each of its items, IMAP's and SMTP's (or JMAP's),
   off the window's thread, and says whether the password went too; if Arca is locked or
   not running, the account and its mail are still removed and the note says to remove
   the password in Arca. Tests: arcad 1 (own endpoint only, not another app's, plain
   DELETE refused), app 2.
   **IMAP sync in its own process (2026-11-18)**: `mail-sync-worker` is Mail's `sync`
   worker (`[[workers]]`, `lifetime = "session"`, app-composition.md §4): a jail of its
   own as a uid of its own with no capability, one per IMAP session. It runs the
   session and parses every byte the server sends. The engine keeps the courier and
   relays its bytes to the worker over the worker's standard input and output, and the
   worker asks the engine for what sync needs from the store, call by call
   (`mail_sync::remote`: framed postcard, 64 MiB at most; a quiet server's wait is the
   engine's, passed on so an `IDLE` renews). Sync, the draft copies, the Sent copy and
   the IDLE watch all go through it. Off Atrium, Mail runs `mail-sync-worker` beside
   itself as a plain child, and with neither, the session runs in Mail's process as
   before. Tests: the wire 3 (the same store calls as in-process, APPEND, IDLE with news
   and with a passed wait, a dead worker is an error), Dovecot 1 (two passes with sync
   in the worker; the whole Dovecot suite passes that way too). **Not yet**: one uid per
   account (workers have one uid per app worker, not per account); the engine is not yet a process of its own apart from
   the window. *Sending* went the same way the same day: each message goes out over a
   submission courier whose replies the worker reads (`Call::Submit`, one message per
   worker, which then ends); a refusal comes back as the same error as before. Tests:
   the wire 1 (sent, and a refused sender), and the Dovecot sends through the worker. *JMAP* followed: the worker runs the JMAP client and reads every JSON answer,
   and asks Mail for each HTTP exchange (`SinkCall::Get`/`Post`), which Mail makes
   through Arca's courier as before, so the worker still has no network and no token.
   Sync and sending go through it, and so does the EventSource watch: Mail opens the
   stream through the courier and hands each event to the worker
   (`SinkCall::Events`, `SinkAnswer::Event`), which parses it and says whether it was
   news (`SinkCall::Pushed`); Mail answers whether to keep watching. So Mail's own
   process reads no mail server's replies at all. Tests: the wire 2 (the same session,
   errors and HTTP exchanges as in-process; the same verdicts on a scripted stream,
   stopped and ended), and the engine's JMAP suite, push included, passes through the
   worker.

   **Address book and recipient completion (2026-11-18, §14.2)**: the store keeps the
   persona's address book (`mail_store::people`): each address the person wrote to, the
   name it was last written with, how many messages and when last. A message counts once
   by its Message-ID, so sending it and later seeing its copy in Sent doesn't count
   twice. It fills when a send is handed over (names from the draft), from new mail in
   Sent folders as sync stores it, and once at start from the Sent mail already synced
   when the book is empty (a store from before). Completion matches the start of the
   address, its domain, a part of its local name, or a word of the name, and ranks by
   messages halved for each month of quiet. In compose, the To, Cc and Bcc fields show up
   to five people under the field with the caret, for the address being typed at its
   end. The arrows pick, Enter or Tab or a click takes one (a comma follows for the
   next), and Escape puts them away for what was typed. Tests: store 1 (counting, names,
   matching, ranking, forgetting), the engine's JMAP send (in the book once, Bcc too), and
   the compose window 1 (typing, arrows, Enter, Tab, Escape, no suggestions without the
   caret). **Not yet**: imported vCards and CardDAV (§17 D8), and a page to see and
   forget people (built later, see the People section below).

   **Platform SDK (2026-11-18)**: the manifest names the roles Mail embeds
   (`embeds = ["picker", "doc-viewer", "pdf-viewer", "media-player", "credential"]`), so it
   no longer keeps every role as an unlisted first-party app. `cargo atrium check` lists
   nine parsers linked into the core; none of them runs on received bytes. They arrive with
   the compose editor (pergola-richtext, officina-text). html5ever and pulldown-cmark come
   in through navigator-render and navigator-dom, which the editor uses only for the font
   set and image limits; Mail never asks them for HTML or Markdown. Its own drafts' HTML is
   read back by `rich::from_html`, and a received HTML body is only ever text-scanned
   after the parse jail has normalized it. usvg and roxmltree come with navigator-image,
   which decodes only pictures in a document, and Mail's mail profile has none. Paste is
   plain text. allsorts, rustybuzz and ttf-parser read the system's pinned fonts, never a
   message's. flate2 and brotli serve those fonts' WOFF tables, and flate2 also serves
   OpenPGP encryption of outgoing mail. Signatures are checked in the parse jail, and
   decrypting isn't built. One thing to watch: `give_pgp_key`, a key the person pastes,
   would parse in the core once the UI calls it. It belongs in the parse worker when that
   comes. Mail was then installed from its signed bundle on the arm64
   VM (2026-11-18): `cargo atrium bundle` (37 MB: atrium-mail, mail-parse-jail,
   mail-sync-worker), `opifex side-load` (trusted publisher). On kernel.atrium with the
   filter in deny mode, Mail started from the bundle, and parse and sync spawned as uids
   of their own in jails with no addresses and only unix sockets. Start time was the
   same before and after. Not yet: an amd64 bundle (no amd64 sysroot on the Mac), and
   `vm-workers-check.sh` as written (amd64 cloud VM).

   **Local time (2026-11-18)**: Mail's times follow the time zone the system gives the app
   (`mail_engine::clock`: localtime(3), so `TZ`, else `/etc/localtime`; with neither,
   UTC as before). That covers the list's and reader's dates, Send later's "tomorrow at
   08:00" and "Monday at 08:00", Later's evening, morning, weekend and next-week times,
   the daily review's day and hour, quiet hours, and the days of `before:` and `after:`.
   A wall-clock time becomes a moment with the offset of that moment, so a
   daylight-saving change in between is right. Tests: the date and choice functions on
   wall-clock times, and a test that what is chosen is what is shown; both suites pass
   under UTC, Asia/Kolkata and America/New_York. On Atrium, app and worker jails get
   the machine's zone file as `/etc/localtime` (portcullis-jail, 9e07795); a changed zone
   reaches Mail on its next launch.

   **Quick filters (2026-11-18, §11.7)**: chips under the list's heading, combinable,
   wrapping to the list's width: *Unread*, *Flagged*, *To me* (the person in To, not
   list mail), *From people* (not lists or automated senders, or a VIP), *VIPs*, *Has
   attachment* (any message of a conversation), *Needs reply* (the conversation's last
   message is to the person, not from them, not automated and not answered), *Snoozed
   back* (Later items come back). They run on the local index (`mail_engine::quick`), in
   Conversations or Messages, looking through at most 5,000 rows; the count follows, and
   "Nothing matches these filters" says why a list is empty. Tests: the window 1 (each
   chip, two combined, none matching, and a reply in Sent ending *Needs reply*). **Grouping** (the same day): a control after the chips
   moves through no grouping, *By date* (Today, Yesterday, This week, Earlier this month,
   then by month, in local time) and *By sender* (one section per first sender, the
   newest sender first). Headers are lines of the list: a press folds one, a folded one
   keeps its row and unread count, and j/k pass over headers. Grouping runs after the
   filters. Tests: the window 1 (date sections, folding, j over a header, by sender, with
   a filter). Later the same day: **the grouping is kept per folder** (with Conversations
   or Messages, in the same store entry) and comes back after a restart; **by lane**
   (People, then Updates, then Newsletters) is offered in inboxes; and **Save as
   folder**, shown while filters are on, keeps them as a saved search named "Inbox ·
   Unread, To me" with the query `in:"INBOX" is:unread is:to-me`, then shows it. Search
   learned the filters that had no operator: `is:to-me`, `is:from-people`, `is:vip`,
   `is:needs-reply`, `is:back`. Tests: window (by lane, kept per folder and after a
   restart, Save as folder), engine 1 (the filters as operators and back). **Not yet**:
   grouping by account (no list spans accounts yet; it comes with a unified inbox), and
   the chips in a search's results.

   **Server-side search built on the host (2026-11-18, §11.2, §6.4).** A search's results
   have *Search server*: its words go to the sync thread, which asks each account's
   server, IMAP with `UID SEARCH TEXT …` in every folder a pass walks, JMAP with
   `Email/query` filtered by text, newest first, at most 50 messages. What the server
   finds that isn't here with its text is fetched in the sync worker (headers, then the
   whole message up to 2 MiB; JMAP places a message it never listed) and indexed, so the
   local search finds it; the results are run again with "3 more found on the server" or
   "Nothing more on the server". Once per query; typing a new one offers it again. The
   worker asks the store whether a message's text is here (a new `HasText` sink call).
   Tests: Dovecot through the worker ("body 250" not found here, found on the server, then
   here), the JMAP suite (a message not yet synced found and placed once), the worker's
   JMAP parity test, the window (the button, the hand-off, the note). **Not yet**:
   results from the server shown before they are fetched (the "on server" mark of §6.4),
   and operators other than words sent to the server (built 2026-11-19, below).

   **Later's remaining rules built on the host (2026-11-18, §11.4).** The daily review
   names every item a week or more overdue and every item pushed back three times or
   more ("Over a week overdue: send the numbers"), every day until it is answered. At 30
   days overdue an item moves to **Dropped** on the next refresh, with "1 item 30 days
   overdue dropped · Undo"; `x` drops an item by hand too. Dropped items are a sidebar
   view while there are any ("Dropped 09:21 · was Reply · note") and `u` (*Restore*) opens
   one again, back in the inbox with its flag; a drop is kept 90 days. An item pushed back
   three times shows *Do it now*, *Drop* and *Someday* in the reader in place of Done and
   Later. The **weekly look** posts once on Friday after 15:00 local time: what is due next
   week (Monday to Sunday) and *Waiting* items set aside more than 7 days ago; a switch in
   Settings turns it off. The Later sheet has a one-line **note** (`n`, typed in place;
   Enter ends it), shown when the item comes back. Tests: engine 1 (asked, dropped, undo,
   forgotten after 90 days, review and weekly texts, the setting), window 1 (note typed,
   `x`, Dropped view, `u`, the 30-day drop and its Undo). The same day: **a flag set
   elsewhere** (a message arriving flagged, or a flags report turning `\Flagged` on)
   becomes a *Reply* item due tomorrow morning, except in Sent, Drafts, Junk and Trash,
   when the conversation has an item, or while an op of Mail's own on that message is
   still to be sent (so a Done's unflag isn't undone by a stale report). A **Read item
   closes** once its conversation has been open 5 s with the reader at its end (all on
   screen or scrolled to the bottom), where Mail draws the message itself. Tests: engine 1
   (arrives flagged, flagged later, a stale report after Done, Trash), the Dovecot suite
   (a message flagged on the server leaves the inbox as a Later item), window 1. Then
   **`$Snoozed`**: setting a conversation aside puts `\Flagged` and `$Snoozed` on its
   newest message in one op, and coming back (its time, mail to the person, Do it now,
   Done, Drop) takes `$Snoozed` off everywhere in the conversation; the store keeps it as
   a flag bit, IMAP and JMAP carry it as a keyword. **Unflagging elsewhere** closes the
   item as Done once nothing in the conversation is flagged (again not while Mail's own op
   is pending). Tests: engine 1 (only `$Snoozed` sent for a message already flagged, the
   phone's unflag closing it and `$Snoozed` coming off), the JMAP suite (the keyword
   reaches the server, an unflag on the server brings Plan back), the Dovecot suite
   (Dovecot takes the keyword). **Not yet**: an HTML message read to its end (the
   doc-viewer doesn't report how far it was scrolled), and the review's time as a setting.
   Server snoozing is reconciled after fetching both mailboxes. The engine records
   the original Inbox before sending the move, reuses the JMAP email ID or a unique
   IMAP header and size match, and keeps the local message while its old UID is gone.
   This lets a reconnect process a move whose response was lost, and avoids
   replaying arrival rules when the copy comes home.

   **The rest of the notification settings built on the host (2026-11-18, §12, E5).**
   **Quiet all weekend**: Saturday and Sunday are quiet all day, alone or with quiet
   hours, which together make the working week of §12 ("weekdays 9:00–19:00"); what
   comes in is summed up when the quiet ends, as before. **Replies in my conversations
   notify too**: beside "VIPs notify in quiet hours too", off by default, it lets mail in
   a conversation the person wrote in through quiet hours. **The digest**: mail that
   isn't announced (lists, automated senders) is kept and said in one silent post,
   "Other mail · 4 messages, from …", at the person's times, 9:00 and 17:00 unless they
   type others ("08:30, 13:00, 18:00", at most six; empty: only counted); only what is
   still unread then is in it, and a time that falls in quiet hours waits for them to
   end. **The review's time**: the Later review comes at a typed time instead of 9:00.
   Settings has the two switches and the two time fields; a typed time takes effect once
   it reads as one. One Mail instance is one persona, so these are the persona's.
   Tests: engine 1 (the digest at 17:00 with only the unread and only once, no times
   meaning counted only, a Saturday held back but for a reply let through and summed up
   on Monday at 9:00, the review at 10:30, the settings kept), the window's time
   parsing. **Not yet**: Archive,
   Mark read and Reply on the notification (built later, below), sounds per account (a Praeco post has no sound yet), and
   showing the schedule in Curia's notification page.

   **First-contact and look-alike notes built on the host (2026-11-18, §7.5, §9.1).**
   Under an open message's sender line: **"First message from this address"** when the
   person has never written to it (the address book) and no other message here is from it
   (the search index's From terms, stopping at the first), not for the person's own
   addresses, and not on a message the screener holds (its line already says so). **"Looks
   like example.com, but is examp1e.com"**, in the danger colour, when the sender's domain
   isn't one the person corresponds with (domains written to, and the accounts' own) but
   has the same UTS #39 skeleton as one (`unicode-security`, MIT/Apache-2.0: `examp1e`,
   `rnicrosoft`, Cyrillic `а`) or is one edit from one (`exmaple.com`, `example.co`;
   domains under 6 characters aren't compared by edits); a look-alike wins over a first
   contact. Domains are shown as Monstrator shows them (`atrium_links::shown_host`: another
   script's letters as `xn--`). **Replying** (Reply, Reply all, not Forward) to such a
   sender puts the same line in the compose window's notes. Only what is here counts: a
   sender last heard from before the offline window began is new again. Tests: engine 2
   (edits and skeletons; a store with Priya written to: a stranger, `examp1e.com`,
   `exmaple.com`, a Cyrillic look-alike shown as `xn--`, the person's own domain looked
   like, the reply notes, a second message ending a first contact, the person's own mail),
   window 1 (the line drawn in a conversation). **Not yet**: the persona-specific link
   scanning of §7.6 and the recipient colouring for Work.

   **Notification buttons built on the host (2026-11-18, §12, tabula.md §5.5).** A
   one-message notification carries **Archive**, **Mark read** and **Reply** (grouped and
   summary posts carry none), posted with `praeco::client::post_with_actions` at
   `praeco::client::socket()`, so a jailed Mail finds praecod at its notify mount. Each
   action id is the verb and the message, `archive.42` (at most 28 of Praeco's 32
   characters), so Mail keeps no table of posts: a press that starts Mail (Praeco holds it
   30 s) or comes after a restart acts on the right message. A listener opens when Mail
   starts and reconnects every 5 s if praecod goes away. Archive takes the message out of
   the inbox and Mark read reads it everywhere it is, both with "Message archived · Undo" /
   "Marked read · Undo" in the window and on the server after the undo window, as from
   the keyboard; an archived message being read leaves the reader. Reply opens a compose
   window with the reply. A message gone since, or a verb Mail never offered, does
   nothing. Tests: engine 1 (ids within Praeco's rules and back, archive, read, reply, a
   gone message), window 1 (archive while reading it, its Undo, read, reply). The reply
   window is **raised** with the notification's press: once it is open and drawn, Mail
   calls `praeco::client::raise` with the notification's id, and forum-wm brings it to
   the front (praecod takes it once per press, within 110 s). **Not yet**: a run through
   praecod and Forum in the VM.

   **The command palette built on the host (2026-11-18, §15.5, E9).** **Ctrl-K** opens a
   box over the window: "Type a command or a place", then the entries that match, each
   with its key where it has one ("Archive · e"). It lists what makes sense now: Reply,
   Reply all, Forward, Archive, Delete, Later…, Print while reading, Done and Drop for a
   Later item, Restore for a dropped one, "Undo: Message archived" while there is one;
   Write, Search, Search the server (after a search), Get mail, Settings; in a folder,
   messages or conversations, each quick filter, grouping and Save filters as a folder;
   then "Go to …" every folder (with its account where two share a name), view and saved
   search. Typing matches letters in order, ignoring case, word starts and runs first
   (`ra` finds Reply all, `go inb` the inbox); nine are shown. Up and Down choose, Enter or
   a press does it and closes the box, Escape or Ctrl-K again closes it; while it is up,
   every key is the palette's, so letters that are keys elsewhere are typed. The search
   field shows "/   Ctrl-K". Tests: the matching (unit), window 1 (open, go to a folder,
   archive from it with its key shown, Undo from it, a filter, nothing matching, Escape,
   Ctrl-K twice, a press on Write). **Not yet**: the palette in compose windows, the
   switch for single-key shortcuts, and screen-reader names for its rows.

   **Window sizes built on the host (2026-11-18, §15.4).** **Wide** (≥ 1200 pt) is the
   three columns as before. **Medium** (800–1200 pt): the places fold to a rail of short
   names ("In", "Se", initials for names of two words) with a dot where there is unread
   mail, under ≡, *+* (Write) and */* (Search); ≡ shows the places in full over the list
   (Escape, or a choice, folds them), and they show while a search is typed so the box is
   seen. **Narrow** (< 800 pt): one column at a time. The list fills the window with ≡ at
   its header's left; opening a message gives the reader the whole window with *‹ Back*,
   and only Archive and Reply (and Delete and Later from 560 pt), the rest by key or
   Ctrl-K; Back or Escape returns to the list with the row still chosen, and j/k read on
   from there. The undo toast follows the column shown. The reader's text stays capped at
   about 80 characters and centred at every size (as before). The window can now be made
   as small as 320 pt wide. Tests: window 1 (the three sizes: what is drawn, ≡ and Escape,
   the search box over the list, Back, j after Back). Icons on the rail: built (see
   the 2026-11-19 entries). **Not yet**: a look at the narrow layout on
   a real display in the VM.

   **The address book in Settings built on the host (2026-11-18, §14.2).** Settings has
   a **People** section once anyone is in the book: "12 people you've written to,
   completed as you type", a *Find someone* field (matching as completion does: the
   address, its domain, a word of the name), and the likeliest four, each with its
   messages count and **Forget**. Forgetting takes the address out of completion, and out
   of what makes a sender known (§7.5), so its next message is a first contact again unless
   other mail from it is here. A forgotten person **stays forgotten** when a message already
   counted is seen again (a resync of Sent); only a new message to them puts them back.
   Tests: store 1 (forgotten, a resync, a new message), settings 1 (the section, finding,
   nothing found, Forget). **Not yet**: imported vCards and CardDAV (§17 D8), and a
   scrolling Settings window (built next, below).

   **Settings scrolls, and single keys can be turned off (2026-11-19, §15.5).** Everything
   under Settings' heading is in a Pergola scroll view (the heading and Done stay), so no
   list is cut off any more: every private address, VIP and section is reachable by wheel,
   touchpad or keys; Arca's password field scrolls with it (Pergola hides a credential slot
   a scroll view clips, so a field half out of view can't be typed into). A new
   **Keyboard** section has "Single-key shortcuts (j, k, e, r, …)", on by default as §15.5
   says; off, a letter or sign is no shortcut in the main window (so nothing happens by a
   stray key), while Ctrl-K and the palette, the arrows, Enter, Escape and Delete still work,
   and the Later sheet keeps its own keys. Kept in the instance's settings like the rest.
   Tests: engine 1 (kept), settings 1 (twelve private addresses and every section drawn
   with nothing cut off, the switch), window 1 (e ignored when off, Down and the palette
   still archive). Keys on buttons with single keys off: see below.

   **Recipients outside the company, in Work (2026-11-19, §9.1).** Mail asks portcullisd
   which persona it runs in at start (`Request::Persona`, by its uid from the launch
   registry, as the Navigator does). In a named persona (Work), a compose window says
   who is outside the From address's domain, under the fields in the warning colour:
   "Outside example.com: ada@other.org, sam@notexample.com", from To, Cc and Bcc as typed,
   each once; an address at a subdomain (`eu.example.com`) is inside, and a look-alike
   domain (`notexample.com`) is not. It follows the From address chosen and goes when
   everyone is inside. Personal says nothing. A compose window open before portcullisd
   answered is told when it does. The spec's wording was "coloured"; a line naming them
   is used because a text field can't colour single addresses in what is typed. Tests:
   engine 1 (inside, subdomain, look-alike, duplicates), compose window 1 (Personal
   silent, Work's line, all inside). A signed Mail fixture launched through
   Portcullis as Work on FreeBSD arm64 verified the live To and Cc warning
   and the company subdomain exemption.

   **Company link scanning kept in Work (2026-11-19, §7.6).** Settings has a LINKS
   section with a "Keep company link scanning" switch (stored as a setting; absent means
   the default, which is on in a named persona and off in Personal). When it is on, a
   link wrapped by Microsoft Safe Links, Proofpoint URL Defense or Mimecast opens as it
   came, so the company's scanner still sees the click; the link bar still shows the real
   destination and its domain, and its second line says "Opens through Microsoft Safe
   Links, your company's link scanning" (the text-mismatch warning, when there is one,
   still comes first). Turned off, or in Personal, such links are peeled as before.
   Mail learns its persona from portcullisd as in §9.1. Tests: links 1 (scanner named,
   original kept), prefs 1 (default by persona), window 1 (Work keeps the Safe Links
   link and names it, turning it off peels it). In the same live Work fixture,
   clicking a plain-text Safe Links URL showed the destination and scanner.
   Open sent the original wrapped URL and a press token to a local Monstrator
   test double. Plain-text links have hit targets sized to their displayed text.

   **Export as mbox (2026-11-19, §6.5).** The command palette has "Export Inbox as mbox"
   (the folder shown), "Export these results as mbox" (a search, view or saved search)
   and "Export all mail as mbox" (every folder of every account, each message once). The
   picker's Save opens with a suggested name (`Inbox.mbox`, `All mail.mbox`); Mail writes
   the file it hands back on a thread, oldest message first, as mboxrd (`From ` lines,
   body `From ` lines quoted with one more `>`, LF endings), which Thunderbird, mutt,
   Apple Mail and Dovecot read and which reads back byte for byte. Only messages whose
   whole text is on the machine are written; the rest are counted ("2 messages aren't
   downloaded yet, export again later for those"). `mail_engine::export` (`What`,
   `messages`, `mbox`, `split`). Tests: engine lib 3 (`From ` line date, quoting and
   reading back, names), engine 1 (folder, some messages, everything with a shared All
   Mail and a headers-only message), window 1 (palette entries, the ask, none while the
   picker is up). **Not yet**: Maildir (the picker hands one file, not a folder),
   messages the screener is holding, and import (next).

   **Import from mbox (2026-11-19, §6.5).** The palette's "Import an mbox file into Inbox"
   (the folder shown; not from search results) opens the picker for one file, read-only.
   Mail streams it on a background thread with the line and batch bounds in §6.5.
   It accepts mboxrd or mboxo with CRLF or LF, skips text before the first `From ` line,
   and unquotes `>From `. The parse jail checks each message’s headers (refused
   ones, and any over 64 MiB, are counted as "weren't mail"). Messages with a Message-ID
   already in the account or its upload queue are skipped. The rest are kept as blobs
   with queue records in the `imports` table and go up
   to that folder on the server in the next sync pass, seen (IMAP `APPEND`; JMAP upload +
   `Email/import`, new `Jmap::import` and worker call `JmapImport`), at most 200 a pass;
   a pass that uploaded any syncs again so they list at once. A failed upload is kept
   with its reason and tried on later passes up to 5 times. The window says "Adding 120
   messages to Inbox; they upload as mail syncs; 3 messages already there" and asks for a
   pass. Mail never shows imported mail before the server has it: it comes back through
   sync like any other mail. Splitter tests cover export round trips, CRLF, leading
   junk, cumulative size, oversized physical lines at EOF, and recovery at the next
   envelope separator. JMAP tests cover Lunch already there and a duplicate
   skipped, upload, synced back seen and byte for byte, a second import adds nothing, a
   folder the server lacks gives up after 5 with its reason. Dovecot 1 (an import into
   Sent goes up by `APPEND` in a real pass and is listed seen), window 1 (palette entry,
   not from search, not while the picker is up). **Not yet**: Maildir (the picker's folder
   kind could carry it), local-only folders (every import goes to a server); progress
   and given-up uploads: see below.

   **Junk and Not junk teach the server (2026-11-19, §7.7).** `!` (or "Move to Junk" in
   the palette) moves the message or conversation to the account's Junk folder and marks
   it `$Junk`, removing `$NotJunk`; read in Junk, the same key ("Not junk") moves it to
   the inbox and marks it `$NotJunk`, removing `$Junk`. Both wait out the undo window like
   Archive ("Message moved to Junk", z undoes). On IMAP the keyword change goes before the
   move in the same pass; on JMAP both are one `Email/set` patch. Servers whose filters
   read these keywords, or learn from moves into Junk, are taught either way. An account without a Junk
   folder says so. The store now keeps `$Junk`/`$NotJunk` as flag bits (64, 128) as it
   keeps `$Snoozed`. Mail still runs no spam classifier of its own. Tests: Dovecot 1 (to
   Junk with `$Junk` and back with `$NotJunk`, read back from the server; the test server
   gained a `\Junk` folder), JMAP 1 (mailbox and keywords on the server both ways),
   window 1 (`!`, undo, "Not junk" offered in Junk, the move queued), store (flags).
   **Not yet**: a Junk button on the reader's bar (key and palette only), and Report
   phishing.

   **The person's own rules (2026-11-19, §11.6).** Settings has a RULES section: one rule
   per line as typed, shown in words ("Mail from anyone at github.com goes to GitHub"),
   newest first, each with Remove. A rule is `from:` (an address or `@domain`, subdomains
   too), `to:` (an address or domain in To or Cc), `list:` (a `List-Id`) or `subject:`
   (words), then `move <folder>`, `flag`, `read` or `quiet`. On mail new to an inbox the
   first rule that fits is made at once (out of the list, flagged or read) and reaches
   the server at the next pass; `quiet` keeps it from notifying. Mail the screener holds,
   blocked lists and turned-off private addresses are left alone; other folders, and mail
   already here when a rule is added, aren't touched. The folder is found by name in the
   message's own account (exact, then any case); adding a rule whose folder no account
   has says so, and it moves nothing until one does. Rules are kept per instance (each
   persona has its own). `mail_engine::rules` (`parse_rule`, `Rule::words`,
   `Engine::rules`/`add_rule`/`set_rules`/`missing_folder`/`rule_quiet`), run from the
   arrival rules; notifications check `quiet`. Tests: engine lib 1 (reading and writing
   back, a subject with "move" in it, refusals), engine 1 (move, flag, read, quiet, a
   missing folder, new mail only, inbox only), settings 1 (add, words, a rule that doesn't
   read, remove). **Not yet**: rules on the server (ManageSieve, JMAP Sieve) so they run
   when the machine is off, vacation replies, "Always…" from the reader, and a rule run
   over mail already here.

   **Automatic reply while away (2026-11-19, §11.6).** Settings has an AWAY section (when
   there is an account): "Reply automatically", the last day (`2026-11-30` or empty), a
   subject and the reply, and Save; under it each account's line ("replying until 30 Nov
   2026", "set at the next sync", "off (its end date passed)", or why not). The server
   sends the reply, so it works with the machine off. JMAP accounts: `VacationResponse`
   (RFC 8621 §8, when the account has the capability), set and read back in each pass
   through the sync worker (`Jmap::vacation`, worker call `JmapVacation`); what is saved
   waits in the store (`away` table) until a pass sets it, and a failure is kept with its
   reason and tried again. The last day ends at local midnight (`clock::end_of_day`).
   IMAP accounts say their server takes automatic replies through ManageSieve, which Mail
   doesn't do yet, and nothing is asked of them. The reply is one line here (the form has
   no multi-line field); the server keeps what it is given. Tests: clock 1 (days in any
   zone, refusals), JMAP 1 (read off, set with a last day and a control character taken
   out, read back, the lines, turned off), Dovecot 1 (an IMAP account says ManageSieve and
   isn't asked), settings 1 (no text, a bad day, saved, the line). **Not yet**: ManageSieve
   (RFC 5804) through a courier for IMAP accounts, which also carries the rules to the
   server, a start date, and a multi-line reply.

   **Filters on IMAP servers through ManageSieve (2026-11-19, §11.6).** An IMAP account's
   automatic reply and the person's rules now go to its server as one Sieve script
   (RFC 5228) named `atrium-mail`, put there through ManageSieve (RFC 5804), so both run
   with the machine off. Arca learned a `sieve` scheme (port 4190): its mail courier
   starts TLS (a server that doesn't offer it is refused), signs in with SASL PLAIN or
   XOAUTH2 and hands Mail the post-login capabilities and its own `OK`; its relay passes
   only the script commands (list, put, check, activate, rename, delete, space, log out),
   refuses a sign-in or a synchronising literal, and holds a script to 1 MiB. Adding an IMAP
   account has Arca keep the password for a third endpoint, the IMAP host's port 4190,
   except where the provider is known to have no ManageSieve (Gmail, Outlook, Yahoo,
   iCloud, AOL, GMX) or signs in by OAuth; the item is kept in a new store table (`sieve`)
   beside the account's settings and deleted from Arca with the account. `mail-proto`'s
   `sieve` reads responses (strings, literals, response codes) and writes the commands;
   `mail-sync`'s `sieve` writes the script for the server's extensions and puts it, in the
   sync worker (worker call `Sieve`, like a submission). The reply is `vacation :days 1`
   with the subject and the account's addresses, inside `currentdate` checks in the
   person's zone when the server has `date` and `relational`; otherwise Mail writes it in
   or leaves it out by the day. Each rule is an `if` that ends in `stop`, newest first as
   here: `fileinto` the folder's server name, `addflag \Flagged` or `\Seen`; `quiet`, a
   folder the account lacks, or an action the server can't do only stops (Mail still does
   those itself, as before). In each pass, after mail, Mail sends the script only when it
   would differ from what the server last got; a script someone else made active (in
   webmail, say) is never replaced, and the account's line says so; a refusal is kept with
   its reason and tried again after an hour or when the reply or rules change; a server
   whose Sieve has no `vacation` says it can't send automatic replies, and the rules still
   go. Accounts added before this have no sign-in for the filters and say to add the
   account again. Tests: Arca courier 2 (signed in after STARTTLS and scripts pass; a wrong
   password, and a server without STARTTLS refused) and relay filter 1, `mail-proto` 2
   (responses a byte at a time, commands, refusals), `mail-sync` 2 (the reply by date or by
   day, rules) and worker 1, engine 1 (nothing asked with nothing to say, the script made
   active, unchanged not sent, someone else's script left alone, a refusal retried, no
   `vacation`, removal), app 1 (the third endpoint kept, known providers and OAuth
   without, all three deleted). Since built below: a run against Dovecot with Pigeonhole
   (host and VM), JMAP Sieve (RFC 9661) for rules on JMAP accounts, and reading back a
   script changed on the server.

   **The automatic reply's first day and its own lines (2026-11-19, §11.6).** AWAY in
   Settings gained a first day (`2026-11-23`, or empty: from now), checked like the last
   and refused when it comes after it, and the reply is now a box of five lines that keeps
   its line breaks (the compose window's text area, now `compose::text_area`, shared).
   The first day goes to JMAP as `fromDate` and into the Sieve script's `currentdate`
   check (or the day-by-day choice); the account's line says "replying from 23 Nov 2026
   until 30 Nov 2026" while the first day is still to come. `clock::start_of_day` beside
   `end_of_day`. Tests: clock (a day's first second), JMAP 1 (fromDate set, the line
   before and after it), settings 1 (a bad first day, one after the last, two lines kept).

   **Junk on the reader, "Always…", and a rule run over mail here (2026-11-19, §7.7,
   §11.6).** The reader's bar has *Junk* (or *Not junk* in Junk), key `!`, between Delete
   and Later. The palette, while a message is open, offers "Always: …" rules for it: for
   its list (`List-Id`) if it has one, else its sender; moved to each of its account's own
   folders and Archive, flagged, marked read, or quiet, each in words ("Always: Mail from
   lena@partner.example is flagged"). Choosing one keeps the rule (first, as from Settings)
   and runs it over the mail already in every inbox, with Undo for what that did ("Rule
   kept; 2 messages moved"); the reader closes if its message moved. Settings' rules each
   have *Run on the inbox* beside Remove. `Engine::run_rule` queues one op per message
   that fits (screener-held mail left alone, a flag already there not set again) due after
   the undo window; `Engine::always_for` gives the choices. Tests: engine 1 (a rule added
   leaves mail here alone until run; moved, flagged once, quiet does nothing; the choices
   for a sender), window 1 (an Always entry kept and run, with Undo), settings 1 (Run on
   the inbox with nothing that fits). **Not yet**: Report phishing.

   **Small leftovers (2026-11-19, §15.5, §11.7, §9.1, §6.5).** *The palette in compose
   windows*: Ctrl-K over a compose window offers Send (Ctrl-Enter), Send later…, Attach a
   file…, rich or plain text, Show Bcc, Save draft and Discard draft; it takes every key
   while up, so nothing typed reaches the fields; the palette's keys and drawing are now
   shared (`palette::key`, `view::draw_palette`). *Keys hidden with single keys off*: the
   reader's buttons and the palette no longer show single-key shortcuts when they are
   turned off (Ctrl-P still shows). *Chips on search results*: the quick-filter chips sit
   over a search's results too, each the search operator it stands for (`is:unread`,
   `has:attachment`…) added to or taken out of the words, so a saved search keeps them
   (`quick::toggle_in`, `bits_of`). *Recipients outside the company, in Work*: To, Cc or
   Bcc naming someone outside has its label in the warning colour with a dot ("To •"),
   beside the line that names them. *Export takes held mail*: a folder's export and "all
   mail" include what the screener holds. Tests: window 2 (chips toggled into a search's
   words and out; keys gone with single keys off), compose 2 (the palette: narrowing, Show
   Bcc, Escape, Send later, Discard; the marked labels), export 1 (a held message
   exported), quick 1. **Not yet**: screen-reader names for the palette's rows, and
   Maildir.

   **Open with… and Report phishing (2026-11-19, §8.2, §7.7).** An attachment Mail may
   open has *Open with…* beside *Open*: Mail asks portcullisd which apps open its type
   (`OpenApps`, which portcullisd now answers for an app holding `open-attachments`, not
   only the file manager; opening files stays the file manager's), shows them in a small
   sheet over the reader with the default marked, and a press on one sends the sealed
   memory file as before with `OpenAttachment`'s new `app`; portcullisd still decides the
   type from the bytes and refuses an app that doesn't open that type. Escape or Cancel
   closes the sheet. *Report phishing* (palette, while reading outside Junk) moves the
   message to Junk marked `$Junk` and `$Phishing` (flag bit 256, read back from IMAP and
   JMAP), with Undo. Tests: window 2 (the sheet: asked, finding, the choices and default,
   a press opening in the chosen app, none for a file whose name lies, closed; phishing
   reported with both keywords and undone, not offered in Junk), store (the keyword). The
   portcullisd change is checked for FreeBSD (`cargo check`); its run waits for the VM.
   Report phishing to the company in Work: built below.

   **Rail icons, phishing reports in Work, and files across mail (2026-11-19, §15.4,
   §7.7, §8.1).** The medium window's rail draws the folders every account has as icons
   (inbox, sent, drafts, archive, junk, trash, all mail, flagged: Phosphor tray, paper
   plane, note, archive, warning octagon, trash, stack, star); the person's own folders
   keep their two-letter short names, since one shared folder icon couldn't tell them
   apart. In a named persona Settings asks for the company's phishing report address
   (*Also send reports to*, kept once it reads as one address, lower case; empty turns it
   off). With one set, *Report phishing* also sends the conversation's messages there,
   each attached as it arrived (`message/rfc822`, 7bit as RFC 2046 asks; a message that
   isn't 7bit goes as an `.eml` file), with a line saying so, through the outbox; Undo
   takes the report back unsent along with the move. A message whose body isn't here
   yet is said, not sent. Files: a *Files* view across mail, *Files from <sender>*
   in the palette while reading (a search for that sender's attachments), and at the
   top of a conversation whose folded messages hold files, "N files in this
   conversation: …" with *Show them*, which opens those messages
   so their strips show (also *Show this conversation's files* in the palette). Tests:
   compose 1 (a message attached as it is, and as a file when not 7bit), engine report 1
   (sent from the account, headers kept, nothing for a headers-only message, refused
   for a non-address, undone), prefs (the address kept, bad ones refused), files 1,
   window 2 (rail icons; the report sent and undone; the conversation's files, Files from,
   the Files view), settings (the field, asked in Work). The Files view and searches
   with `has:attachment` now use a virtualized grid of file icons, names and sizes.
   Pressing a tile opens the source message with its attachment strip. The grid loads
   image thumbnails through the jailed Limen doc-viewer (§8.1). Its counts: see below.

   **Search operators on the server, and rules on JMAP servers (2026-11-19, §11.2,
   §11.6).** *Search server* now sends the search's operators too, not only its words:
   `from:`, `to:` and `subject:` words in their fields, `before:`/`after:`, `is:unread` or
   `is:read`, `is:flagged`, `larger:`/`smaller:` (a `ServerQuery` the worker carries).
   IMAP gets them as `UID SEARCH` keys (FROM, TO, SUBJECT, SINCE/BEFORE on the local day,
   UNSEEN/SEEN, FLAGGED, LARGER/SMALLER), JMAP as an `Email/query` filter (an AND of
   conditions, `after`/`before`, `hasKeyword`/`notKeyword`, `minSize`/`maxSize`).
   `in:`, `has:attachment` and the quick filters stay local: the results are run again
   here once the server's finds are fetched. A JMAP account whose server keeps Sieve
   scripts (RFC 9661, `urn:ietf:params:jmap:sieve`) gets Mail's rules there as the script
   "atrium-mail" (written by the same `mail_sync::sieve` code as ManageSieve, for the
   server's own extensions), uploaded and made active in the pass when they change; the
   automatic reply stays the server's `VacationResponse`, so the script carries rules
   only. Another active script is left alone and said; a refusal (with the server's
   reason) is tried again in an hour or when a rule changes. Settings says under RULES,
   per account, when the rules aren't all on its server (another script, a refusal, rules
   the server's Sieve can't do, or a JMAP server without scripts, where they run only while
   Mail is open). Also fixed: the worker relay no longer fails a ManageSieve or send call
   when the server's last bytes arrive after the worker has answered (a flaky test).
   Tests: sync 1 (the query as IMAP keys and a JMAP filter), Dovecot (subject, read or
   unread, size and date sent to a real server), JMAP (an AND filter, a date; rules
   through Sieve: put, unchanged not put, updated, refused and retried, another script
   left alone; a server without Sieve), the window's server search. Reading back a script
   changed on the server, and the vacation reply through JMAP Sieve on a server with
   Sieve but no `VacationResponse`: built below.

   **Filters changed on the server, and the automatic reply through JMAP Sieve
   (2026-11-19, §11.6).** Before putting its script again, Mail reads its own script
   back (ManageSieve `GETSCRIPT`; JMAP `SieveScript/get` and the blob) and compares it
   with a fingerprint of what it last put (line ends aside). One changed on the server
   since (in webmail, say) is left as it is, and Settings says so under RULES with a
   *Replace* button, which puts Mail's script over it at the next pass; until then Mail
   looks again at most hourly. A JMAP server that keeps Sieve scripts but has no
   `VacationResponse` now gets the automatic reply in Mail's script, as an IMAP server
   does (the worker tells the engine which of the two a server has). Tests: sync 1 (the
   fingerprint), engine sieve (edited on the server: kept, said, not asked again within
   the hour, replaced, then Mail's own changes go through), JMAP 2 (edited, kept,
   replaced; the reply put in the script and taken out when turned off on a server
   without `VacationResponse`). What was changed is shown since: see below.

   **Company domains, import progress and the server's filters shown (2026-11-19,
   §§7.6, 6.5, 11.6).** Work's Settings has a COMPANY section (with the phishing
   address) where the company's other mail domains are typed, comma separated; a list
   that doesn't parse yet isn't saved. The outside-recipient line treats them, and their
   subdomains, as inside and then says "outside the company". An import says how far it
   has got every 500 messages ("Reading old.mbox: 1000 messages so far, 1000 new"), and
   only the last note wakes sync. Uploads that gave up after 5 tries are said under their
   account in Settings, with the last reason, *Try again* (back to 0 tries) and *Clear*
   (dropped; they stay in the file they came from). When Mail's filters were changed on
   the server, the worker brings back what is there (control characters out, at most
   16 KiB), the engine keeps it until the next put or *Replace*, and Settings shows it
   under RULES with a *Show*/*Hide* button beside *Replace*. Tests: engine compose 1
   (company domains), JMAP (stuck uploads tried again and cleared; progress at 500 and
   1000; the changed script kept and dropped on replace), sieve (the same over
   ManageSieve), Settings window (half-typed list not saved; stuck line with both
   buttons; Show and Hide), compose window (the company label).

   **ManageSieve against Pigeonhole, and on FreeBSD (2026-11-19, §11.6).** The Dovecot
   fixture turns on Pigeonhole's ManageSieve when it is installed. `filters_go_to_pigeonhole`
   puts a rule and the automatic reply through the real courier (STARTTLS, PLAIN), and
   Pigeonhole compiles and activates the script. `dovecot-lda` then files an invoice in
   Archive with it. An edit made on the server is kept and shown, and *Replace* puts
   Mail's script back. `scripts/mail-vm-check.sh` cross-builds the Dovecot tests with the
   parse jail and sync worker, and runs them on the dev VM against FreeBSD's
   dovecot 2.3.21.1 and dovecot-pigeonhole 0.5.21.1. All 8 passed on the Mac VM on
   2026-11-19, none skipped.

   **Key hints, the company's own link scanner, and the Files view's counts
   (2026-11-19, §§15.5, 7.6, 8.1).** With single-key shortcuts off, no single key is
   drawn anywhere they no longer work: the search box says only "Ctrl-K", the undo bar's
   *Undo* has no "z", and the Later bar's *Done*, *Later*, *Drop* and *Restore* have no
   keys (the Later sheet keeps its keys, since they still work there). Work's LINKS
   section has "Your company's own scanner": hosts, comma separated, each covering the
   hosts under it. With scanning kept, a link through one opens as it came. The bar
   shows the link it carries (in `url`, `u`, `target`, `dest`, `destination` or `q`)
   when it has one, else the scanner's own link, and says "Opens through your company's
   link scanner". The Files view's header counts what it lists: "12 files, 24 MB"
   (with a "+" past the newest 500 messages). Tests: links 1 (own scanner kept, named, carried link shown, opaque
   link, a look-alike host isn't one, off peels nothing), prefs (hosts kept, bad ones
   dropped), settings (the field), window (no "z" and Ctrl-K alone with single keys off;
   the Files header).

   **OpenPGP keys you have, expired and revoked (2026-11-19, §10.2).** mail-pgp reads
   when a key expires (from its newest self-signature), whether its owner revoked it, and
   which encryption subkeys are still live. Mail never encrypts to an expired or revoked
   key, or to an expired subkey. A recipient whose only key is stale counts as having no
   key, and sending says "(their key has expired or was revoked)". A pasted key that is
   already expired or revoked is refused with the reason. Settings' OPENPGP section lists
   every address Mail has a key for: the newest key's short fingerprint, "Pasted by you"
   or "From their mail", and when it expires, or "revoked by its owner" (stale keys in
   the warning colour). Each has *Forget*, and a new key comes with the person's next
   mail. Up to 50 are listed (pasted first, then most recently seen), with "and N more"
   after. Tests: pgp 1 (keys GnuPG 2.4 made: one expired, one lasting two years, one
   revoked; expiry, revocation, never encrypted to), engine pgp (pasting refused, a
   learned revoked key not encrypted to, the list's lines, Forget), settings (the list,
   Forget).

   **Lane counts, CAs you add, and the certificates Mail has (2026-11-19, §§15.2,
   10.1).** People, Updates and Newsletters show how many unread messages each has in
   the inbox, across every account. They are counted when the views are drawn, and only
   unread rows are classified, so a big inbox that has been read costs one listing.
   Settings has an S/MIME section. *Paste a CA* takes a PEM certificate authority (your
   company's, say). A certificate that isn't a CA, has expired or is already there is
   refused, and at most 20 are kept, in Mail's settings. Signatures are then checked
   against the system's roots and these, and a message whose issuer wasn't trusted is
   checked again when it is next opened. The same section lists every address with a
   certificate seen on its signed mail (name, issuer, until when, expired in the warning
   colour). Each CA and each certificate has *Forget*. Autocrypt's prefer-encrypt was
   left out: Mail can't read encrypted replies yet (Arca has no OpenPGP ops), so asking
   for them would only hurt. Tests: engine smime 1 (with no system roots a signature
   isn't trusted; a leaf refused as a CA; the fixture CA added, then the same signature
   valid; the seen certificate's line, Forget; the CA forgotten, untrusted again),
   settings (the CA pasted, listed, forgotten), window (counts under Newsletters and
   People).

### As built: notification-Reply focus and signed Work-account removal gates (2026-12-01)

- **Jailed notification-shelf seat state and live notification-Reply focus (`scripts/mail-notify-reply-vm-check.sh`, §12).** `praecod` now streams authoritative `SeatState` updates (`proto::Event::Seat`) on `op::SUBSCRIBE`, and `forum-shelf` consumes them when jailed without `/atrium/sockets/ostiarius` (`ShelfInput::Disconnected` fails closed to `SeatState::Unavailable`). On a disposable FreeBSD 16.0-CURRENT `arm64` HVF Vaahana VM (`ATRIUM-NODEBUG`, `RACCT=1`, `SYSFIL=0`, `FRESCOD_SPLIT=1`), `scripts/mail-notify-reply-vm-check.sh` passed all 15 checks (`GATE_EXIT=0`, `MAIL_NOTIFY_REPLY_VM_OK main=2 cover=3 compose=4 reply_mid=308,101`): signed `org.atrium.forum-shelf` (`uid=50000`, `notification-shelf = true`, mounting `fresco-activation` and `notify` without `ostiarius`), signed `org.atrium.mail` (`uid=50001`, Personal JMAP fixture via `notify_reply_fixture`), and `org.example.cover` (`uid=50003`) focused in front (`surface 3 != Mail 2`). Pushing a `StateChange` SSE `s2` update synced a fresh unread message from Priya ("Project Lunch"), rendered the shelf toast (`1-toast.png`), and clicking `Reply` at screen `(1168,144)` (`shelf_rect=860,43,420,329` + `mid=308,101`) spent the granted press, delivered `reply.2` through `praecod`, opened Mail's compose window (`surface 4`, `2-compose-focused.png`), raised it via `praeco::client::raise`, and focused compose `surface 4` in `forum-wm` via `WindowActivate`.
  - Follow-up fixture hygiene: `mail/atrium-mail/examples/notify_reply_fixture.rs` now validates CLI subcommand arity explicitly (returning usage/parse errors with exit code 2 instead of unchecked `&args[..]` indexing) and binds `courierd.sock` with mode `0o600`; `scripts/mail-notify-reply-vm-check.sh` allocates a fresh `mktemp -d` workdir (`0700`) and restricts `/atrium/sockets/arca-courier/courierd.sock` to `$MU:$MU` (`0600`), re-verified `15/15` (`GATE_EXIT=0`) on FreeBSD 16 `arm64` HVF Vaahana (`VM_SSH_PORT=2254`).
- **Signed legacy S/MIME and linked Work-account removal gate (`scripts/mail-legacy-smime-signed-guest-check.sh`).** Updated `smime_installed_probe` (`SMIME_PROBE_Y_OFFSET=65`/`24` measured by `atrium-mail::tests::settings::legacy_smime_button_positions` under `AppData::Plain`), added `schema_version = 1` + `plain_app_data = true` handling for non-Tessera guests, and resolved jailed `TMPDIR` to the Work UID's in-jail home (`/nonexistent`) for `mail-preview-unit`. Verified full pass (`44` cross-built guest unit tests, 10 Work + 7 Personal S/MIME scenarios, `arca-jmap-proof` across `arcad` restarts and revoke/re-enroll, and `signed_account_removal_recovers_in_settings` `0.66s`, `MAIL_LEGACY_SMIME_SIGNED_TESSERA_OK`, `GATE_EXIT=0`) on FreeBSD 16.0-CURRENT `arm64` HVF Vaahana.

### Handoff history to 2026-11-25

The Mail row of docs/HANDOFF.md as it stood on 2026-11-25, moved here when the row was cut
down (AGENTS.md: a HANDOFF row is a few lines; history goes in the spec). Newer state is
in the row and the sections above.

**Where it stood.** M0–M8 built on the host. Files and `has:attachment` searches show one tile per file. Visible local PNG, JPEG, GIF and WebP attachments get 120 px thumbnails from the jailed Limen doc-viewer, with file icons as fallback. Press opens the source message. Grid cards use the theme’s elevated surface and primary text for filenames and larger file sizes. FreeBSD arm64 screenshots verified on light and dark at 100% text size, with a real PNG and fallback icon visible in both. Both tiles opened the expected source after a theme switch. The sidebar and folded rail now use Pergola’s chrome surface, with semibold primary text for unread counts. Follow-up FreeBSD arm64 screenshots confirmed the Inbox and People counts were readable beside the Files grid in both light and dark mode. The empty-reader prompt uses the secondary text token, verified in both themes on the FreeBSD arm64 VM. Inbox dates and previews now use primary text, with the dates at the same size as the previews. The FreeBSD arm64 VM screenshots confirmed both in light and dark mode. Mail released the running VM slot. FreeBSD arm64 test targets type-check. Host protocol, unplaced transport with a fake viewer, image decoding and window regression passed (temporary macOS shims where needed). FreeBSD arm64 VM Files check passed: the real PNG preview rendered through the Portcullis-launched Limen viewer, damaged PNG showed its file icon, and clicking each tile opened its own source. Mail now gives Limen the rewound sealed file before Limen narrows its descriptor rights. Outbound Autocrypt gossip verified by decrypting a PGP/MIME group message on the host: To and Cc keys stayed inside encryption, and the sender and Bcc-only keys were excluded. FreeBSD arm64 compile check passed. Server-side Snoozed creates a hidden mailbox for IMAP with native MOVE and JMAP. Inbox copies return when due, preserving other JMAP labels. Verified real Dovecot on FreeBSD arm64 through the sync worker, including a due-time return without a UI action. Host Later and JMAP snooze tests passed, including recovery after an interrupted transfer. Mail released the shared VM. Earlier Dovecot/ManageSieve VM check passed 8/8 (`f9e817ae`). Crates standalone under `mail/`; build with `CARGO_INCREMENTAL=0` and leave lockfile drift out

**Steps and evidence, oldest first.** FreeBSD arm64 Work Mail integration checks passed with a synthetic persona: the composer marked external To and Cc recipients, and the link bar showed the real destination while sending the original Safe Links URL to a Monstrator test double. Live FreeBSD arm64 check passed in a signed Mail fixture launched through Portcullis with `--persona work`: the compose warning named external To and Cc recipients and treated the company subdomain as internal. Clicking a plain-text Safe Links URL showed the actual destination and named Microsoft Safe Links. Open handed the original wrapped URL and a press token to a local Monstrator test double. Fixed the zero-width hit targets that prevented clicking plain-text links. Mail released the running shared VM. HTML attachments now offer Open sanitized copy. The Mail parse jail supplies normalized HTML and local images to Navigator’s jailed PDF writer. Portcullis delivers the sealed PDF to the caller’s persona and serializes new UID registrations. The shared FreeBSD arm64 VM check opened invoice-sanitized.pdf from Work with Personal already listening. Cold and warm Work handlers received identical PDFs, Personal received neither, and an expired press required a fresh click. PDF inspection recovered the full selectable text and local image and found no URLs, forms, JavaScript or embedded files. Host parser checks cover remote-resource removal and oversized HTML refusal. The VM slot was released. PDF input now uses Folium’s fixed jailed pdf-sanitizer role. Mail explains that page images lose search and selection. Host checks cover image-only output, page rotation, empty-password encryption, unsupported paint, annotations and damaged trees. Verified on the shared FreeBSD ARM64 HVF guest with Tessera root. Mail’s Folium worker rendered a two-page PDF with selectable text, a rotated page and a JavaScript open action. The cold and warm Work handler receipts matched byte for byte. The already-open Personal handler received neither. Each output page held one 144 dpi RGB image and the file had no extractable text, JavaScript or forms. The strict Folium refusal and image round-trip tests passed in the guest. The private overlay shut down cleanly and Mail released the slot. DOCX and ODT now use the signed bundle’s capability-free Officina worker for a conservative paragraph profile (§8.2.1). Mail checks the dimensions and RGB samples before emitting a fresh image-only PDF. Host tests cover both two-page formats, plain files saved by Officina, damaged final pixels and an unsupported final object. The private ARM64 HVF Tessera run delivered the ODT to a cold Work PDF handler and the DOCX to the warm Work handler. Both sealed receipts matched their host references byte for byte, with two 144 dpi RGB images, zero words, no JavaScript and no forms. The active Personal receiver got neither. A final-page object started a worker and produced no third receipt. The overlay synced and shut down, and Mail released port 24223. XLSX and ODS now produce named worksheet images from saved formula values in the jailed Officina worker (§8.2.1). Each three-sheet ARM64 Tessera fixture showed a formatted date, a local chart and a distinct saved result on the last sheet. Work received the cold XLSX and warm ODS. Personal was already listening and received neither. Both receipts matched the host references byte for byte and held three 144 dpi RGB images, with zero extractable words, no JavaScript and no forms. A very-hidden last sheet, missing saved result and unsupported chart each started a worker and delivered nothing. Minimal packages and saved zero are covered on ARM64, and host regressions cover empty sheets, two-axis pagination and a clipped final cell. The overlay shut down cleanly and Mail released the coordinated slot. PPTX and ODP sanitized copies use the jailed Officina static slide profile (§8.2.1). On the coordinated ARM64 Tessera run, a cold Work PDF handler received the PPTX and the warm Work handler received the ODP. Personal was listening throughout and received neither. Each receipt contained three 144 dpi RGB images, including the blank middle slide and the distinct final label, with zero extractable words, JavaScript or forms. Host and guest RGB differed only in the lettering. Hidden-slide, build and video fixtures each started a worker and produced no additional delivery. Host controls cover audio, incomplete final-slide content, master decorations, PNG crop and identical output after changing speaker notes. The overlay synced and shut down and Mail released port 24223. The jailed PPTX/ODP copy supports the stock Title Slide and Title and Content layouts, rich text, decorations and lists (§8.2.1). Host fixtures verify both three-slide copies, a broken master reference and a title that overflows the final slide in each format. On the coordinated ARM64 HVF Tessera run, the cold Work PDF handler received the rich PPTX and the warm Work handler received the rich ODP. The active Personal handler received neither. Both sealed copies contained three 144 dpi images with title and content, nested bullets, numbering and styled text. No text was extractable. An overflowing final title in each format started a worker, showed a refusal and produced no additional delivery. Officina now measures list labels before wrapping left-to-right slide text and widens undersized hanging indents. The slide regression checks a three-digit label and wrapped text. Both rich sanitized fixtures were regenerated on the host and the number and first word are visibly separated. The private overlay synced and shut down cleanly and Mail released port 24223. On ARM64 Tessera, a Work Mail probe used its real Nuntius adapter and six separate parser worker jails against local-unbound. A split Ed25519 TXT key and relaxed DMARC alignment verified. A tampered body, missing key and strict mismatch were unverified. The second message using the same key required zero lookups. Default jail-to-host DNS timed out under the guest firewall. A temporary UDP/53 rule scoped to the fetcher and synthetic resolver made the fixture reachable and was removed before the private overlay synced and shut down. Port 24223 was released. Logs and the gate are under `/private/tmp/atrium-mail-dkim` on the Mac. A follow-up ARM64 Tessera run left the guest PF and NAT rules unchanged. All six cases passed through normal per-jail NAT to an upstream resolver on a separate synthetic LAN. The commissioned local-unbound configuration still failed in jailed Nuntius: the host answered TXT on 127.0.0.1, but the copied resolver address points to the fetcher jail’s own loopback. The VM was shut down cleanly and port 24223 released. Logs are under `/private/tmp/atrium-mail-dns-reach`. Portcullis now gives ordinary non-VPN Nuntius fetchers a Capsicum-limited UDP descriptor connected to the configured host loopback resolver for TXT, SRV and MX. ARM64 Tessera passed all six Work Mail DKIM/DMARC cases against 127.0.0.1 local-unbound. PF and NAT rules matched before and after, with no fixture redirect. The FreeBSD descriptor test exchanged a datagram with its peer and verified that reconnect, send to another address and setting socket options were refused. Logs are under `/private/tmp/atrium-mail-hostdns`. The private overlay synced and shut down, and Mail released port 24223. The per-persona Mail index now persists DKIM and DMARC DNS answers. An ARM64 Tessera restart of the Work Mail probe reused the fresh DKIM key, DMARC record and missing-key result with zero requests. A separate index seeded with those three answers at their expiry boundaries caused exactly three new TXT queries in local-unbound. The guest used the stock PF rules and the broker’s restricted resolver socket. Host tests cover existing indexes, stale concurrent writes, clock rollback and resolver failures. Nuntius now validates the echoed question even for NXDOMAIN and accepts lookup records only from the queried name or the end of its CNAME chain. Host coverage includes an out-of-order chain, unrelated records, cycles, conflicting aliases and mismatched negative replies. Nuntius now returns DNS lifetimes through an opt-in lookup. Mail caches positive and negative answers through restart only until the resolver lifetime or Mail’s cap, whichever comes first. Host tests cover CNAME and SOA lifetimes, legacy lookup framing, zero TTL, old cache rows, restart reuse and lookup at expiry. ARM64 HVF Tessera verified the TTL path with the Work Mail resolver probe, parser, Nuntius and Portcullis built from d1422d6b. Local-unbound served a 45-second DKIM key, a 60-second DMARC record and a 50-second SOA-backed negative key response. The first launch made three lookups. A second process reopened the same index and made zero lookups. After natural expiry, a third launch made exactly three fresh lookups and kept the expected verified and unverified verdicts. PF and NAT rules matched before and after. The private snapshot's stale Portcullis socket had no listener and was moved aside before starting the staged broker. Logs and the gate are under `/private/tmp/atrium-mail-ttl-runtime`. The overlay synced and shut down cleanly and Mail released port 24223. The parser keeps a valid signature that needs relaxed alignment pending if the From domain or organizational DMARC policy lookup fails. Host coverage exercises both failure points, an exact-alignment control and a strict policy arriving on reopen. New DMARC lookups require a single version-1 policy with at most one valid adkim tag. Conflicting or invalid modes leave relaxed verification pending and are not cached. Nuntius refuses oversized TXT sets whole so truncation cannot hide a competing policy. Host tests cover DNS order, invalid tags, an oversized set and recovery on reopen. DKIM now selects DNS candidates by the p tag and rejects duplicate or malformed key and signature tag lists, key versions outside the leading tag and unsupported key types. Host controls verify valid Ed25519 and RSA, reject duplicate tags and verify an actual key after unrelated TXT text containing p=. The parser also enforces the key’s hash and service restrictions and the t=s limit on the signing identity domain. Signed host controls cover permitted SHA-256 and email, wildcard service, restricted keys, and exact, subdomain and unrelated signing identities. The parser now rejects unsupported key lookup methods, malformed t and x timestamps, expiry at or before signing, and expired signatures before asking for DNS. Signed host controls include a mixed query-method list and the expiry boundary. The parser now refuses malformed or over-limit signed-header lists before a key lookup. Independent Ed25519 fixtures cover folded headers and signatures under relaxed, relaxed/simple and relaxed/relaxed, including a changed signed tag that fails verification. DKIM now decodes signatures, body hashes and keys with strict standard Base64. Host fixtures cover valid folding and unpadded values, malformed alphabets and trailing data. Malformed signature or hash encodings are rejected before DNS. Mail supports multi-label DKIM selectors up to the 253-character full DNS name limit and rejects malformed labels before lookup. The worker integration verifies a signed message at the 253-character boundary and confirms invalid selectors cause no resolver requests. The parser worker skips DKIM key queries outside the From organization and reuses duplicate key answers within a message. DKIM now streams canonicalized body bytes into the digest and retains whole-body digests by mode for a message’s signatures. Host checks cover every prefix boundary across normalized text, CRLFs and a run of internal blank lines. Host checks cover mixed line endings, internal and trailing blank lines, both body modes and shorter signed prefixes. A standalone Mac comparison on a fixed 10 MB synthetic body measured median peak RSS of about 90 MiB before and 18 MiB after over three runs per arm. The follow-up streaming SHA-256 comparison on that same short-line body measured about 18.2 to 11.5 MiB median peak RSS and 11.9 to 15.5 ms median canonicalize-and-hash time over three runs per arm. All 43 consolidated sender-verification checks passed on the Mac and on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The FreeBSD run verified all six binary checksums and exercised the Capsicum parser worker and engine with fixture DNS answers. The first FreeBSD run staged the S/MIME fixtures separately. Its run log, fixture archive, and serial and shutdown logs are in `/private/tmp/atrium-mail-dkim-run.6OARVo/`. Mail shut down the private guest cleanly, removed its disposable disks and released port 24223. The rebuilt sender-verification bundle embeds all five S/MIME fixtures in the parser jail test binary. All 43 checks passed on the Mac and from the archive alone on a fresh ARM64 HVF Tessera overlay with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The guest verified all six binary checksums and confirmed that both build-time source paths were absent. Both S/MIME cases ran with their embedded fixtures. The archive is `/private/tmp/atrium-mail-sender-self-contained/sender-regression-freebsd-arm64.tgz`. Unpack it on the guest’s local disk and run `sh run-check.sh` from the unpacked directory. The gate, serial, and shutdown logs are in `/private/tmp/atrium-mail-sender-self-contained/vm/`. Mail shut down the overlay cleanly, removed its disposable disks, and released port 24223. A signed host fixture puts six unrelated signatures ahead of two aligned signatures for the same key and verifies with just the aligned key lookup and DMARC policy lookup. The worker now reserves two DMARC lookups separately from its six DKIM key lookups. An eight-signature host regression observes exactly six key requests, checks both policy names and verifies the relaxed verdict and strict refusal. The engine independently enforces both DNS limits for the submitted message order. Host frame tests check a valid batch reset and reject excess, duplicate-result and unsolicited requests before resolver use. Local DKIM/DMARC now requires one From field and one parsed mailbox before verifying the sender. The host parser-worker regression covers ordinary and whitespace-padded duplicate From fields and multiple mailboxes, with a single-mailbox control and headers-only coverage. Existing version 7 indexes upgrade in place and mark saved verified verdicts pending so the current From and DMARC checks run on open, including after a document was cached. Host tests cover both sides of the migration scan boundary, preservation of message records and flags, and a new verdict surviving a restart. Logs and the probe are under `/private/tmp/atrium-mail-dns-cache`. The overlay synced and shut down cleanly and Mail released the slot. The parse worker now checks caller-supplied Authentication-Results identity, the first trace field, a single DMARC result and one matching From mailbox. Host controls cover ambiguous fields and local DKIM precedence. Account callers still supply no trusted authserv-id and the engine rejects provider verdicts from its worker. A host regression imports an mbox into Inbox, checks the uploaded bytes retain Authentication-Results, and verifies that the index and reader still show Not verified after re-sync. A host JMAP regression uploads through a separate client and syncs from a fresh Mail index against an in-process server. It checks exact message bytes and an unverified sender in the index and reader, both with and without the separate sync worker process. The Dovecot IMAP APPEND regression passed on ARM64 HVF Tessera with Dovecot 2.3.21.1 and the Mail sync and parser workers from bd543854. A separate authenticated writer appended into Inbox. A fresh Mail index matched the APPENDUID and exact message bytes and kept the sender unverified in the index and reader. The Tessera snapshot lacked Dovecot’s helper executables. The gate restored matching helpers from the read-only UFS partition into the private overlay and confirmed the selected test ran without a skip. Logs are under `/private/tmp/atrium-mail-imap-boundary/vm`. The overlay synced and shut down cleanly, and Mail released port 24223. A companion Dovecot regression appends to Sent and uses a separate authenticated session to issue UID COPY into Inbox. It checks COPYUID, exact message bytes from a fresh Mail index, and the unverified sender in both the stored summary and reader. Both staged cases passed without skips with Dovecot 2.3.21.1 on ARM64 HVF Tessera with the separate Mail sync and Capsicum parser workers. A fresh Mail index matched each destination UID and the exact stored bytes. Both the stored summary and the opened message kept the sender unverified. Evidence is in `/private/tmp/atrium-mail-imap-copy/vm/gate.log`. The private guest synced and shut down cleanly, its disposable disks were removed, and Mail released port 24223. Base JMAP and Gmail's published message interfaces provide no documented guarantee for trusting a returned Authentication-Results field. Live Gmail IMAP, SMTP delivery, and mailbox-write qualification are deferred until a dedicated test account is available. Provider trust stays disabled. Address-based discovery now percent-encodes the complete address as a single autoconfig query value, including plus tags and other valid local-part punctuation. The host Mail sync suite passed, including a discovery regression that retrieves the settings for a synthetic address with reserved URL characters. Autoconfig now skips incomplete or invalid entries and chooses the first usable TLS IMAP and SMTP endpoints in the response. The host regression reproduced fallback to guessed hosts on the old parser, then verified both advertised endpoints without further discovery on the fixed parser. All 17 Mail sync tests passed on the Mac. All four autodiscovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The fallback fixture skipped incomplete, malformed, and plaintext entries and selected the expected advertised TLS IMAP and SMTP endpoints without switching to guessed hosts. Evidence is in `/private/tmp/atrium-mail-autoconfig-fallback-tessera/vm/gate.log`. The private overlay synced and shut down, its disposable disks were removed, and Mail released port 24223. DNS-based discovery now rejects port zero and malformed SRV targets before ranking results. The host fixture reproduced discovery selecting port zero on both protocols. It now chooses the next usable IMAPS target and falls back from unusable implicit-TLS submission to the advertised STARTTLS submission endpoint. All 18 Mail sync tests passed on the Mac. Microsoft OAuth2 autoconfig now requires the exact IMAPS and submission endpoint pair that Arca binds. A working pair stays on the autoconfig path. A wrong port or a mismatched submission host falls through to other discovery sources. The synthetic fixture reproduced the mismatch on the old parser and now checks the valid pair and both fallback cases. All 19 Mail sync tests passed on the Mac. Autoconfig now recognizes the exact XML type attribute with either quote style and whitespace around the equals sign. The synthetic regression reproduced the wrong host selection on the old parser and confirms both advertised TLS endpoints on the fixed parser. All 20 Mail sync tests passed on the Mac. Autoconfig now keeps a greater-than sign inside a quoted XML attribute value. The new fixture reproduced fallback to guessed hosts on the old scanner, then verified the advertised IMAP and SMTP endpoints with both quote styles. All 21 Mail sync tests passed on the Mac. All eight staged discovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The synthetic fixture used a greater-than sign inside both quoting styles and selected the advertised TLS IMAP and SMTP endpoints. Evidence is in `/private/tmp/atrium-mail-quoted-tessera/vm/gate.log`. Mail synced and shut down its overlay, removed the disposable disks after checking dependencies, and released port 24223. The next grouped batch replaced the autoconfig tag scanner with bounded XML parsing. Fixtures cover comments and character references, selecting both TLS endpoints from one provider block, and falling back when XML is malformed or declares a DTD. All 24 Mail sync tests passed on the Mac and all 11 discovery fixtures passed in one ARM64 HVF Tessera run (FreeBSD 16.0-CURRENT kernel 9f2eed03a36c). Evidence is in `/private/tmp/atrium-mail-xml-batch/vm/gate.log`. The private overlay synced and shut down cleanly, the disposable disks were removed after checking dependencies, and the coordinator was notified that port 24223 was free. JMAP discovery now requires Core and Mail capabilities and a primary account that advertises Mail. The required API, upload and download URLs must match the HTTPS origin that Arca can use for the discovered sign-in. Synthetic cases verify a valid session and IMAP autoconfig fallback for unusable account or endpoint data. On the Mac, 17 protocol tests, 26 sync tests and six engine JMAP integration cases passed. The follow-up completed all seven JMAP integration tests on the Mac and in one ARM64 HVF Tessera run with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c, replacing the interrupted bulk-import result. The staged integration test takes a prebuilt optimized parser, and the guest used the separate sync worker. It checked the exact bytes and folder of all 1,200 queued mbox messages and the progress notices at 500 and 1,000. The same suite verified a separate single-message JMAP upload and readback. Evidence is in `/private/tmp/atrium-mail-jmap-bulk/vm/gate.log`. The private guest synced and shut down, dependency-checked cleanup removed the disks, and Mail released port 24223. The round-trip follow-up passed all eight synthetic JMAP integration tests in one ARM64 HVF Tessera run with the separate sync worker and host-built optimized parser. The 1,200-message fixture uploaded in six 200-message passes and synced each pass into a separate, initially empty Mail index. All 1,200 distinct server IDs, Archive placements and full message bytes matched, all senders stayed unverified, and the upload queue drained. A further sync added no messages or downloads. The log is `/private/tmp/atrium-mail-jmap-roundtrip/vm/gate.log`. The private guest synced and shut down cleanly, its disks were removed after checking dependencies, and Mail released port 24223. The mbox importer now checks headers in bounded batches while preserving file order, progress counts and deduplication. The two host stream-splitting tests and all nine host JMAP integration tests passed, including the read-error regression. All nine staged integration cases passed in one ARM64 HVF Tessera run with the separate sync worker and optimized parser. The fixtures verified the exact 1,200-message JMAP round trip, deduplication across import batches, progress at 500 and 1,000, and retention of both complete messages when the source read failed. Evidence is in `/private/tmp/atrium-mail-mbox-batch/vm/gate.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. The mbox reader now bounds how much of each physical line it buffers and drains oversized lines through their newline. It counts the oversized message once and resumes at the next envelope separator. Four splitter cases passed on the host. The same four and all nine synthetic JMAP integration cases passed together on ARM64 HVF Tessera with FreeBSD kernel 9f2eed03a36c. The suite verified recovery after an oversized line, refusal at EOF, retention of complete messages before a read error, and byte-for-byte upload and readback of all 1,200 queued messages. Evidence is in `/private/tmp/atrium-mail-mbox-lines/vm/gate.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Repeat mbox imports skip Message-IDs already queued for the same account, including after reopening Mail and while an upload is waiting for retry. Older queue entries are indexed through the parse jail in bounded header batches without changing their order or retry state. Cancelling or clearing an entry releases its queue identity. The host passed all 31 Mail engine unit checks, 14 Mail store checks and 11 synthetic JMAP integration checks. Evidence is in `/private/tmp/atrium-mail-mbox-repeat/host-engine-final.log` and `/private/tmp/atrium-mail-mbox-repeat/host-store.log`. All 16 staged repeat-import checks passed in one ARM64 HVF Tessera run with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The run covered four splitter checks, one legacy-queue migration check and eleven synthetic JMAP integration checks. It verified account-scoped repeat-import deduplication after reopening Mail, preservation of legacy queue order and retry state, cancellation, and byte-for-byte upload and readback of all 1,200 queued messages. Evidence is in `/private/tmp/atrium-mail-mbox-repeat/vm/gate.log` and `/private/tmp/atrium-mail-mbox-repeat/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Mail now keeps an accepted upload’s Message-ID after removing the retryable row. The same account cannot queue it again during delayed or failed mailbox sync, including after a restart. The record is retired when sync indexes that Message-ID or the account is removed. The parse jail indexes legacy upload rows before they can be sent. All 57 host checks passed, including a simulated post-acceptance mailbox-sync outage, restart, account isolation, and the 1,200-message synthetic JMAP round trip. Evidence is in `/private/tmp/atrium-mail-import-accepted/host-engine.log` and `/private/tmp/atrium-mail-import-accepted/host-store.log`. All 17 staged checks passed in one ARM64 HVF Tessera run on FreeBSD kernel 9f2eed03a36c, including the outage and restart regression, legacy queue acceptance before first readback, and the byte-for-byte 1,200-message JMAP round trip. Evidence is in `/private/tmp/atrium-mail-import-accepted/vm/gate.log` and `/private/tmp/atrium-mail-import-accepted/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. For rewritten Message-IDs, JMAP imports keep the original identifier as an account-scoped alias of the Email ID returned by the upload. Sync keeps the actual server headers. Moving the object preserves the alias, and reported destruction releases it, including for an object that never synced down. The IMAP path retains the conservative acceptance record when readback uses a different Message-ID. Host Mail engine, store and sync suites passed. All 18 staged checks passed in one ARM64 HVF Tessera run on FreeBSD kernel 9f2eed03a36c. The staged worker verified restart, mailbox moves, destruction both before and after readback, the conservative acceptance fallback, and byte-for-byte upload and readback of 1,200 messages. Evidence is in `/private/tmp/atrium-mail-rewrite/vm/gate.log` and `/private/tmp/atrium-mail-rewrite/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Mail now carries the full single-message APPENDUID through the sync worker and matches readback by destination mailbox, UIDVALIDITY, and UID. A rewritten IMAP Message-ID keeps its original alias because disappearance from one mailbox can also mean a move. A missing or invalid APPENDUID retains the original Message-ID fallback. JMAP sync checks a rotating page of at most 32 imported Email IDs, respecting the server limit. Only a complete Email/get response for the configured account releases requested notFound objects and clears their local listings. The focused host checks and protocol, store, and worker suites passed. All 20 staged checks passed together on ARM64 HVF Tessera with FreeBSD kernel 9f2eed03a36c. The gate covered wrong mailbox, UIDVALIDITY and UID controls, omitted JMAP destruction, bounded recovery across restart, an invalid account response, and byte-for-byte upload and readback of all 1,200 messages. Evidence is in `/private/tmp/atrium-mail-reconcile/vm/gate.log` and `/private/tmp/atrium-mail-reconcile/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. An exact APPENDUID readback now promotes a rewritten IMAP import's original Message-ID to an account-scoped OBJECTID EMAILID or Gmail X-GM-MSGID alias without replacing the server's header. The alias survives restart and changes to mailbox, UIDVALIDITY and UID. Earlier location aliases can promote after an exact fetch. Unmatched locations remain protected when a move precedes the first readback. All 22 staged checks passed together on ARM64 HVF Tessera with FreeBSD kernel 9f2eed03a36c, including both synthetic IMAP identity variants through the staged sync worker, legacy receipt migration, and byte-for-byte upload and readback of all 1,200 JMAP messages. Evidence is in `/private/tmp/atrium-mail-objectid/vm/gate.log` and `/private/tmp/atrium-mail-objectid/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Mail now rotates one stable IMAP import object per sync through an account-wide, read-only presence check. It searches every listed selectable mailbox up to 16, including Gmail labels skipped by the ordinary walk. Release requires explicit empty exact-ID results, unchanged UIDVALIDITY, UIDNEXT and EXISTS, and matching mailbox inventories. Moves, refusals, incomplete results and over-budget accounts keep their aliases. The check is scoped to visible mailboxes. The focused host engine, parser, store and worker suites passed. All 23 staged checks passed in one ARM64 HVF Tessera run on FreeBSD kernel 9f2eed03a36c, including all IMAP presence controls through the sync worker, legacy reverse-index migration and byte-for-byte upload and readback of 1,200 JMAP messages. Evidence is in `/private/tmp/atrium-mail-imap-presence/vm/gate.log` and `/private/tmp/atrium-mail-imap-presence/vm/shutdown.log`. Mail's private guest synced and shut down cleanly and its disks were removed after checking dependencies. A different QEMU process was already listening at the final port check, and the coordinator was notified. With LIST-STATUS, Mail now covers up to 32 visible selectable IMAP mailboxes. Matching complete snapshots establish that empty mailboxes can be skipped, and nonempty mailboxes still need exact searches. An unreadable listed mailbox, a missing previously known mailbox, an incomplete STATUS reply or any changed counter retains the alias. All 24 staged checks passed together on ARM64 HVF Tessera with FreeBSD kernel 9f2eed03a36c. The 21-mailbox fixture verified two searches bracketed by two complete snapshots. The same fixture covered missing STATUS, a changed empty mailbox, unreadable or formerly visible mailboxes and a 33-mailbox early budget stop. All 1,200 synthetic JMAP messages uploaded and synced back byte for byte. Evidence is in `/private/tmp/atrium-mail-imap-multiscope/vm/gate.log` and `/private/tmp/atrium-mail-imap-multiscope/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Mail now separates the LIST-STATUS inventory budget from the exact-search budget. It can inventory up to 64 selectable mailboxes and search up to 32 nonempty ones. All 24 checks passed together on ARM64 HVF Tessera with FreeBSD kernel 9f2eed03a36c. A 64-mailbox fixture required two exact searches, and a 32-nonempty-mailbox fixture completed with 32 searches. The 65-mailbox and 33-nonempty-mailbox controls stopped before searching. The batch also covered duplicate or unlisted STATUS, existing partial-visibility controls, and byte-for-byte upload and readback of all 1,200 synthetic JMAP messages. Evidence is in `/private/tmp/atrium-mail-imap-budget/vm/gate.log` and `/private/tmp/atrium-mail-imap-budget/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after checking dependencies, and Mail released port 24223. Accounts beyond either budget retain their aliases. Mail now passes the completed IMAP mailbox list across the worker boundary and checks it against known folders in the same transaction that can retire an alias. A mailbox learned during the sweep, malformed scope, or conflicting ESEARCH beside an empty SEARCH keeps the alias. An account removed during the sweep leaves no cursor behind. All nine focused synthetic checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Three store checks covered scope at commit, account removal, and migration. Four IMAP checks used the staged sync worker and covered the late-mailbox and contradictory-search cases alongside APPENDUID, moves and scope budgets. Two JMAP checks covered bounded deletion confirmation and rewritten imports across restart and move. Evidence is in `/private/tmp/atrium-mail-imap-scope-commit/vm/gate.log` and `/private/tmp/atrium-mail-imap-scope-commit/vm/shutdown.log`. The guest synced and shut down cleanly, its private disks were removed after dependency checks, and Mail released port 24223. JMAP incremental sync now checks each change page and chained reads against the requested account, starting state, and ID coverage before applying changes. A returned Email contradicted by a destruction record rejects the page without advancing the sync state. The ID-only import check keeps aliases when the response contains competing replies. All 15 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The gate ran four protocol and eleven integration checks, including wrong-account and stale-state deletion replies, contradictory reads, duplicate import presence replies and the upload and readback of all 1,200 messages. Evidence is in `/private/tmp/atrium-mail-jmap-deletion-proof/vm/gate.log` and `/private/tmp/atrium-mail-jmap-deletion-proof/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. JMAP first sync and stale-state refresh validate the account on the mailbox inventory, initial Email state, and chained query and read. Pages require a bounded position and complete coverage of distinct query IDs. A reply that reports a queried ID missing still advances by that query slot. A valid early page may add headers. Existing placements and the previous Email cursor survive a rejected later page. A successful retry applies confirmed mailbox moves without duplicating the message. All 18 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Five protocol and thirteen integration checks covered account mismatches, incomplete query/get replies, server-clamped pages, an ID disappearing between query and read, a failed stale-state refresh followed by a successful retry, and upload/readback of all 1,200 synthetic messages. Evidence is in `/private/tmp/atrium-mail-jmap-refresh/vm/gate.log` and `/private/tmp/atrium-mail-jmap-refresh/vm/shutdown.log`. The guest synced and shut down cleanly, its private disks were removed after dependency checks, and Mail released port 24223. Direct JMAP reads for the text window and post-snooze readback now require an unambiguous reply for the requested account, a valid state, and complete coverage of the requested Email IDs. A rejected batch does not download bodies or apply placements from its reply. Explicit notFound leaves local headers in place and permits download of other verified results. A successful server-side snooze or return is reconciled by the next incremental sync if its readback is rejected. All 19 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Five protocol and fourteen integration checks covered wrong-account and malformed direct reads, no download or local writes from rejected replies, an explicit notFound followed by body retry, and incremental reconciliation after rejected snooze and return readback. Evidence is in `/private/tmp/atrium-mail-jmap-direct-reads/vm/gate.log` and `/private/tmp/atrium-mail-jmap-direct-reads/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. JMAP Email/set acknowledgments now require the correct account and complete, unambiguous results for every requested update and destruction. Mail keeps queued actions pending and skips post-snooze reads on an invalid acknowledgment. A valid mixed reply settles each queued action by operation, reverses refused optimistic actions in reverse order, and reads back only confirmed snooze updates. All 22 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and sixteen integration checks covered wrong-account, incomplete, conflicting and unrequested acknowledgments, overlapping update and destroy results, rollback of refused queued actions, and readback of confirmed snooze moves only. Evidence is in `/private/tmp/atrium-mail-jmap-set-acks/vm/gate.log` and `/private/tmp/atrium-mail-jmap-set-acks/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. JMAP uploads for import, send, and Sieve now verify account, media type, exact byte count, and blob ID. Email/import must return exactly one outcome for the expected account and creation ID. Successful import metadata is validated before the engine records the Email ID alias. A bad upload acknowledgment stops before Email/import. A bad import acknowledgment leaves the queue row and no alias, including when the server fixture did store a message. All 25 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and eighteen focused integration checks covered wrong-account, wrong-size, wrong-type and malformed upload replies, and wrong-creation-ID, missing, duplicate and conflicting import acknowledgments. The bulk test uploaded and synced back all 1,200 messages. Evidence is in `/private/tmp/atrium-mail-jmap-import-acks/vm/gate.log` and `/private/tmp/atrium-mail-jmap-import-acks/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. Queued JMAP imports now save a durable account, endpoint, mailbox, blob and Email-state precondition before Email/import. A lost or invalid acknowledgment keeps the original precondition across restart. An unchanged state allows only a replay of the same conditional request. After a state change, Mail can accept one exact newly created copy in the destination from a complete bounded change page without resending. It holds unresolved attempts even after a manual retry. First-attempt explicit refusals allow a fresh preflight. Failed legacy rows without a saved precondition need review. All 30 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and twenty-three focused integration checks covered restart recovery of a stored copy, unchanged-state replay, the delayed-original race, a rewritten copy held even after manual Retry, and fresh preflight after explicit refusal. The bulk check uploaded and synced back all 1,200 messages. Evidence is in `/private/tmp/atrium-mail-jmap-ambiguous/vm/gate.log` and `/private/tmp/atrium-mail-jmap-ambiguous/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. JMAP EmailSubmission/set now requires a unique reply for the requested account with exactly one outcome for the requested creation ID. Successful submissions validate the chained Email/import and a returned emailId against that import. Lost or invalid replies after dispatch and interrupted JMAP sends stay uncertain in the outbox and are excluded from automatic and manual resend. Previously scheduled JMAP retries without a confirmed preflight failure are held when claimed. Explicit submission refusals stop normally, and verified preflight failures retain backoff. All 32 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and twenty-six focused integration checks covered wrong-account and wrong-creation-ID acknowledgments, missing and conflicting results, duplicate replies, a wrong Email ID, reply loss after one server submission, restart holds, real handoff to the staged sync worker, and verified preflight retry and refusal controls. Evidence is in `/private/tmp/atrium-mail-jmap-submission/vm/gate.log` and `/private/tmp/atrium-mail-jmap-submission/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. The read-only JMAP submission investigation tests EmailSubmission/query and get against a synthetic server with a known Email ID. One retained record correlated by account, Email ID, identity, envelope and release time can establish pending, final or canceled submission. Per-recipient delivery uses a separate optional status. The server can age out the record while retaining the Sent copy, so an empty or ambiguous result supplies no resend permission. Current held rows have no verified server Email ID, and the probe is test-only. Production sends stay held. All 34 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and twenty-eight focused integration checks included pending, final and canceled records, an empty result after pruning or explicit refusal despite a Sent copy, wrong accounts, mismatched IDs or recipients, incomplete responses, and multiple candidates. The status probe used only query/get, and the held-send fixture ended with one original submission and one upload. Evidence is in `/private/tmp/atrium-mail-jmap-status/vm/gate.log` and `/private/tmp/atrium-mail-jmap-status/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. Mail now imports first and durably saves the verified server Email ID, account and endpoint, identity, envelope and release window before dispatch. Sync checks up to 16 held sends with saved evidence per account in a rotating batch through EmailSubmission/query and get. A unique matching pending or final record clears the outbox row as server accepted. A matching canceled record stops the send. Missing, ambiguous, mismatched and unanchored rows remain held. Reconciliation issues no upload, import or submission. All 34 staged synthetic JMAP checks passed in one private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Six protocol and twenty-eight integration checks verified the durable Email ID at dispatch, lost replies across restart, pending/final/canceled outcomes, Bcc, and held rows with missing or conflicting proof. The recovery cases made one upload, one import and one submission each. The suite's expected diagnostics interrupted one inline ok marker. A separate check reconciled all 34 named results from the original run. Evidence is in `/private/tmp/atrium-mail-jmap-reconcile-send/vm/gate.log` and `/private/tmp/atrium-mail-jmap-reconcile-send/vm/shutdown.log`. The private guest synced and shut down cleanly, its disposable disks were removed after dependency checks, and Mail released port 24223. Mail’s JMAP sidebar has a Send status view with Awaiting confirmation, Canceled by server, and Accepted for sending. Held sends say the message may already have been sent and offer no Retry action. The view refreshes when read-only reconciliation resolves a hold, retains up to 24 accepted subjects, and clears an account’s status history on removal. One coordinated ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c passed all 54 checks: 20 Mail window, 28 synthetic JMAP integration and six protocol. The Pergola window test clicked Send status, checked exact wording and theme colors in light and dark, and verified an in-place held-to-accepted update. See `/private/tmp/atrium-mail-send-status-ui/vm/gate.log` and `/private/tmp/atrium-mail-send-status-ui/vm/shutdown.log`. Mail shut down cleanly, removed its disposable disks, and released port 24223. Mail now keeps the latest 24 accepted JMAP sends in confirmation order, including after reopening the same store. On one coordinated ARM64 HVF Tessera run with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c, all 55 checks passed (29 synthetic JMAP integrations, 20 Mail windows and six JMAP protocol checks). The 25th confirmation evicted the oldest entry. Read-only reconciliation then put the previously held send at the top, evicted the next oldest, and issued no additional upload, import or submission. Reopening the index preserved the exact ordered 24 and reopening the Mail window showed the persisted accepted rows. See `/private/tmp/atrium-mail-jmap-history/vm/gate.log` and `/private/tmp/atrium-mail-jmap-history/vm/shutdown.log`. Mail shut down cleanly, removed its private disks and released port 24223. Late JMAP success replies after Remove Account now skip both acceptance history and outgoing-recipient bookkeeping. The synthetic regression passes for both direct submission and read-only reconciliation, and checks that the remaining account retains all 24 of its entries. All 30 grouped host JMAP checks passed. Evidence is in `/private/tmp/atrium-mail-jmap-removed-account/host-jmap.log`. The coordinated ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c passed all 56 staged checks (30 JMAP integration, 20 Mail window and six JMAP protocol). The account-removal regression verified that late direct acknowledgments and read-only confirmations neither restored the removed account’s history nor displaced any of the other account’s 24 entries. Mail synced and shut down its private overlay cleanly, removed its disposable disks and released port 24223. Evidence is in `/private/tmp/atrium-mail-jmap-removed-account/vm/gate.log` and `/private/tmp/atrium-mail-jmap-removed-account/vm/shutdown.log`. Batch 2 keeps failed JMAP imports without a saved precondition on hold when Try again is pressed, and counts only rows actually queued for another pass. The synthetic store reopens with both an exhausted legacy import and one below the retry limit. Repeated retry leaves both held and preserves the existing server copy, while an explicitly refused import can be queued and uploaded. All 31 grouped host JMAP checks passed. Evidence is in `/private/tmp/atrium-mail-jmap-legacy-import/host-jmap.log`. Batch 2 passed all 57 staged checks (31 JMAP integration, 20 Mail window and six JMAP protocol) in one coordinated ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Both legacy rows stayed held across reopen and repeated Try again, and the explicit-refusal control uploaded exactly once. Mail synced and shut down the private overlay cleanly, removed its disposable disks and released port 24223. Evidence is in `/private/tmp/atrium-mail-jmap-legacy-import/vm/gate.log` and `/private/tmp/atrium-mail-jmap-legacy-import/vm/shutdown.log`. Batch 3 reviewed the IMAP server evidence required for account-wide absence (§6.5). A negative visible-scope sweep, MULTISEARCH, and a special-use All mailbox each need separate evidence for unseen destinations. The deployment check requires a dedicated IMAP test account, an operator who can verify all move destinations and supply a full-scope stable-object lookup or a destruction record, and authorization to create the synthetic hidden-move and deletion controls. No deployment or operator evidence is available yet. Next: use the two controls once a suitable server and operator are available, and keep account-wide absence unresolved if the evidence has gaps. Provider trust stays disabled and live account tests wait for a dedicated test account. All 13 staged discovery tests passed in one ARM64 HVF Tessera run with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. Evidence is in `/private/tmp/atrium-mail-jmap-discovery/vm/gate.log`. Mail synced and shut down the private overlay, removed its disposable disks after checking dependencies, and released port 24223. All seven staged discovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The XML fixture selected the expected IMAP and SMTP endpoints with both quote styles and whitespace around the equals sign, without mistaking a different attribute for type. Evidence is in `/private/tmp/atrium-mail-xml-tessera/vm/gate.log`. Mail synced and shut down the private overlay, removed its disks after checking dependencies, and released port 24223. All six staged discovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The synthetic Microsoft fixture kept the supported pair on the autoconfig path and fell back to the Microsoft preset separately for a wrong IMAP port and a mismatched SMTP host. No live account was used. Evidence is in `/private/tmp/atrium-mail-microsoft-tessera/vm/gate.log`. Mail shut down the private overlay cleanly, removed its disposable disks after checking for dependencies, and released port 24223. All five staged discovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The synthetic SRV fixture selected the usable IMAPS endpoint and the advertised STARTTLS submission fallback after discarding port zero and malformed targets. Evidence is in `/private/tmp/atrium-mail-srv-tessera/vm/gate.log`. Mail shut down the private overlay cleanly, removed its disposable disks, and released port 24223. All three staged autodiscovery tests passed on ARM64 HVF Tessera with FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The lookup fixture matched the complete encoded query for the synthetic plus-tagged address and returned the expected IMAP host. The test used no live account. Evidence is in `/private/tmp/atrium-mail-autoconfig-tessera/vm/gate.log`. The private guest synced and shut down cleanly, its disposable disks were removed, and Mail released port 24223. Recommended setup is a dedicated mailbox on the intended Work deployment. If Work uses Exchange Online, use its normal inbound route, Mail’s intended IMAP access, and an Exchange admin who can export Message Trace. Use an existing organization-operated outbound test relay on a separate controlled sender domain for the SMTP controls. Waiting for the receiving provider or tenant, a dedicated test Inbox with IMAP or JMAP read access and a separate authenticated writer, the enabled ingress and mailbox-write paths, and a receiving operator who can confirm the trusted authserv-id and provide message traces. Also waiting for an authorized external sender on a controlled domain that can provide an SPF-aligned, DKIM-independent DMARC pass, support the approved ingress negative control, and retain the SMTP outcome. No approved test tenant, mailbox, or external relay arrangements are available. Live qualification is blocked until a deployment and authorized access are available. No live attempts or tenant evidence have been recorded. The local evidence worksheet is `/private/tmp/atrium-mail-live-check/evidence/qualification.md`. Once the operator details are available, use the [live SMTP and mailbox-write runbook](guide/mail-provider-trust-check.md) to record the approved paths, run the §7 controls, and capture correlated evidence for each case. Batch 4 stays deferred until a dedicated account and operators are available. Batch 5 was checked against the current service interfaces. Wire receiving Autocrypt gossip together with PGP/MIME decryption once Arca can decrypt with the persona’s OpenPGP key. Add outgoing signing when Arca offers OpenPGP signing. Arca now has a persona-bound RSA-OAEP SHA-256 content-key operation for signed Mail and trusted-UI import/forget operations for RSA PKCS#8 keys (arca.md §9.2). All 113 Arca host checks passed, including Work and Personal isolation, denial across users and publishers, lock/unlock, malformed ciphertext, key removal and persona erasure. The Arca courier, Arca UI and Sigillum test targets check on FreeBSD ARM64. All 15 staged native and launch-registry socket checks passed in one coordinated ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The operation used FreeBSD base OpenSSL with the locked allocator and verified signed Mail’s launch persona, lock state, and removal of the Work key while Personal kept access to its own copy. The private guest synced and shut down cleanly, its disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-arca-smime/vm/gate.log` and `/private/tmp/atrium-arca-smime/vm/shutdown.log`. Mail’s reader now uses Arca for provisioned keys matching a known certificate and the fixed RSA-OAEP SHA-256/MGF1-SHA-256 CMS profile. The parse worker verifies the label, cipher, key length and recipient. Mail resolves the public-key fingerprint from its known certificate and uses its own Arca connection. All 24 host CMS, parse-worker and Arca reply checks passed. All 59 staged checks passed on one private ARM64 HVF Tessera overlay. The Work reader used the real Arca socket, showed the locked state, and opened the synthetic OAEP message after unlock. The legacy control stayed closed without an Arca request. The private overlay synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-mail-smime-oaep/vm/gate.log` and `/private/tmp/atrium-mail-smime-oaep/vm/shutdown.log`. The trusted `arca-ui smime-import` operator tool now provisions a paired DER leaf certificate and PKCS#8 key from bounded read-only files. It prints only a public fingerprint and has a matching forget command. Arca checks that the pair matches and gives signed Mail only public certificates for its launch persona. Mail filters them to the account identities, so a prior signed message is unnecessary. All 114 Arca host checks passed. Limen now binds a read-only nested picker to an attached S/MIME provisioning sheet for the signed Mail launch and routes the selected descriptor only to the trusted Arca UI connection. Mail can receive only a typed public outcome. The 48-check Limen host serial run passed, including the Work scope, policy refusals, private FD route and teardown on hide. All 111 synthetic checks passed on one coordinated private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. This includes 61 provisioning checks and 50 Limen checks, including the FreeBSD-only sealed-PDF print-sheet control omitted from the original count. The full rerun after correcting that count recorded 111 named passes and both completion markers. The picker check verified that only trusted Arca received the private descriptor, that it used the signed Mail launch persona, and that hiding the outer sheet tore down the picker. The guest synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-mail-smime-picker/vm/gate.log`, `vm/gate-first-attempt.log`, `vm/boot-mail-smime-picker.log` and `vm/shutdown.log` under that run directory. Mail Settings now opens Arca’s **Add S/MIME identity** sheet. Two read-only Scrinium picks reach only Arca, which checks the signed launch’s persona again at confirmation and uses the existing pair validator. Fresco’s nested slot is modal and clears with the outer sheet. Limen’s 48 host checks passed. All 56 named native checks passed on one coordinated private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c. The real headless Fresco, Limen, Arca and Scrinium services also passed the Work provisioning and Personal isolation checks with a synthetic Mail launch registry. The probe saw no descriptor or stored certificate before explicit approval, then saw one matching public certificate in Work and zero in Personal. Arca rejected the initial synthetic CA fixture. The success check used the repository leaf pair and an unprivileged arcad with the inherited memory-lock limit, since the test launcher’s 256 KiB limit prevented OpenSSL from using Arca’s locked allocator. The unrelated Settings retry test now seeds a confirmed JMAP refusal so the legacy hold rule is covered by its own tests. The guest synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-mail-smime-ui/vm/verified.log` and `shutdown.log` in the same directory. The installed graphical S/MIME check passed on one coordinated private Tessera ARM64 HVF overlay. Opifex and Portcullis verified the manifest signature under a disposable publisher. The harness verified the staged binary against the installed entry; this fixture did not use a signed content index. Portcullis registered distinct Work and default Personal jails. The real Work Settings button opened Arca’s sheet, both Scrinium picks stayed in Work, and Arca provisioned the synthetic identity after confirmation. The in-jail Work probe went from zero to one matching public certificate and Personal returned zero. arcad was jailed at UID 65020 with both IP stacks disabled, allow.mlock enabled and an unlimited locked-memory limit. The reruns corrected the guest devfs setup, clicked after Settings rendered, and used the implicit Personal launch. The guest synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Logs and the Work success screenshot are at `/private/tmp/atrium-mail-smime-installed/vm/verified.log`, `shutdown.log` and `work.png` in the same directory. Legacy RSA compatibility reviewed in [Mail §10.1](spec/mail.md#legacy-rsa-key-transport-with-arca) and [Arca §9.2](spec/arca.md#92-mail-smime-content-key-unwrap). Mail can already write RSAES-PKCS1-v1_5 envelopes, while Arca opens only the fixed OAEP profile, so some Sent copies are affected too. Keep legacy receiving disabled. The current variable-length unwrap reply cannot be reused for legacy. The local FreeBSD headers expose default-provider implicit rejection, but the jailed runtime and the complete failure behavior are unverified. All seven existing mail-smime host checks passed. The receive-only design is recorded in [Mail §10.1](spec/mail.md#legacy-rsa-key-transport-with-arca) and [Arca §9.2.1](spec/arca.md#921-proposed-legacy-smime-receive-operation). It requires a trusted explicit local open bound to immutable ciphertext, a separate purpose-bound key, a single local failure outcome, and distinct routing with no OAEP fallback. It remains disabled. A test-only prototype uses a separate, non-default Cargo feature. It validates CMS routing, exercises the native OpenSSL default provider with implicit rejection and a fixed-size candidate, and returns one closed outcome. The in-process approval, enrollment and worker adapters check one-use approval, immutable input and launch binding, key-purpose separation in both directions, and Work/Personal isolation. Mail exposes no production action or IPC route for it. All 14 grouped host checks passed and the default Arca and S/MIME paths were checked independently. All 14 staged checks passed in one coordinated private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with base OpenSSL 3.5.9. The prototype used the native default provider with implicit rejection and passed one-use approval, single failure outcome, no OAEP fallback, separate key purposes and Work/Personal isolation. The approval, enrollment and worker adapters ran in-process. The guest synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-mail-legacy-proto/vm/gate.log` and `shutdown.log` in the same directory. The disabled integration build now wires a real Limen/Fresco approval sheet and a networkless Portcullis worker that checks its jail and enters Capsicum. The trusted fixture owns the private connection and exposes only an outcome to its synthetic Mail parent. Legacy keys use a separate persistent Arca recipient and kind. The host test verified that OAEP and legacy enrollment reject reuse in both directions across personas, including after reopening the store. The fixture uses compiled synthetic mail, a synthetic launch registry and a separate persistent Arca test store. Ordinary Mail and arcad have no legacy dispatch. Host checks passed for Arca storage (17), the S/MIME suite (7), and Limen (49). All 15 staged native checks (7 Arca, 3 Mail S/MIME unit, 5 interop) and all three Limen/Fresco sheet scenarios passed in one coordinated private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with base OpenSSL 3.5.9. Work cancellation started no reader, approved Work opened the preview through the signed jailed worker, and approved Personal received the generic closed outcome. Persistent key separation passed across store reopen. Portcullis logged a broken pipe during teardown of each approved synthetic worker call, after the fixture received its worker outcome. The guest synced and shut down cleanly, its disposable disks were removed, and port 24223 was released. Evidence is in `/private/tmp/atrium-legacy-integration/vm/` (`gate.log`, `environment.log`, `shutdown.log`, `boot-mail-legacy-integration.log`). The teardown fix holds the Portcullis launch socket through its exit reply on both open and refusal, and the worker exits cleanly if the broker closes before sending a candidate. The next gate uses a content-signed Mail bundle, Portcullis’s real Work and Personal launch registry, the Fresco approval sheet, and the jailed arcad service’s trusted-UI dispatch with a fixture-only override. It uses one fixed synthetic message and a fresh synthetic Work key. The host Arca default suite (13) and synthetic integration suite (3) passed. All 17 native checks (9 Arca, 3 Mail S/MIME unit, 5 interop) and all three signed Mail sheet scenarios passed on one coordinated private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with base OpenSSL 3.5.9. The first phase passed the native checks and stopped when jaild refused the synthetic service environment key. The gate now adds it exclusively to the disposable policy, and the sheet phase resumed in the same guest. Arca denied a direct request from signed Mail. Work cancellation started no reader, approved Work opened the fixture, and approved Personal received the generic refusal. The Arca audit confirmed the two trusted-UI dispatches. Both approved worker calls exited with status 0, left no reader jail, and produced no Portcullis broken pipe or caller hangup. The sheet runner printed its final success marker and exit-trap evidence before the SSH session closed during shutdown. The guest synced and shut down cleanly, its disposable disks were removed, and the coordinator was notified that port 24223 was free. Evidence is in `/private/tmp/atrium-legacy-signed/vm/` (`gate-initial.log`, `gate-sheets.log`, `environment.log` and `shutdown.log`). The signed gate exercised a fixed synthetic message and key. Reviewed [legacy failure observability](spec/arca.md#failure-observability-review) and the [Mail reader boundary](spec/mail.md#legacy-rsa-key-transport-with-arca). Received mail cannot reach the disabled legacy operation. The signed fixture forwards one refusal outcome, while completion timing, sheet loss, trusted teardown status and shared Arca lock contention remain observable locally. All nine Arca S/MIME host checks passed after the review. Whole-path cryptographic timing remains unverified. The ordinary reader can queue a Seen update independently of decryption. In the disabled signed fixture, Arca reserves one pending approval and looks up the scoped key under its shared state lock. Worker I/O and private-key use now run outside that lock. Lock and re-unlock, a trusted sheet disconnect, or loss of the signed launch binding revokes the in-flight read. The signed Mail gate seeds the same encrypted fixture unread and asserts that cancellation, approved Work open and Personal refusal leave it unread with no queued mailbox writes. The 12 Arca S/MIME host tests passed, including three deterministic mid-read revocation cases over synthetic worker sockets. All 21 native checks and three signed Mail sheet scenarios passed in one private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with OpenSSL 3.5.9. The native checks verified mid-read revocation on lock and re-unlock, trusted UI disconnect and launch registry change, plus a positive control that detects a Seen change. Work cancellation started no worker. The original approved Work attempt exposed a zero-duration Fresco socket timeout in the fixture. The UI now uses Fresco’s nonblocking event API. The two approval scenarios resumed with the rebuilt fixture on the same guest. Work opened, Personal received the generic refusal, and both workers exited cleanly. All three outcomes preserved unread state and queued no writes. Evidence is in `/private/tmp/atrium-legacy-revoke/vm/` (`gate-initial.log`, `gate-sheets.log`, `poll-fix.sha256`, `environment.log` and `shutdown.log`). The private overlay synced and shut down, its disks were removed, and port 24223 was released. The disabled signed fixture now binds one reserved approval to the selected local account ID, message ID and SHA-256 of the exact stored RFC 5322 bytes. Limen accepts one selection before attachment. The trusted sheet reserves the tuple before the Fresco press, and Arca accepts one matching redemption on that connection. Selection changes, replay, teardown and revocation fail closed. The Arca host suite (15) and Limen selection check passed. All 26 native checks and three signed Mail sheet scenarios passed in one coordinated private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c and OpenSSL 3.5.9. The native checks rejected account, message and digest changes and replay. In the signed gate, Work cancellation started no worker, approved Work opened the fixture, and approved Personal returned the generic refusal. All three kept the message unread and queued no mailbox writes. The two approved workers exited cleanly. The fixture-only timing check took five samples per arm at Arca’s trusted socket. Admission refusal was 526–950 µs (median 732 µs), and Personal key lookup refusal after a simulated worker handshake was 3,720–7,582 µs (median 3,922 µs). The ranges separated these two operational stages in this run. Fresco, Portcullis startup and cryptographic failure timing are outside this measurement. The guest printed all pass markers and exit-trap evidence before the host SSH command ended on shutdown. The log assertions were checked independently. The overlay shut down cleanly, its disks were removed, and port 24223 was released to the coordinator. Evidence is in `/private/tmp/atrium-legacy-binding/vm/` (`gate.log`, `timing.log`, `environment.log` and `shutdown.log`). The disabled signed preview now sends the exact selected RFC 5322 blob with its account ID, message ID and digest. Limen accepts one bounded snapshot, and Arca rehashes and reserves that byte copy on the one-use approval connection. After approval the networkless Capsicum worker parses the reserved MIME through Mail’s parser and reports the processed digest before key use. The gate accepts only two allowlisted synthetic messages and a disposable account. The 16 Arca host checks, the MIME extraction check and the Limen selection check passed. All 28 native checks, three signed sheet scenarios, and six alternating Personal timing trials passed in one coordinated private ARM64 HVF Tessera overlay on FreeBSD 16.0-CURRENT with OpenSSL 3.5.9. Work cancellation started no worker, approved Work opened the selected received fixture, and approved Personal returned the generic refusal. Each timed outcome refused, kept both messages unread, and queued no mailbox writes. Guest witnesses identified the selected message and clean worker exit in all six trials. The combined selection-to-attachment and approval-to-dismissal ranges were 123.9–330.0 ms for missing enrollment (median 212.7 ms) and 120.6–276.4 ms for unsupported MIME (median 134.7 ms), three trials per case. The ranges overlap and the limited operational samples establish no equivalence or cryptographic timing result. The guest printed all success markers and its exit evidence, but its timeout wrapper held SSH open. Mail verified the log independently. The guest script now emits its own completion status from its exit trap, verified locally for both success and failure. The overlay synced and shut down cleanly, the private disks were removed, and the coordinator was notified that port 24223 was free. Evidence is under `/private/tmp/atrium-legacy-received/vm/` (`gate.log`, `whole-path-timing.log`, `timing-trial-witnesses.log`, `environment.log` and `shutdown.log`). The [account enrollment and received-message review](spec/arca.md#account-enrollment-and-received-message-review) found that the fixture binds the approval to exact bytes, but the key lookup is only scoped by user, persona, publisher and certificate. Portcullis attests no sending or receiving account. The production design requires an Arca-validated enrollment for each account instance, explicit trusted provisioning, a dedicated forget route, and revocation on removal or identity changes. The disabled native account gate adds four checks for two accounts with distinct keys in one persona, an explicitly enrolled alias, changed identity before key use, forget and re-addition across store reopen, and revocation during a pending read. It uses real sealed Arca rows and native RSA on synthetic inputs, with direct test approval and a synthetic worker socket peer. The existing signed Mail fixture remains the separate one-account regression lane. All 32 native checks, three signed Mail regression scenarios and six synthetic timing trials passed in one coordinated private ARM64 HVF Tessera run. The four native account checks verified distinct keys in one Work persona, alias isolation, rejection after account identity changes, stale handles across removal and re-addition after store reopen, and cancellation of a pending worker read on removal. The signed lane used the existing one-account fixture. Both timed failures kept messages unread and queued no writes. The whole-path ranges overlapped (three trials per case): missing enrollment 104.8–118.3 ms (median 106.6 ms), unsupported MIME 99.5–160.4 ms (median 126.5 ms). These are fixture measurements and establish no timing equivalence. The guest reported exit status 0. The overlay synced and shut down cleanly, its disposable disks were removed, and port 24223 was released to the coordinator. Evidence is in `/private/tmp/atrium-legacy-account/vm/` (`gate.log`, `whole-path-timing.log`, `timing-trial-witnesses.log`, `environment.log` and `shutdown.log`). The disabled signed fixture now connects explicit enrollment and forgetting of its fixed Work key to Mail Settings, the Fresco approval sheet and jailed Arca. Opening a fixture no longer enrolls a key. Arca checks the reserved sealed enrollment before key release and publication, and forgetting it revokes pending approval. All 21 host Arca S/MIME checks passed, including Work-only management, cancellation, action binding and a new sealed item ID after re-enrollment. The FreeBSD ARM64 bundle stages 33 native checks, 12 signed sheet scenarios and six synthetic timing trials. It covers cancellation, refusal before enrollment and after forgetting, re-enrollment, Personal isolation, clean worker teardown, unread flags and no queued mailbox writes. All 33 native checks, 12 signed sheet scenarios and six timing trials passed on one coordinated private ARM64 HVF Tessera overlay running FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with OpenSSL 3.5.9. The initial run passed all native checks. The signed fixture refused the staged 32-character nonce. The signed phase resumed on the same guest with a 48-character nonce, and the runner now rejects malformed nonces before setup. Signed Work could preview only while enrolled, cancelled enrollment and forgetting had no effect, and approved forgetting and re-enrollment changed preview access as expected. Personal remained isolated. Each scenario preserved unread flags and queued no writes. Management and cancellation started no worker. Each attempted open had a clean worker exit and left no reader jail. In three trials per arm, the whole-path operational timings overlapped (missing enrollment 162.5–244.0 ms, median 173.9 ms; unsupported MIME 126.2–262.9 ms, median 144.3 ms). These measurements establish no timing equivalence. The guest synced and shut down cleanly, private disks were removed, and the coordinator was notified that port 24223 was free. Evidence is under `/private/tmp/atrium-legacy-lifecycle/vm/` (`gate-initial.log`, `gate-sheets.log`, `scenario-witnesses.log`, `arca-dispatch.log`, `whole-path-timing.log` and `shutdown.log`). The account-authority review in [Arca §9.2.1](spec/arca.md#account-enrollment-and-received-message-review) and [Mail §10.1](spec/mail.md#legacy-rsa-key-transport-with-arca) traces current credentials, local removal and persona destruction. It specifies a JMAP-first proof via a signed worker, account-bound receipts for fetched bytes, and durable revocation before account or persona cleanup. The disabled native prototype now checks synthetic Session and Email/get replies, a one-use challenge and credential generation, and signed receipts for exact downloaded bytes. Its filesystem revocation markers survive injected cleanup failure and reopen. Four new checks cover stale proof, account, Email and blob substitutions, receipt and persona isolation, account removal retry, and account or persona recreation. All 25 Arca S/MIME host checks passed. One ARM64 Tessera bundle stages 37 native checks, the existing 12 signed fixed-account sheet scenarios and six timing trials, in `/private/tmp/atrium-legacy-jmap/`. The new cases model the worker and authenticated transport in process and exercise filesystem markers. The signed sheet scenarios remain the fixed-account regression lane. All 37 native checks, 12 signed fixed-account scenarios and six timing trials passed in one coordinated private ARM64 HVF Tessera run on FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with OpenSSL 3.5.9. The four new native checks verified account and message binding, and account and persona revocation after injected cleanup failure and reopen. Signed Work remained usable only while enrolled. Personal remained isolated. All 18 signed and timing witnesses preserved unread flags and queued no mailbox writes. Approved opens and refusals had clean worker exits and left no reader jails. The three-trial ranges were 159.5–180.6 ms for missing enrollment and 124.5–138.2 ms for unsupported MIME. These operational fixture timings do not establish cryptographic timing behavior. The private guest synced and shut down cleanly, the disposable disks were removed, and the coordinator was notified that port 24223 was free. Evidence is in `/private/tmp/atrium-legacy-jmap/vm/` (`gate.log`, `jmap-proof-witnesses.log`, `scenario-witnesses.log`, `whole-path-timing.log`, `arca-dispatch.log` and `shutdown.log`). The optional signed JMAP fixture now stages a dedicated Portcullis worker and inherited private Arca channel. The disposable HTTPS service runs on the worker jail's loopback with a synthetic CA. Arca stays networkless and verifies the Work launch, challenge, account, message and exact bytes before issuing and checking an ephemeral receipt. The 25 host Arca S/MIME checks and the host HTTPS test passed. The HTTPS test exercised the proper account, a substituted account response and TLS hostname failure. FreeBSD ARM64 builds of the daemon, worker and native test suite succeeded. The bundle in `/private/tmp/atrium-legacy-jmap-worker/` stages one Tessera run with 37 native checks, the 12 prior signed sheets and six timing trials, plus five signed JMAP proof checks: receipt and altered-byte binding, wrong-account refusal, TLS-name refusal, direct Mail denial and Personal denial. All 37 native checks, 12 signed Mail scenarios, six timing trials and five signed JMAP checks passed on one coordinated private ARM64 HVF Tessera overlay running FreeBSD 16.0-CURRENT kernel 9f2eed03a36c with OpenSSL 3.5.9. Portcullis verified the worker package, applied the system manifest grant and launched three loopback-only worker instances for networkless Arca. The trusted Work probe received the receipt witness for the exact fetched bytes. The substituted account and wrong TLS name were refused. An unprivileged probe under the signed Work app's jail UID and a trusted-UI probe for Personal were denied. No JMAP worker jail remained. The 18 signed sheet and timing witnesses preserved unread flags and queued no writes. The first phase passed the native and signed sheet cases, then stopped when the direct-denial probe tried to lock its public reply in the Mail jail. The corrected bounded reader ran from that jail's temporary disk under the signed app UID. One missed timing approval was retried on the same guest. The guest synced and shut down cleanly, the private disks were removed, and the coordinator was notified that port 24223 was free. Evidence is in `~/atrium-vm/evidence/mail/vm/` (`gate-initial.log`, `gate-resumed.log`, `gate-timing.log`, `signed-jmap-witnesses.log`, `scenario-witnesses.log`, `arca-dispatch.log`, `whole-path-timing.log` and `shutdown.log`). 2026-11-24: Arca now seals the approved synthetic JMAP account and its receipt-signing key as one while-unlocked row in the synthetic store, with the `legacy-jmap-fences` ledger beside it (arca.md "Sealed synthetic account"). Revocation fences before cleanup, a failed cleanup is resumed on the next request, receipts from before a restart still verify, and re-enrolling the same mailbox gets a new instance and key. Four new native tests pass on the host with the whole arcad suite, and the FreeBSD x86_64 check of the `legacy-jmap-worker` build passed. The signed guest check kills arcad, lets the supervisor restart it, expects the same authority tag, revokes (idempotent, no worker launch), restarts again and expects a new tag. It passed on the private ARM64 HVF Tessera overlay at 3d4a85103 (gate fixes: 30 arcad smime tests, notify and arca-courier socket dirs, fonts staged from the repo into `$d/fonts`): tag 6639a0b43419bae7 kept across a crash, revoke 1 then 0, new tag c4ada4a29e6571c2 after re-enrolling, 12 worker launches, one 0600 account fence, 42 unit tests, guest shut down and disks removed. Evidence on the Mac in `~/atrium-vm/evidence/mail/vm-2026-11-24/attempt4/`. `PERSONA_DESTROY` now fences the persona's synthetic accounts before erasing its groups (native test with a positive control). 2026-11-25: both Portcullis-launch gates (signed legacy and installed S/MIME) pass on J2 with jaild 483276d7 (evidence on the Mac in `~/atrium-vm/evidence/mail/vm-2026-11-25-j2/rerun/`); the first run found the J1 single-file mount regression, fixed in d6d0346aa. The linked synthetic Work account now uses normal Settings removal and a persisted, instance-specific Arca acknowledgment and cleanup retry ([Arca as built](arca.md#removing-the-linked-synthetic-work-account)). The updated signed guest gate awaits a VM run. The HTTPS service still shares the worker jail for this fixture. A separately deployed service, production Arca lifecycle, IMAP proof, aliases and arbitrary received-message support remain open. Legacy receiving and provider trust remain disabled. Live tests stay deferred until a dedicated test account is available. After Pergola emits CLASS_AX, verify that the palette publishes row names with focus and selection. Big-file links wait for a share-link service. Opt-in local thread summaries wait for an on-device model service.

**Waiting on.** Live Microsoft sign-in awaits app registration and a dedicated test account. Provider trust stays disabled pending separate review of live delivery evidence

## 17. Decisions, with recommendations

| # | question | recommendation |
|---|---|---|
| D1 | Which experience ideas (§0) go into the first release | E1–E9 (E6 off by default, E7 without share links, E11 invites only); E10, E12, E13 and cards later |
| D2 | How Mail authenticates to IMAP/SMTP | A new Arca **mail courier** that logs in and relays the session (§5.2), so the password never reaches Mail. The alternative, app-held (arca.md §4.3), is simpler but makes the mail password the weakest-held secret on the machine |
| D3 | Protocols | IMAP + SMTP submission and JMAP. No POP3, no Exchange ActiveSync/EWS; Microsoft 365 over IMAP + OAuth; revisit Microsoft Graph only if Microsoft turns IMAP off |
| D4 | Google and Microsoft OAuth | Register an Atrium client with Microsoft now; start Google's verification for the mail scope (yearly security assessment) but don't wait for it: Gmail works with an app password meanwhile |
| D5 | Remote pictures | Off by default; load per message or "always for this sender" (DMARC-passing only); fetched once through Nuntius with no cookies or referrer and kept; hidden pixels never. Through a Crypta tunnel only if the person turns that on |
| D6 | Opening links from mail | Every link shows the link bar with the real destination, and the press there opens it. Not one-press for known senders in v1, since the bar is also what makes the press Mail's |
| D7 | Encryption | S/MIME in v1 (Sigillum tokens and Arca certificates already exist); OpenPGP later with `rpgp`, not Sequoia (LGPL) |
| D8 | Contacts and calendar | Mail keeps a small per-persona address book and answers invites by mail; Contacts (CardDAV) and Calendar (CalDAV) are separate apps and specs later |
