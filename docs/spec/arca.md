# Arca — the system secret store

*Proposed 2026-11-05 at the user's request; §12's recommendations accepted the same day: "it should be in some core area which apps like
navigator can access... keeping it safe and secure and when sharing ensuring it goes only to
the intended recipient, while avoiding common malicious attacks." Nothing here is built. The
name is a proposal (Latin* arca*: strongbox).*

**Arca** is one system service that holds every secret a user has: keys, passwords, tokens,
cookies and API keys. Every app reaches it through the same API, and the Navigator is one
client among many. It replaces two things that were heading towards separate designs:

- **The keychain inside `vestibulumd`** ([vestibulum.md](vestibulum.md) §3, §5, §7.2).
  Vestibulum keeps login, lock, user verification and the root key. The items move to Arca.
- **The Navigator's "credential vault"** ([threat model](atrium-navigator-threat-model.md)
  §6). Its rules become Arca's web profile (§8 here), and its "per-origin fetcher" becomes
  Arca's courier (§5).

[Loculus](loculus.md) stays separate. It holds data the user *shares with* an app (addresses,
profiles). Arca holds data that is *kept from* the app. Loculus's master key is an Arca item.

Mail's Microsoft first-screen gate uses `MAIL_SIGN_IN` and
`W_MAIL_SIGN_IN` to pass a same-user, one-use authorization URL to the
signed Navigator broker while Arca retains the PKCE verifier. Mail and Navigator
use bounded app replies for 16-byte tickets, four-byte forget counts and the
authorization URL. Ordinary app jails can read these without memory-lock
privileges. Secret-bearing Arca replies still require locked memory.
[Development configuration and gate](navigator-islands.md#development-registration-and-mails-first-screen).

The local Mail callback binds the pending session to the Mail account
address and user at creation. Only the Microsoft HTTPS courier for the
ticket’s cookie partition may request the token POST body and submit its
refresh grant. Arca validates the registered redirect and state before
issuing that body once. It stores two endpoint-bound items in the signed Mail publisher’s app
persona. The IMAP item holds the grant and the submission item refers to it.
For accounts created before rotation support, Arca links the two items
before the first refresh only if both have the correct endpoint, owner,
account name and identical grant bytes. The same user’s Mail app
receives the two 16-byte item references through `MAIL_SIGN_IN_RESULT`.

Arca admits one in-flight refresh per account. Only Mail’s courier for
the exact token endpoint can finish that exchange. Arca saves a rotated
refresh token before issuing a one-use login handle bound to the user,
persona and mail endpoint. A mail courier can redeem it for the access
token after TLS. Vault lock discards outstanding exchanges and handles.

For a revoked Microsoft grant, signed Mail submits both existing references and the
stored address with `MAIL_REAUTH`. Arca checks the persona, endpoint binding, linked
grant owner and address, and records the owner version in the PKCE session. At redemption
it repeats the checks, rejects a changed version, updates the owner in place, discards
outstanding refresh leases for it and returns the original references.

Signed Mail can discard its own pending sign-in using `MAIL_SIGN_IN_CANCEL` and
the 16-byte ticket. Arca removes that session and its verifier. Account data
and the stored endpoint references survive cancellation. A completed exchange
cannot be undone by a late cancel.

## 1. The three promises

1. **Use without read.** Wherever the protocol allows, a secret is *used* for the app
   (sign, decrypt, attach) and never *given* to it. A fully compromised app gets the
   effect of the secret while it runs, and never the secret itself.
2. **Only the intended recipient.** Every secret is bound, when it is created, to the one
   party that may receive it: a network endpoint, an app or the user's own eyes. Arca
   releases it only to that party, **as the system verified it**, never as the request
   claims it.
3. **Useless at rest.** On disk, a secret can be read only after the user unlocks, and
   only on this machine where hardware allows.

Everything below is how those three hold up against real attacks.

## 2. What Arca holds

Secrets come in two shapes, and the shape decides how they can be handed over.

| shape | examples | how it is used | can the holder be kept from reading it? |
|---|---|---|---|
| **key** | passkeys, per-service keypairs ([insula.md](insula.md) §13.3), SSH keys, signing keys, TLS client-certificate keys, device-bound session (DBSC) keys, push keys, the Loculus master key | Arca signs, decrypts or derives on request | **yes, always.** The private half never leaves Arca, or the TPM where one exists |
| **bearer** | passwords, cookies, OAuth access and refresh tokens, API keys, HTTP auth | whoever presents it is believed | **only if Arca does the presenting.** That is the courier (§5) |

Bearer secrets are the hard case. Whoever holds one *is* the user to the service that
accepts it. So the design goal for bearer secrets is that they travel only on a connection
Arca controls, and reach no app's memory unless the user agrees to that weaker class (§4.3).

Each item records:

| field | meaning |
|---|---|
| owner | the user and persona ([insula.md](insula.md) §13.6). Personas never share items |
| shape and kind | key or bearer; password, cookie, passkey and so on |
| **recipient** | who may receive it or its effect (§3). Set at creation, never widened silently |
| class | when it is usable: after first unlock, while unlocked, or with user verification (§6.2) |
| scope | optional narrowing: methods, paths, header name, expiry |
| provenance | who created it: the user typed it, a server set it, an app minted it |
| audit | last used, by which client, for which recipient |

## 3. Recipients: "only the intended recipient", made precise

A recipient is something the **system** can verify, never a string an app supplies.

| recipient | verified by | example |
|---|---|---|
| **network endpoint**: scheme, host, port, and for web items the partition (§8.2) | the courier's own TLS handshake: WebPKI name check, plus an optional pinned key | the cookie for `https://mail.example`; an API token for `https://api.github.com` |
| **app**: publisher key plus app id | the signed manifest jaild verified at launch ([jaild-policy.md](jaild-policy.md)); Arca gets the label from the kernel peer uid and the launch registry (§4.1), not from a message | a database password that a native client must hold itself |
| **the user** | a Vestibulum-verified presence check, then the trusted UI | "show password", copy to clipboard |
| **a key operation** | not released at all: Arca does the operation | WebAuthn assertion for RP ID `example.com` |

**The binding rule.** An item is released only to its recipient. A request names a
recipient, but the release happens only after the system has checked that recipient:

- the courier has completed TLS to the bound endpoint, or
- the connection's peer uid belongs to the bound app (§4.1), or
- the user has passed Vestibulum's check.

Matching is exact:

- **Endpoint matching is by origin.** Registrable-domain matching is never enough.
  `https://login.example.com` and `https://example.com` are different recipients unless
  the item says otherwise, and the trusted UI shows that to the user.
- **App matching is by publisher key and app id.** A process name, path or claimed bundle
  id never matches.

A changed recipient is a new item. A server can't move its cookie to another host; an app
update keeps its items only if the publisher key is unchanged. Moving an item to a new
recipient is a user action in the trusted UI, never an API call.

**Sharing between apps** works the same way. App B can use App A's item only after a
trusted prompt ("App B wants to use your X credential"). The user's yes grants one item, to
one app, and can be revoked. It is logged and shown in the trusted UI.

## 4. Who talks to Arca, and how Arca knows who they are

### 4.1 Identity is the kernel's answer, not the message

*Amended 2026-11-06 (user's decision): Arca uses the platform's one identity primitive
instead of a socketpair of its own.*

Arca never reads "I am app X" from a request. It asks the kernel who is connected:

1. portcullisd launches every app under a **dedicated per-app uid** (portcullis.md §9.0)
   after verifying its signed manifest, and records `uid → (owning user, app id,
   publisher key)` in the launch registry (`portcullis-peer`). Tabula, Praeco, Choragus
   and Fresco read the same registry.
2. Arca takes the peer's uid with `getpeereid` on each accepted connection and resolves it
   in the registry. The label is (user, publisher key, app id). A uid with no registry
   entry is not an app, and gets nothing.
3. An app id that is re-installed under a different publisher key is a different
   identity: its registry entry carries the new key, and none of the old items match
   (§3, a changed recipient is a new item).
4. Couriers (§5) run under uids from their own reserved range, recorded with their label
   (user, persona, recipient endpoint) the same way. Vestibulum is a fixed system uid.

So the label is fixed by jaild, portcullisd and the kernel. A compromised app can send any
bytes it likes, but its uid is not among them. No path, socket name or pid is ever
trusted. One mechanism for every service is also one thing to audit, rather than a
second channel scheme only Arca uses.

### 4.2 The clients

| client | gets | never gets |
|---|---|---|
| **an app** (native, ported or the Navigator's parts) | key operations on its own items; courier sends for its items; bearer values only for items of class *app-held* (§4.3) | any other app's items; any bearer item it does not hold itself |
| **a courier** (§5) | for one connection: the bearer items bound to its endpoint, inserted into that connection | items for any other endpoint |
| **Vestibulum** | unlocks Arca's root at login and locks it on sign-out and lock (§6); renders the user-verification prompt | item values |
| **the trusted UI** (part of Arca, drawn as a Pergola surface owned by Arca) | lists, edits, reveals with user verification | n/a, it is Arca |

The Navigator's broker, converter, document worker and island engines are ordinary clients.
They hold no item values at all. Their requests go through couriers (§8).

#### 4.2.1 The passcode check, and the limit on guesses (as built 2026-12-28)

`V_VERIFY` tells Ostiarius whether a passcode is a person's: yes, no, or that they have no store. It opens
nothing and leaves every lock as it is. Login, the lock screen and Sigillum's "use your passcode" all ask it
(`ostiarius::check_passcode`).

An op that takes a passcode's key is a way to guess the passcode, so arcad limits all of them together
(`V_UNLOCK`, `V_VERIFY`, `V_REWRAP`; `arcad/src/guess.rs`). After five wrong ones in a row the store refuses to
look at any for a minute, then two, doubling up to an hour. A right one resets it.

- It counts per store, not per caller, and in arcad: whoever takes over Vestibulum or Ostiarius is held to it.
- The count is in the store's folder and is raised before a guess is tried. A restart, or a kill in the middle,
  gives no free guess. No wall clock is involved: after a restart the whole wait for that count runs again.
- What stops a check before the passcode is used is found first and not counted: the TPM isn't ready, the store is
  an older copy, a change of passcode on a locked store. After that, everything but the right passcode is counted,
  a fault too: one that can be provoked must not give a free guess.
- If the count can't be written (a full disk), no passcode is tried. Open: nothing keeps room for that file, so a
  person whose disk is full can't sign in until something else frees space.
- The right passcode sets the count back to nothing, and so does a new one set with the recovery key.

The TPM's own lockout (tpm-boot.md §4) applies as well, where the store uses one.

`V_KDF` answers for a name without a store too, and keeps nothing for it: the salt comes from the name and
random bytes of this machine's (`salt-seed`), so it is the same at the next ask and after a restart. It is
written beside the store when the store is made. The seed is made and synced at arcad's first start, before it
answers anything, and never made again: one that is damaged stops new stores, not the ones there. A person
deleted and made again on one machine gets the same salt, so somebody holding both old and new headers can
test one guess against the two at once. Before, the first ask made the person's folder, and a store
brought back by a restore refuses a folder that is there: no restore through a real sign-in could work.

### 4.3 Three handover classes for bearer secrets, strongest first

1. **courier-attached** (default). The secret goes only into a connection the courier
   makes to the bound endpoint. The app sees the response and never the secret.
2. **slot-filled.** The app builds a request template with a slot, for example
   `Authorization: Bearer {arca:item/7f3a}`, and the courier fills it. It's the same
   guarantee as class 1, and it serves apps that build their own requests.
3. **app-held.** The value goes to the app's own memory. This is for protocols the courier
   doesn't speak yet: IMAP, a database wire protocol, a legacy app under Insula. It
   requires a one-time user grant naming the app and the item. It is logged, and it is
   shown in the trusted UI as weaker. Release is still bound to the app's verified
   identity (§3).

## 5. The courier: how a bearer secret reaches a server

A courier is a short-lived jail that makes **one connection to one endpoint** on behalf of
one user and persona. It is the only process that ever holds a bearer secret outside Arca.

**What it does, per request:**

1. It receives a request from its client in a **fixed, length-prefixed schema**: method,
   path, query, an allowlist of headers, body bytes and slots. There is no free-form
   header text and no URL parsing beyond the path.
2. It resolves and connects through the existing fetch rules: the private-address filter
   and the address pin of threat model §2.1. It completes TLS and checks the name against
   its bound host.
3. **Only now** does it ask Arca for the items bound to this endpoint that match the
   request (§8.1 for cookies). Arca checks the courier's label against each item's
   recipient.
4. It attaches the items and sends the request.
5. It parses the response headers. It sends `Set-Cookie` and any declared token fields to
   Arca as structured records, removes them, and passes the rest to the client.
6. It wipes the items from memory. Then it exits, or stays for that endpoint only (§5.2).

**Redirects.** The courier never follows a redirect to another endpoint. It returns the
redirect to its client, which must start a new courier for the new endpoint. So an open
redirect on `example.com` can't carry `example.com`'s token to `evil.example`. That's a
common token-leak route on today's web, and here it is closed by construction.

**TLS** is rustls with the `ring` provider, the stack the rest of Atrium uses. The choice,
and the hardening still to do (revocation, ECH, pinned keys, a system trust store), are in
[../TLS.md](../TLS.md).

### 5.1 Why a courier compromise is bounded

The courier parses two hostile inputs, so each one has to be weighed.

- **Response bytes from the server.** TLS ensures only the bound server can send them. If
  that server exploits its courier, it learns the items bound to *itself*: secrets it
  issued, or the user's password for it. That is nothing it couldn't get from an honest
  login.
- **Request bytes from its client.** This is the real risk. A compromised client could
  attack its courier to read the secret. That's why the request side is a fixed binary
  schema, fuzzed and allocation-bounded, with no text grammar. The Navigator's case is
  sharpest: a mail page's converter parses attacker-written email, then asks the mail
  origin's courier for requests.
- **Defence in depth.** The courier receives an item only *after* TLS is up, holds it for
  one request, and never holds an item for another endpoint. The worst case is one
  endpoint's items for one user and persona. A browser renderer exploit commonly reaches
  every site's cookie store.

### 5.2 Cost

One jail per request would add about 47 ms where the jail needs its own vnet
([network.md](network.md) §0). So couriers are **per endpoint and reused**: kept warm while
that endpoint has an open view, then recycled after a bounded number of requests or minutes.
Reuse doesn't widen what a courier holds, because each request still fetches its items fresh
and wipes them afterwards.

### 5.3 As built: A1 (2026-11-06)

`arca/arca-courier` is the courier and `arcad` its counterpart.

- **Identity.** Couriers run as uids 64000–64999. The launcher writes each uid's label to
  the courier registry (`/var/run/atrium/courier-registry`, one line
  `uid user persona https host port [partition]`). Both arcad and the courier read the
  label from there by uid. A courier uid never resolves as an app, and a duplicate line
  voids the uid.
- **Whose items.** An app stores a token for an endpoint with `STORE_FOR`. The item's
  recipient is the endpoint, and its persona is the app's own
  (`app-` + 16 bytes of SHA-256 over publisher and app id). So only couriers whose label
  names that persona and that endpoint can fill it. The app itself can't read it back,
  and another app's courier to the same server gets nothing. The app can delete one with
  `DELETE_FOR` (`endpoint | id`, 2026-11-18: Mail removes an account's password with
  the account); the plain `DELETE` reaches only items whose recipient is the app. The launcher sets a
  courier's persona from the app that asked for it. The Navigator's web personas come
  with A2.
- **The request** (`schema.rs`) is a fixed binary frame. It has a method, a path and a
  query (visible ASCII, no `#`, no `?` in the path), up to 16 headers from a seven-name
  allowlist, up to 8 slots and up to 256 body segments (1 MiB). A slot is an item id or a
  credential handle. It goes either into `Authorization: Bearer`, or into the body as raw,
  form or JSON-string text. Every body slot must be used, and anything accepted has
  exactly one encoding. The courier writes Host, Content-Length, Connection and
  Accept-Encoding itself. A Bearer value with any byte outside visible ASCII is refused
  `Unsendable`.
- **Order.** The courier resolves through navigator-fetch's address policy (private
  ranges refused unless granted) and connects. It finishes the rustls handshake to the
  label's host. Only then does it send arcad `FILL`, which is all or nothing. It builds the
  request in locked memory, sends it, and reads the response with navigator-fetch's
  bounded reader. A kept-alive connection is reused for the next request to the same
  endpoint.
- **The response.** Every `Set-Cookie` goes to arcad as a `SET_COOKIE` record and is
  removed. Arca never fills a cookie by id; it validates and matches them itself (§8.7). Any echo of a sent value in headers or body, raw or encoded, is masked
  with `*`. Redirects come back to the client as they are: the courier follows none.
- **Gates.**
  - `arca-courier/tests/courier.rs` runs against loopback TLS servers. It checks that the
    token reaches only the bound host and that the cookie goes to Arca and the echo is
    masked. A 302 to evil.example is returned and not even looked up. A wrong-name cert,
    an untrusted CA or a refused address asks Arca nothing. Form and JSON encoding are
    checked. A hostile-client run of 20,000 mutated frames checks that every malformed
    frame is refused before Arca or the network and that valid frames ask for exactly
    their own refs.
  - `fuzz/` is a libFuzzer target for the schema.
  - `arcad/tests/courier.rs` checks the rules: another endpoint, another app or publisher,
    the app itself, all-or-nothing fills, cookies never by id, and couriers getting no
    other ops.
  - `scripts/arca-vm-test.sh` §4 runs the courier in the VM under its own uid against
    the jailed arcad (with `su`; §5.4 is the jailed launch).
- **Not yet.**
  - Capsicum for the courier after connect.
  - Handles from arca-ui are bound to the app, so they can't be redeemed by a courier
    yet. They need the field's endpoint (A3).
  - Pinned keys and revocation ([../TLS.md](../TLS.md)).

### 5.4 As built: a jail per courier (2026-11-06)

`arca/arca-courierd` starts every courier in its own jail. It runs as root, because
jaild serves only root, and it is never jailed itself. It holds no secret and reads no
item.

- **Asking.** An app connects to `/atrium/sockets/arca-courier/courierd.sock` and sends
  an endpoint in arcad's encoding (`u8 scheme=1 | str host | u16 port`). It reads one
  status byte. On success the courier's socket comes with that byte (SCM_RIGHTS). The
  app is the kernel's peer uid resolved through the launch registry, as in arcad. The
  courier's persona is that app's endpoint persona. Partitions (web personas) are
  refused here; they come with A2's web broker.
- **The address.** The launcher resolves the host once, to IPv4 addresses that
  navigator-fetch's policy admits (at most 8). No admitted address refuses the request.
  The courier is given the same list (`ATRIUM_COURIER_ADDRS`) and connects only to it,
  with the policy still applied.
- **The uid.** The lowest free uid in 64000–64999, at most 16 live per app. Its label
  is appended to the courier registry before the jail starts. When the courier exits,
  the launcher first appends `uid retired`, then removes the jail, and only then frees
  the uid. The registry is append-only while couriers run; it is truncated in place
  when the launcher starts (never replaced: arcad's nullfs mount pins the file).
- **The jail** (jaild `[couriers]`). It is named `system-arca-courier-<uid>` and rooted
  at `/var/lib/atrium/jails/<name>`. It runs exactly `/usr/local/bin/atrium-arca-courier`
  as that uid, with the app's socket as stdin and stdout. jaild lets only such a jail take
  its caller's descriptors, apart from one-shot instances, and gives it `allow.mlock`.
  It sees `/lib`, `/libexec`, `/usr/lib` and `/usr/local/bin` read-only, arcad's socket
  directory, the courier registry read-only and a copy of the trust store. It sees
  nothing of the user's. Its network is its own vnet (`Routed`), and its pf anchor
  passes TCP only to the endpoint's addresses on its port, plus the host's resolvers,
  which jaild adds to every restricted anchor.
- **Teardown** is the janitor's: it retries until the kernel frees the jail, then
  unmounts, removes only what the launcher wrote and then the empty directories. A
  surviving mount is never removed recursively. At start the launcher hands every
  courier jail a previous run left to the janitor.
- **Gates.**
  - `arca-courierd/tests/launcher.rs` covers the wire, the address filter (no loopback,
    LAN without the grant, metadata or IPv6), the per-app cap and uid reuse, the
    descriptor passing, and the in-place registry reset.
  - jaild's `a_courier_jail_and_only_a_courier_jail` checks that a wrong uid, root,
    binary, name or range is an ordinary jail and is refused.
  - `scripts/arca-vm-test.sh` §5 runs an app's courier in its jail against a TLS server
    outside the VM. It checks the uid, the label, the pf anchor, the root's contents,
    the token arriving and masked, the jail gone with its label retired and no mount
    left when the app closes, and the refusals.

### 5.5 Event streams (2026-11-18)

A `GET` whose `Accept` is `text/event-stream` (Mail's JMAP push, mail.md §5.2) is
answered as a stream: a `Response::Events` frame with the status and headers (masked
as usual), then one `Response::Event` frame per whole event (up to its blank line, at
most 64 KiB, the filled values and cookies masked in it), then `Response::EventsEnd`
when the server ends the stream or is quiet for 5 minutes (clients ask for a ping a
minute). Any other answer to such a request (a refusal, a redirect) comes back as the
one ordinary `Response::Http` frame. A stream's connection is never kept for another
request. Old clients never send that `Accept` and never see the new frames. Gate:
`tests/courier.rs` `an_event_stream_comes_one_event_at_a_time_masked`.

### Per-job printer PINs

The trusted UI can stage a digit PIN with `U_HOLD_PRINT_PIN` for an unlocked
person, persona, printer TLS SPKI digest and printer UUID. Arca holds it in locked
memory for one use, up to the credential handle lifetime or until the person
locks the store. A Prelum worker in jaild's reserved UID range may redeem the
opaque handle with `TAKE_PRINT_PIN` and the same binding. The IPP worker makes
this call only after verifying the printer's pinned identity and checking that the
printer can accept a PIN before document upload. See [printing.md](printing.md)
§11.6 for the wire path and simulator gate.

For an explicit **Save PIN** print, `U_SAVE_PRINT_PIN` stores or replaces a
`PrintPin` item in the unlocked person's encrypted store and issues a one-use
handle. The item is scoped to the persona and the printer recipient (TLS SPKI
and IPP UUID). **Use saved PIN** calls `U_USE_SAVED_PRINT_PIN` for a fresh
handle. Only the trusted UI can request these handles. The print worker uses
the existing `TAKE_PRINT_PIN` operation after identity and capability checks.
Arca reads the stored item only at redemption. Printer logins use a separate
item kind and grant.

### Saved IPPS logins

Printer recipients carry a TLS SPKI digest and IPP UUID. The trusted UI saves
one username and password per user, persona and printer via
`U_STORE_PRINT_LOGIN`. Arca keeps it in that user’s encrypted store in the
while-unlocked class and updates it atomically when the UI saves a replacement.
The root Prelum broker can ask for a one-use `PRINT_LOGIN_GRANT`. It receives no
credential bytes. A reserved worker UID can redeem the grant with
`TAKE_PRINT_LOGIN` and the matching identity. The worker sends the login only
over authenticated IPPS after its identity query. See [printing.md](printing.md)
§11.6.

## 6. At rest and in memory

### 6.1 The key hierarchy

```
user credential (passcode, biometric, recovery key)        — Vestibulum
   └─ user root key  (Argon2id from the passcode; sealed to the TPM when present)
        └─ Arca master key            (unwrapped into Arca at unlock, never written in clear)
             ├─ class key: after-first-unlock
             ├─ class key: while-unlocked          (evicted at lock)
             └─ class key: verify-each-use         (unwrapped per use after a Vestibulum check)
                  └─ per-recipient data key (random; wrapped by its class key)
                       └─ items  (XChaCha20-Poly1305; AAD = user, persona, class, recipient, item id, version)
```

The machine store (§6.4) has the same shape under a **machine root key** (sealed to the TPM,
or a machine secret on disk) instead of a user's, with one class, after boot.

- **The AAD binds each record to its recipient.** Copying an encrypted record from one
  recipient's file to another's makes it fail to decrypt. Recipient binding then holds even
  against someone who can edit the store.
- **A per-recipient data key makes clearing real.** "Forget this site" destroys one wrapped
  key, and every record under it is unreadable. No search through the store is needed.
- **Hardware.**
  - *TPM 2.0* (present on most x86_64 machines, including the R9700 box's class): the user
    root key is sealed to it, and keys of class *device-bound* (DBSC, optionally passkeys)
    are generated in it and never leave it. The TPM's dictionary-attack lockout limits
    passcode guessing on a stolen disk.
  - *No TPM* (the dev VM, some laptops): allowed. The root key comes from the passcode
    through Argon2id alone, at a high cost setting. That's weaker against a stolen disk,
    and setup says so.
  - *Optional FIDO2 key:* a user can mix an `hmac-secret` answer from a hardware key into
    the root key, so unlocking needs the key as well as the passcode.
  - *Not in scope: the Insula host on macOS.* `vestibulum-macos` keeps its own keystore
    (with `master.key` in clear at mode 0600) for Atrium apps running on a Mac. That is an
    Insula-host question, not Arca's, and is out of this plan (user, 2026-11-06).
- **Rollback.** A store restored from an old copy would bring back sessions the user logged
  out of. With a TPM, a monotonic NV counter is stored in the header and checked at unlock.
  Without one, a rollback is detected only across devices that sync.
- **The store** is a per-user file outside Tessera's CAS. It is never deduplicated and never
  shared (threat model §2.6).

### 6.2 Classes: when is a secret usable?

| class | usable | default for |
|---|---|---|
| after-first-unlock | from the first unlock after boot until shutdown, including while the screen is locked | cookies, tokens, push keys: so push and the refresh of **pages already open** work while locked. A navigation that starts while locked gets no cookies |
| while-unlocked | only while the session is unlocked; the key is evicted at lock | passwords, refresh tokens, API keys |
| verify-each-use | each use passes a Vestibulum check (biometric or passcode) | revealing a password, exporting, passkey assertions with user verification, high-value items the user marks |

*As built (2026-11-13, sigillum.md §16.4):* the check is Sigillum's `VERIFY_USER`. An app's
`PUBKEY`, `SIGN` or `RELEASE` of its own verify-each-use item answers `NEEDS_VERIFICATION`
inside arcad; `serve_conn_with` then asks sigillumd (`ARCA_SIGILLUM_SOCKET`, with the
item's account and app id as the sheet's description) with the state unlocked, and on
`Verified` (at least biometric-secure) reruns the request with one `UserVerified`. No
answer or a refusal leaves the item unused (`NEEDS_VERIFICATION` to the app). Apps may now
`MINT` and `STORE` in this class (and `STORE_FOR`, for an endpoint).

A courier's `FILL` of a verify-each-use item, named directly or through a credential
handle, goes through the same check: arcad looks at every slot before it redeems any
handle, answers `NEEDS_VERIFICATION` if one is verify-each-use, and the sheet names the
items and the endpoint ("“transfer token” for api.bank.example"). One check covers the
whole fill; the next fill asks again. A refused or unfinished check fails the request
with the courier's `NotVerified` refusal, nothing sent. The courier waits up to 12 minutes
for `FILL` (arcad's own wait on sigillumd is 11). Its TLS connection to the endpoint
stays open meanwhile, so a server that drops idle connections faster fails the request
with `Connect`/`Http`, and the app retries; the order (handshake first, then `FILL`) is
kept, because a secret is never unwrapped for a host not yet proven.

### 6.3 Arca's own process

- **No network, no parser of anything external.** Arca reads only its own store and the
  structured records couriers send, under a small fixed schema.
- **A jail of its own, Capsicum after start.** Its descriptors are its store directory,
  its listening socket, the launch registry (read-only) and its Vestibulum and TPM links.
- **Memory.**
  - Every page holding a clear key or item is `mlock`ed, so it never reaches swap or the
    zram compressor ([atrium-memory-pressure.md](atrium-memory-pressure.md)).
  - Core dumps and tracing are disabled (`procctl` `PROC_TRACE_CTL`).
  - Secrets are zeroized after use. Comparisons are constant-time.
- **Logs never contain values**, only item ids and recipients.
- **Small and fuzzed.** The request schema, the Set-Cookie record and the store format
  each have a fuzz target and a positive control.

### 6.4 The machine store

Some secrets belong to the machine, not to a user: Bluetooth bonds are machine-wide, and a
keyboard has to work at the login screen, before anyone has unlocked anything
([bluetooth.md](bluetooth.md) §9, decision 4). These live in one **machine store**, beside
the per-user ones and in the same format (§6.1's AAD and per-recipient keys), with its own
root key.

- **Who.** A system service, named by uid in `ARCA_SERVICES` (`name=uid,...`, e.g.
  `vinculumd=65024`, _vinculum). Its label is `Service(name)` and its recipient
  `service:<name>`. A configured uid that also appears in the launch registry is no one,
  as for every system uid. Root is no one, and no app, user or other service reaches a
  service's items: there is no grant, and no op that names another recipient.
- **When.** One class, *after boot*: the store opens when arcad starts and stays open until
  shutdown. No user's unlock or lock touches it.
- **What.** Bearer items only: `Kind::BluetoothKey` (7) for link keys, LTKs and IRKs,
  `Kind::WifiCredential` (8) for Wi-Fi passphrases and PSKs (aura-keys, account
  `wifi <ssid hex>`), or another bearer kind. Cookies and keys are refused; apps are refused
  kinds 7 and 8 everywhere.
- **The wire** is the app ops' (§4.2), on arcad's socket:
  - `STORE 0x04`: `u16 kind | u8 class (1) | str account | bytes value` → `id[16]`.
  - `RELEASE 0x05`: `id[16]` → `u32 len | value`. The value goes to the service, which hands
    it to hardware. No user is asked; nobody else can ask.
  - `LIST 0x06`: empty → `u32 n | n × (id[16] | u16 kind | u8 class | u32 flags | str account)`.
  - `DELETE 0x07`: `id[16]`.
  - Any other op is `DENIED`; with no machine store open, `LOCKED`.
  - `TAKE_WIFI` (0x0A, 2026-11-15, [curia.md](curia.md) §8): the service named `aura-keys`
    only, and it needs no machine store. It redeems, once, a handle to what the user
    typed into a Wi-Fi passphrase credential field (`U_HOLD` with `HOLD_FOR_WIFI`). Such a
    handle is redeemable nowhere else.
- **The key.** With a TPM, the machine root key is sealed to it (A4; boot-state PCRs, so a
  disk moved to another machine or booted into another OS can't open it). Until then, and on
  machines without one, the key is 32 random bytes in `/var/db/arca/machine.key` (0600,
  `_arca`, written once with `create_new`), and arcad warns at every start. That keeps the
  store's files useless apart from that file; it does not hold against root on the running
  machine, and setup says so.
- **Losing the key fails closed.** A store whose key no longer opens it stays unopened; arcad
  never replaces it with a new empty one. Service ops answer `LOCKED` and users' stores
  work as before.

## 7. Common attacks, and what stops each one

| attack | what stops it |
|---|---|
| **phishing**: a lookalike site asks for the password | Fill happens only for the bound origin, matched exactly (§3). Confusable hosts are refused (threat model §2.11). The fill chip is drawn by the trusted UI, not the page. Passkeys can't be phished, because the RP ID is checked against the origin the courier actually reached |
| **a malicious app asks for another app's secret** | Identity is the peer uid's registry label, from the signed manifest (§4.1). There is no lookup by name |
| **a compromised app or renderer reads memory** | Keys: never there. Bearer secrets: only in the courier, after TLS, for one request (§5). App-held items are the stated exception (§4.3) |
| **an open redirect carries a token away** | Couriers never follow a redirect to another endpoint (§5) |
| **a man in the middle or a downgrade** | The courier attaches only after TLS verifies the bound host. An item from an `https` recipient is never sent over `http`. A user-installed root CA that intercepts is flagged in the trusted UI |
| **DNS rebinding or hijack** | TLS name check plus the address pin and the private-range filter (threat model §2.1) |
| **CSRF or a confused deputy**: a page makes the user's session act | SameSite and partitioning for the web (§8.2). Request rate and shape limits per recipient (threat model §6.6). Optional per-item scope (methods, paths) |
| **a fake prompt or clickjacking** | All prompts are Vestibulum or Arca surfaces with system chrome that no app can draw ([vestibulum.md](vestibulum.md) §4.3). Limen forbids pixel readback |
| **keylogging the password field** | Keystrokes for a marked password field go from the UI to Arca, never to the app or page (§8.3) |
| **stolen disk or laptop** | Items are encrypted under a key that needs the passcode, sealed to the TPM where there is one. The TPM lockout limits guessing |
| **cold boot or memory dump** | `mlock`, no core dumps, while-unlocked keys evicted at lock, zeroize |
| **a restored old store** | The TPM monotonic counter (§6.1) |
| **leaks through backup, sync or clipboard** | Backup and sync are end to end under the recovery key ([vestibulum.md](vestibulum.md) §6). Cookies never sync. Clipboard copies are user-initiated, shown and cleared after 60 s |
| **brute force through the API** | Vestibulum's lockout. Per-client rate limits on verify-each-use |
| **a supply-chain bug in Arca** | Rust, a minimal dependency set, fuzzed boundaries, and its own jail, with no network to send anything anywhere |

## 8. The web profile: how the Navigator uses Arca

This is threat model §6 restated on Arca. Nothing in it is a Navigator-only mechanism.

### 8.1 Cookies

- **Recipient = (partition, origin).** One item group per pair. The courier for
  `(news.example, cdn.example)` can never receive `(mail.example, cdn.example)`'s
  cookies.
- **Arca does the matching**: domain, path, `Secure`, `SameSite`, expiry and the prefixes.
  The courier receives only the `Cookie` header value for the request it is about to send.
- **Set-Cookie** arrives from the courier as a structured record. Arca validates it against
  the courier's label:
  - the `Domain` must domain-match the origin and must not be a public suffix (a public
    suffix list is built into Arca);
  - `__Host-` and `__Secure-` are enforced;
  - `Secure` is accepted only from `https`;
  - size and count limits apply per recipient.
- **`document.cookie`.** Recommendation: the page's own script sees only that origin's
  non-`HttpOnly` cookies, in that origin's private, credentialed conversion or its tier-4
  island. That matches the web's contract, since those cookies are script-readable by
  design. `HttpOnly` cookies never leave Arca and its couriers. Writes go to Arca through
  the same validation.

### 8.2 Partitioning, SameSite and tickets

These are as in threat model §6.3: no third-party cookies, `SameSite=Lax` by default, and
first-party IdP cookies at the IdP.

**Tickets.** Arca needs to know why a request is made. **The broker says so, not the
page.** For each credentialed request, the broker gives Arca a ticket naming:
- the reason: a navigation, a subresource or a form submission;
- the SameSite context: the initiator site and the target;
- whether a user gesture started it.

Tickets are single-use, expire within seconds, and are bound to one origin and one
request, so a ticket can't be replayed or reused for another request. The courier redeems
the ticket with the origin it actually reached over verified TLS. Arca
releases the `Cookie` value and any slot values only when the ticket, the courier's label
and the item's recipient all agree, over `https`. A compromised converter can't claim a
same-site context or a gesture, because it never holds a ticket.

### 8.3 Passwords

- **Typing.** The UI recognises a password field from the semantic tree (threat model
  §6.4), and the broker validates the mark. Keystrokes for that field go from the UI to
  Arca. The page sees a fixed number of bullets, not the real length.
- **Submitting.** The broker builds the form POST, and the password field holds a slot.
  The courier for the form's action origin fills the slot only if all of these hold:
  - the origin is exactly the item's recipient;
  - the action is same-origin and `https`;
  - the broker has stamped a user gesture.
- **Echoes.** If the site echoes the submitted password back in its response, the courier
  replaces it with bullets before the body goes on to the converter.
- **Saving.** After a login succeeds, Arca's trusted UI offers to save. Generated passwords
  are created inside Arca and are never shown or copied unless the user reveals them with
  verification.
- **Filling** happens only on a user gesture, on the trusted fill chip. It is refused on
  `http:`, on a confusable host, and in a tier-4 island unless the user confirms.
  The full design, for every app and not only the Navigator, is
  [arca-autofill.md](arca-autofill.md): a credential field is an Arca-owned Limen slot,
  and the app holds a handle, never the value.

### 8.4 Passkeys (WebAuthn)

- **The authenticator is Arca.** A passkey is a key item with recipient = RP ID. ES256 is
  required, because nearly every relying party asks for it; Ed25519 is optional.
- **The WebAuthn client is the broker.** It computes the RP ID check against the origin
  the courier actually connected to, and builds `clientDataJSON` from trusted values.
- **User verification** is Vestibulum's prompt. Arca signs. Pages can request a credential,
  never read one.
- **The wire** (built 2026-11-13, sigillum.md §9.2 and §16.3): `P_CREATE 0x90`,
  `P_ASSERT 0x91`, `P_LIST 0x92`, served only to the `ARCA_SERVICES` entry `sigillumd`,
  which runs the sheet and the press first. A passkey is a `Kind::P256` item, recipient
  `RpId`, main persona, class while-unlocked, account = user name, scope = user handle and
  display name; its credential id is its item id. Arca builds the authenticator data from
  the item's own recipient (so `sigillumd` can't have it sign for another RP): UP always,
  UV only when `sigillumd` says its `VERIFY_USER` passed, BE set, BS clear until sync
  exists, counter 0, AAGUID zero. A new passkey for the same RP and user handle replaces
  the old one. `arcad/src/passkey.rs`, `arcad/tests/passkey.rs`.
- Passkeys sync through Vestibulum's end-to-end sync. Hardware security keys over CTAP2
  come later, through a USB HID helper jail.

### 8.5 Tokens, DBSC, client certificates, HTTP auth

- **OAuth and API tokens:** slot-filled (§4.3). A recorded binding names the response
  field that sets the token. The courier moves that field to Arca and passes a handle on.
  Tier 4 is the honest exception: the engine holds what its script reads (threat model
  §6.5).
- **DBSC:** a device-bound key, in the TPM where there is one. Arca signs the refresh
  challenge, so a stolen cookie is useless off this machine.
- **TLS client certificates:** the courier runs the handshake, and Arca signs
  `CertificateVerify`. The key never reaches the courier.
- **HTTP Basic, Digest and Bearer challenges:** a trusted prompt. The answer is stored as a
  password item bound to the origin and realm.

### 8.6 Lifetime and clearing

- Session cookies die when the origin's last view closes.
- "Forget this site" destroys the recipient's data key (§6.1).
- Credentialed conversions stay private to the user and are deleted with the jar (threat
  model §6.7).

### 8.7 As built: A2 cookies (2026-11-06)

- **The jar is arcad's** (`arcad/src/cookie.rs`). A cookie is an item: recipient
  = (https, its domain, the courier's port, partition), account = name, scope = its
  attributes (host-only, Secure, HttpOnly, SameSite, expiry, creation time, path). A
  `Domain=example.com` cookie lives in example.com's group. Matching walks the request
  host's parent domains up to the public suffix.
- **Set-Cookie** (RFC 6265bis) is checked against the courier's label. A `Domain` must
  domain-match the host and must not be a public suffix (the `psl` crate's built-in list).
  `__Secure-` and `__Host-` are enforced, and `SameSite=None` needs `Secure`. Lifetimes are
  capped at 400 days and name plus value at 4 KiB. A group keeps its newest 50. A refused
  cookie is ignored, as browsers do, and the courier strips the header either way.
  Expiry is by arcad's clock.
- **The courier** asks `COOKIES` with the request path after its TLS handshake, as it
  does `FILL`, and writes the `Cookie` header in locked memory. Each `Set-Cookie` goes
  to arcad with that path. Cookie values of 16 bytes or more (session ids) are masked
  in what the client gets back. Shorter ones are left alone, so a `true` in a page
  survives.
- **An app's courier** (no partition, the app's endpoint persona) gets every cookie that
  matches. Its requests are the app's own, so SameSite doesn't apply.
- **Web couriers** belong to the web broker, which `ARCA_WEB_BROKER` names as
  `app_id publisher` (arcad and arca-courierd; never unsigned). Only the broker may ask
  arca-courierd for a courier with a partition. That courier carries the user's `web`
  persona, and each partition is a separate jar.
- **Tickets** (`W_TICKET`, 0x70). The broker names the endpoint, partition, method, path,
  query, reason (navigation, subresource or form), the initiating host ("" for the
  reader's own navigation) and whether a user gesture started it.
  - A ticket lives 10 s and is redeemed once by `COOKIES`, from a courier whose label
    matches its user, partition, host and port, for exactly its method, path and query.
    A web courier's `COOKIES` carries the request's method and query after the ticket;
    a mismatch is refused and does not spend it. (Before 0bb0f5c3 a ticket named the
    path alone, so one for `GET /a?x=1` also opened `/a?x=2` and a `HEAD` or `POST` to
    `/a`.)
  - After redemption, it admits that response's `Set-Cookie`s for 60 s.
  - A web courier with no ticket, or the wrong one, gets no cookies and can set none.
  - An app's courier can't use a ticket.
- **SameSite by the ticket.** Same-site means the initiator's registrable domain is the
  target's, or the reader started the navigation. Strict cookies go only on same-site
  requests. Lax, and cookies with no attribute, also go on a cross-site top-level GET or
  HEAD. None always goes.
- **Gates.**
  - `arcad/tests/cookies.rs` has 11 tests: matching, Domain and public-suffix refusals,
    prefixes, expiry and deletion, the 50 limit, tickets bound to their request, partition
    isolation, the SameSite table, and broker-only tickets.
  - `arcad/fuzz` `set_cookie` fuzzes the parser. Its first run found a panic in date
    parsing on a multi-byte character, which is now fixed; it then ran 2.3M inputs clean.
  - `scripts/arca-vm-test.sh` §5 checks that a jailed app courier sends back the cookie
    its first response set. §6 runs a web courier from the broker through four contexts
    against a real server: the reader's navigation, a cross-site subresource, a same-site
    navigation, and no ticket. Only the same-site navigation carried the cookie.
- **Not yet.**
  - ~~Session cookies dying with the origin's last view (§8.6).~~ Built 2026-11-14: the
    Navigator says when a site's last page in a jar goes, and the broker ends them
    (`W_SIGN_OUT`).
  - `document.cookie` for the converter.
  - Built 2026-11-14 for the presence menu (navigator-ui.md §6.2): `W_SIGN_OUT` (0x72,
    broker only) ends one partition's session cookies, kept or in memory, and leaves cookies
    with an expiry and the data key; `W_ACCOUNTS` (0x73, broker only) names the passkeys
    (RP ID at or under the site) and web passwords Arca holds for a site, names and kinds
    only, at most 16. The broker uses `W_SIGN_OUT` for "Sign out here", and for session cookies
    ending when a site's last page in a jar goes (navigator-ui.md §14 step 5).
  - Built 2026-11-14 for consent walls (legacy-web §5.4.1e step 6): `W_SCRIPT_COOKIES`
    (0x74, broker only) gives a cookied conversion its document's non-`HttpOnly` cookies as
    `n=v; ...`, kept or in memory; `W_SCRIPT_SET_COOKIE` (0x75, broker only) keeps a line a
    page's script wrote, only for the reader's own press of a consent control: a
    `Set-Cookie`'s rules, never `HttpOnly`, never over an `HttpOnly` cookie.
  - "Forget this site" in the trusted UI. The broker's side is built (2026-11-13,
    navigator-ui.md §14 step 5): `W_FORGET` (0x71, broker only) takes a partition, or a
    prefix that must be an Unrecorded jar's (`u-<16 hex>.`, or `u-` for all of them), and
    forgets every `web` group of the matching partitions with its data key
    (`Store::forget`). Unrecorded jars themselves (partitions starting `u-`) are never
    written: arcad holds their cookies in memory only (`arcad/src/jar.rs`, values in locked
    buffers, same per-group and per-jar limits), needs the store unlocked to set or read them,
    and drops them on `W_FORGET`, on lock and when it stops. `arcad/tests/cookies.rs` covers it; `scripts/arca-vm-test.sh` §8 runs
    navigatord through it.
  - ~~The Navigator's broker issuing tickets.~~ Built 2026-11-06 in `navigator-cookies`:
    a ticket per request of a cookied view, sent through the courier for its
    (partition, origin), with redirects followed by the broker (legacy-web §5.4.1e,
    "Built"). `scripts/arca-vm-test.sh` §7 runs the broker's own clients through jailed
    couriers: 7/7 in the dev VM, 2026-11-06.
  - ~~**A teardown leak found by that run**~~ Fixed 2026-11-06. A courier jail that held
    TCP connections stays dying for 2 MSL (TIME_WAIT). The launcher used to wait a fixed
    time and then give up, which left the jail's six mounts behind. Now a janitor retries
    each exited courier's teardown every 2 s with no deadline, and reports one still
    pending after 5 minutes. The uid goes back to the pool only once nothing of its jail
    is left. Leftovers from a previous launcher go to the janitor at start instead of
    blocking it. `arca-vm-test.sh` now also checks, before stopping the launcher, that
    every courier jail of the run is gone with no mount or root left: 79/79.
  - Password fill by form ticket and gesture (§8.3) comes with A3.

## 9. Native apps and other clients

The same API covers apps that are not browsers:

| use | handover |
|---|---|
| an Insula app signing in to its service | per-service keypair, challenge-response ([insula.md](insula.md) §13.3); key class |
| an app calling a REST API with a token | slot-filled through a courier, or Arca mints a scoped short-lived token ([insula.md](insula.md) §13.5) |
| `git` over https, package registries | slot-filled through a courier (HTTP) |
| SSH, `git` over SSH, commit signing | an agent socket backed by Arca key operations, on the `ssh-agent` model |
| a mail or database client that must hold a password | app-held, with a user grant (§4.3), until a courier speaks its protocol |
| Loculus | its master key is an Arca item with a key-unwrap release to the Loculus app identity |

**The API** (replaces [vestibulum.md](vestibulum.md) §7.2, same shape):
`arca_mint`, `arca_sign`, `arca_decrypt`, `arca_derive` for keys; `arca_send` (courier) and
`arca_template_send` (slots) for bearer items; `arca_release` for app-held items, which fails
without a grant; `arca_store` for an app saving a secret it was given (the recipient is
required and shown to the user). There is deliberately no call that lists another app's
items or reads a value by name.

### 9.1 As built: the SSH agent (A5, 2026-11-18)

For workspaces (dev-tools.md §8, dev-tools-plan.md M9).

- **Keys** are Ed25519 items in the person's store, in the workspace's persona (Personal is
  Arca's `main`), recipient `Service("ssh-agent")`, made inside arcad.
  The default class is while-unlocked. `arca-ssh new --verify-each-use COMMENT`
  opts into per-signature confirmation with an enrolled Sigillum security key.
  The item's scope holds the workspaces the key is granted to, one name a line. Ops
  `ssh_op` 0xC0–0xC7 (`SA_MINT`, `SA_LIST`, `SA_GRANT`, `SA_REVOKE`, `SA_DELETE`, `SA_KEYS`,
  `SA_SIGN`, `SA_FORGET`; 0xC8–0xC9 for tokens, below), answered only for the `ARCA_SERVICES` entry `ssh-agent`
  (`_arca-ssh`, 65047). `SA_SIGN` is `DENIED` unless the key is granted to the named
  workspace in that persona. arcad never releases the seed.
- **The agent** (`arca/arca-ssh-agent`, `atrium-ssh-agent`, jailed, no network) owns
  `/atrium/sockets/ssh-agent`. Its jail has `allow.mlock` so it can read Arca's
  locked-memory protocol replies. At each workspace start portcullisd asks it (control socket,
  as root) to `open OWNER WORKSPACE PERSONA UID`; it makes `<owner>.<workspace>/agent.sock`,
  and portcullisd mounts that folder **read-only** at `/atrium/ssh-agent` in the workspace
  and sets `SSH_AUTH_SOCK`. The socket a connection arrives on names the workspace: a jail
  sees only its own folder, so even the workspace's root, which can take any uid inside its
  jail, can't reach another workspace's agent. The peer must also be the workspace's own uid.
  Stop closes the socket; delete ends the workspace's grants (`SA_FORGET`).
- **Protocol**: the ssh-agent protocol's list and sign requests, and the token extension
  below, only; adding, removing and
  locking keys from inside a workspace fail. Locked or refused: no identities. Each
  signature is logged by the agent and audited by arcad.
- **The person** manages keys with `arca-ssh new|list|grant|revoke|delete [--persona P]`
  over the control socket, which serves a uid below the app range with a passwd entry that
  no launch registered, acting on that person's own keys only. `new` prints the public line
  for a forge or `authorized_keys`.
- **HTTPS tokens** (for git and registries over HTTPS): `arca-ssh token HOST USERNAME`
  reads the token from stdin (no echo on a terminal) and stores it as an `ApiKey` item,
  account `host username`, same recipient, class and grants as a key (`SA_TOKEN_ADD`
  0xC8; the same host and username replaces it, grants kept). `arca-ssh list` shows it as
  `ID token HOST USERNAME granted=…`; grant, revoke and delete take its id. In a workspace
  `git-credential-arca` (on its PATH, `credential.helper=arca` through
  `GIT_CONFIG_COUNT`) asks the agent with the extension request `git-credential@atrium`
  (`string host`), and the agent asks arcad `SA_TOKEN_GET` (0xC9), which answers only a
  token for that host granted to that workspace in its persona. https only; `store` and
  `erase` do nothing. A token can't be listed as a key or used to sign.
- **Curia**: Workspace access lists the signed-in person's workspaces and the
  SSH key and HTTPS token grants for each workspace's persona. Portcullisd
  brokers list, grant and revoke after authenticating Settings by its peer
  UID and installed capability, and spends a Fresco APPROVE press before a
  write. The agent's root control protocol serves those three operations on
  explicit owner and persona. List returns metadata only.
- **Verify-each-use SSH keys** expose their public key from item metadata.
  Arca checks the workspace grant before prompting, releases its state lock
  while waiting, and rechecks the grant and unlock state before signing.
  Each invocation accepts only a fresh Sigillum reply for an enrolled
  security key with user verification and presence. Refusal, an unavailable
  verifier, or a passcode reply returns no signature.
- **Publisher keys (bundle signing, dev-tools-plan M7).** `arca-ssh new --p256 COMMENT`
  makes a P-256 item instead (`SA_MINT` with a trailing `u16 kind`; Ed25519 stays the
  default). The agent offers it as `ecdsa-sha2-nistp256`, under the same grants and
  verify-each-use option as any key, and arcad signs ECDSA over SHA-256 of the data, which is
  exactly a bundle's `atrium.toml.sig`. In a workspace `opifex token agent [--comment C]
  --out FILE [--pub PEM]` writes a key file naming that key by its public line
  (`atrium-agent-key = 1`, `public = "ecdsa-sha2-nistp256 ..."`), and every opifex `--key`/
  `--sign` takes it, so `cargo atrium bundle --sign FILE` and `make bundle` sign with a key
  whose private half stays in Arca. opifex checks the agent's signature against the key
  before writing it; the PEM goes in `/etc/atrium/publishers/`. `SA_KEYS` and `SA_LIST`
  carry `u16 kind | bytes pubkey` for each key. Portcullisd copies the host's opifex into
  each workspace's tool folder, beside git-credential-arca.
- Gate: `scripts/vm-ssh-agent-check.sh`.

### 9.2 Mail S/MIME content-key unwrap

The trusted UI can provision or forget an RSA S/MIME private key for an
unlocked user and one launch persona. Import accepts unencrypted PKCS#8 DER
with a 2048-, 3072-, or 4096-bit RSA key and returns the SHA-256 fingerprint
of the canonical public SubjectPublicKeyInfo. Arca seals the key as a
`WhileUnlocked` item with a dedicated recipient bound to the configured
Mail publisher. The named persona’s ordinary destruction path removes its
keys. Arca reserves the generic `main` store partition for existing
operations.

`MAIL_SMIME_UNWRAP` accepts the fingerprint and one wrapped content key
from signed `org.atrium.mail` with the configured publisher. The user and
persona come from Portcullis’s launch registry. The fixed profile is
RSA-OAEP with SHA-256, MGF1-SHA-256 and an empty label. Success returns
only a 16- or 32-byte content key. Input buffers, the return buffer and
OpenSSL allocations use locked, zeroized memory. The operation fails
closed when the locked allocator is unavailable. The daemon consumes
only the bounded transport fields. Mail’s parse worker remains responsible
for CMS and MIME.

Mail’s reader calls this operation after its parse worker validates the
supported OAEP CMS parameters and Mail derives the fingerprint from a
certificate. The trusted Arca UI identity can provision a paired DER leaf
certificate and PKCS#8 key with `U_SMIME_PROVISION`. Arca checks that the
certificate allows key encipherment when a key-usage extension is present
and that its SPKI fingerprint matches the private key. Older bare keys can
gain the matching public certificate while retaining their item ID.
`MAIL_SMIME_CERTS` gives signed Mail at most 16 public certificates for its
attested persona while the store is unlocked. Each certificate is at most
4000 bytes. Mail selects those that match its account identities.

For operator provisioning, run `arca-ui smime-import USER PERSONA LABEL
CERTIFICATE.der` as the configured trusted Arca UI identity, with standard
input redirected from the unencrypted PKCS#8 file. Use `personal` for the
Personal persona. Both inputs must be bounded read-only regular files.
The operator tool reads them into locked memory and prints only the public
fingerprint. To remove the pair, use `arca-ui smime-forget USER PERSONA
FINGERPRINT` under the same identity.

In Mail Settings, **Add S/MIME identity** opens Arca’s own sheet.
Arca verifies the brokered persona against the Mail launch registry
before enabling the pickers, and revalidates the signed user and persona
at installation. The sheet shows the destination persona and requires
a fresh Fresco `APPROVE` press on the visible sheet. Scrinium returns
each file separately, with rights limited to read, seek and fstat.
Arca reads the bounded files into locked memory and clears the buffers
on submission, suspension or dismissal. Arca uses the same pair
validation as the operator tool. Mail receives a typed public outcome.
Set the verified Mail publisher ID in `ARCA_MAIL_PUBLISHER` for both
limend and arcad. Keep it unset on deployments without signed Mail.
#### 9.2.1 Proposed legacy S/MIME receive operation

Legacy RSA decryption is disabled. `MAIL_SMIME_UNWRAP` remains the
fixed OAEP operation. The proposed legacy reader has its own broker
operation and dedicated, receive-only key enrollment. Existing identities
have no legacy permission. The trusted enrollment binds the certificate
and key to the legacy purpose, user, launch persona, and Mail publisher.
Arca checks the canonical public-key fingerprint against the same
user’s OAEP and signing enrollments across personas and rejects reuse
in either direction. A legacy key is excluded from OAEP certificate
discovery, signing and outbound recipient selection. Forgetting the
identity or erasing its persona invalidates its pending opens.

1. A dedicated, network-disabled parse worker stages an immutable
   local ciphertext and validates the envelope, expected content
   cipher and unique recipient. The broker retains that immutable
   input for the entire open. Arca handles only bounded key-transport
   fields, and the worker has no private-key access.
2. Fresco confirms a fresh `APPROVE` press on the trusted Arca read
   sheet. The broker binds a short-lived authorization to the signed
   Mail launch and window, user, persona, selected key fingerprint,
   cipher profile, immutable message digest and the assigned worker
   channel. Consume it once before attempting the read. Dismissal,
   disconnect, a registry change, session lock or persona switch
   invalidates it. Mail cannot redeem or transfer it as a general
   unwrap grant.
3. Any future implementation must establish default-provider
   implicit rejection on the actual FreeBSD build and fail closed
   when the provider, protection or locked allocation is unavailable.
   Arca uses a private, operation-scoped channel to the worker with
   only the fixed-size candidate required by the selected cipher. The
   worker completes bounded content processing before it can return
   the local view. Neither process exposes recovered key length,
   padding validity or partial plaintext. Arca clears transient key
   material when the attempt ends. Public replies, audit statuses and
   logs must expose no cryptographic failure distinctions. The
   FreeBSD 16.0-CURRENT on Tessera has exercised the OpenSSL 3.5.9
   default provider and implicit rejection with synthetic input.

The non-default `legacy-smime-prototype` Cargo feature builds a test
adapter for the bounded reader and the native default-provider operation.
It is compiled only into the test binary. The adapter uses in-memory
enrollments and a synthetic approval witness bound to the request. The
approver and worker run in-process during the prototype and do not stand
in for verification of the real trusted sheet, process boundary or
persistent key-store rules.

The separate, non-default `legacy-smime-integration` feature adds a
synthetic fixture provider for a Limen sheet and uses real Fresco
approval and a one-shot Portcullis worker. The worker checks it is
jailed and enters Capsicum before accepting any input. The trusted
fixture owns the private worker connection, and the parent receives
only a typed outcome. The isolated provider gate uses a fixed test
message, a synthetic launch registry and a private persistent Arca
store. The signed gate instead launches Mail from a content-signed
bundle and Arca from its normal service manifest with a gate-only
override. Mail snapshots the account ID, message ID and SHA-256
of the exact RFC 5322 bytes read from the selected local message's
complete blob. Limen forwards one bounded message and its selection
before the sheet attaches. The trusted UI reserves both with Arca
before drawing the sheet. Arca rehashes the bytes, accepts the
disposable account and two specifically allowed synthetic messages, and
resolves the publisher, disposable user and persona through Portcullis’s
live launch registry. The approved Fresco press redeems the exact tuple
on that same connection. A changed tuple, an unexpected frame, a
disconnect or expiry ends the reservation. Arca accepts no second
redemption on that socket. After approval, Arca passes the reserved
bytes and fixture certificate to the Capsicum worker in a networkless
jail. The worker uses Mail's MIME parser to extract the top-level CMS
and returns a digest of the bytes it processed. Arca checks that digest
before any private-key use. The candidate goes directly to that worker. The daemon retains the launch socket until
Portcullis reports the worker’s exit, including when the worker reads
EOF before receiving a candidate. The fixture checks the exit
acknowledgment and returns only the public sheet outcome to Mail.
Default builds and their installed manifests keep legacy receiving
disabled. The legacy store recipient and item kind are distinct from OAEP. Enrollment checks the opposite
purpose across the same user's stored personas and publishers. The
default OAEP operation keeps legacy items out of certificate discovery
and refuses to provision a key that exists as a legacy enrollment.

The synthetic Tessera gate must cover a successful Work open, no key
use without the trusted confirmation, rejection of stale or reused
authorization and a changed message, Personal isolation, lock and
dismissal, key-purpose separation, and one user-visible failure outcome.
It must also verify that unsupported envelopes and failed OAEP opens
cannot dispatch legacy RSA, and that legacy reads have no background
or network effects. The signed fixture gate verifies the process
boundaries and the three sheet outcomes for the fixture. The production
path for arbitrary received messages remains disabled.

##### Account enrollment and received-message review

Portcullis attests the local user, signed Mail publisher and launch
persona. Its registry carries no receiving account identity. Mail's
account number and configured address are local data. Arca's existing
credential item records an endpoint and a sign-in label. Microsoft
grant completion records the requested address. Neither an item ID nor
a successful token exchange proves which mailbox the server made
available. The normal OAEP provisioning and forget operations have
their own recipient and scope.

**First supported account proof.** Start with a synthetic JMAP service.
Use a fixed, signed network worker with an Arca-authorized grant for
one receiving credential and HTTPS Session origin. The worker validates
TLS and fetches a fresh authenticated JMAP Session. It reports the
effective origin, authenticated Session username, and exact primary
Mail account ID. Require the matching account entry to advertise the
Mail capability and belong to the authenticated principal
(`isPersonal` in [RFC 8620 §2](https://www.rfc-editor.org/rfc/rfc8620.html#section-2)).
Refuse shared accounts, ambiguous IDs, missing fields and origin changes.
The server's account ID is scoped to that service. The account name is
for display. The trusted sheet displays the verified service and
principal, the local persona and the proposed certificate fingerprint.
It binds the press to the worker result, one local launch and a
short-lived Arca challenge. Only the worker launched for that challenge
can deliver the result on its private channel. Mail supplies the
requested account selection. Arca checks the exact credential item's
ownership, recipient, endpoint and generation before accepting the
worker result and again before sealing the dedicated key.

Seal the user, persona, publisher, receiving credential binding,
service, principal, remote Mail account ID and key metadata under an
Arca-issued account instance and generation. Allow at most one active
legacy enrollment for that authenticated receiving account within the
same user, publisher and persona. Revalidate changes to the receiving
credential before continuing to use an enrollment. An account, service
or publisher change requires revocation and a new explicit enrollment.
The user can review the confirmed account regardless of Mail's local
address label. IMAP login and a successful INBOX selection do not by
themselves supply the same stable mailbox identity. Defer IMAP until
there is a suitable account proof. Defer alias enrollment until the
service can attest the aliases and the user can confirm them on the
trusted sheet. DKIM, DMARC, Authentication-Results and message headers
convey no enrollment authority. Preserve key-purpose separation.

**Proof of message origin.** The first production candidate requires an
account-scoped receipt from the trusted receive worker during normal
sync. Bind it to the enrolled account instance and generation, the
server Email ID and the digest of the exact fetched RFC 5322 bytes.
Validate the response's account and Email IDs before issuing a receipt.
Use a proof Arca can authenticate and Mail can store with the message.
Copying a database row or relabeling imported mail cannot mint a receipt.
The first profile covers messages fetched after enrollment and omits
local imports and cross-account copies. Reserve the verified receipt
and selected snapshot at the trusted sheet. Recheck the active account
and receipt before releasing the key and before publishing the result.
Preview uses local bytes and the existing networkless jailed reader.
Opening a message never authenticates to the provider, enrolls a key,
or falls back to OAEP.

**Revocation and recovery.** For ordinary endpoint credentials Mail removes the local account first
and then asks Arca to delete endpoint credentials asynchronously.
`DELETE_FOR` reaches those endpoint items. `PERSONA_DESTROY`, invoked by
atrium-volumes, enumerates and removes the persona's Arca groups. Group
removal can fail partway and does not itself cancel an in-flight reader.

Give the trusted sheet a separate forget action bound to the exact
account instance. Account removal must first persist a Mail removal
intent that survives restart. It must then get an authenticated Arca
acknowledgment of revocation before deleting the account rows and
requesting existing credential cleanup. While Arca is unavailable,
show the removal as pending and suppress the local preview. Retain
the instance in the pending record so a retry never targets a newly
added account. Ordinary credential deletion or invalidation must
also invalidate any dependent legacy enrollment.

Arca must durably fence the account generation before deleting any
sealed key material or acknowledging revocation. Use the same
authorization state to invalidate outstanding reservations, stop
active reader work, and prevent publication after the fence. Clear
any already displayed local sheet through its revocation channel,
and dismiss it on channel loss. Retries resume cleanup for the exact
revoked generation. A restart, partial deletion, duplicate request
or re-addition of the same mailbox cannot restore that generation.
Persona destruction must first persist a fence for the affected
persona instance and cancel its legacy approvals, then erase its
groups. Other personas stay available. A new persona with the same
name gets a fresh instance. Refuse key use if revocation state cannot
be established. Keep removal and storage failures outside the one
generic legacy message-open outcome.

The native synthetic account gate exercises four backend cases. It
opens distinct fixed messages for two accounts in one persona, checks
an approved alias against its own enrollment, and rejects a changed
account binding before key use. It verifies that forget is idempotent
and an old handle stays unusable after store reopen and account
re-addition. When removal happens during a read, the approval is
revoked and both worker sockets close before a result can publish.
The opaque enrollment handle in this gate is Arca's sealed item ID.
The existing persona, publisher, certificate digest and cross-purpose
fingerprint checks still apply.

The native gate supplies account selection and approval directly,
generates its second synthetic key inside a temporary directory, and
uses a socket peer for the reader. The signed lane uses signed Mail,
Limen, the Fresco approval sheet, jailed arcad and the jailed reader
with one fixed Work account and one compiled synthetic key pair. The
trusted sheet reserves the exact enroll or forget action, authenticates
the Fresco press and redeems the reservation over the same connection.
Arca rechecks the signed launch and the reserved sealed item ID. A
preview checks that ID again before key release and result publication.
Forgetting the active enrollment revokes pending preview approval.
Neither account management action launches the reader. Personal stays
isolated. The new opt-in native test lane parses synthetic JMAP Session
and Email/get replies with Mail's codecs, checks challenge and credential
binding, and signs receipts over account identity and exact fetched bytes.
It uses a private test value for worker and TLS evidence and
filesystem revocation markers. Tests reopen the markers after an
injected cleanup failure and check account and persona recreation.
The signed sheet still uses its fixed enrollment.

**Sealed synthetic account.** An approved account is one sealed
`Ed25519` row for the legacy recipient (the Mail publisher) in the
persona's store, class while-unlocked. Its scope names the account:
owner, persona and credential instances, publisher, generation, the
Arca-issued account instance, principal and remote account ID. Its
value is the receipt-signing seed, generated by Arca, and the exact
Session body that the approval verified. A reload parses that Session
again and checks the account ID and origin. One account has at most
one active row. Approving it again reuses the row. The same account
under another credential or generation is refused until the old row
is revoked. A row that does not parse is an error, not a skipped row.
Listing a locked store is an error too, because a locked store hides
while-unlocked rows and would make cleanup look complete.

The revocation ledger is a private `legacy-jmap-fences` directory
beside the store, created 0700 by the first enrollment. Once a row
exists, a missing or replaced ledger refuses key use. Revocation
writes and syncs `account-<instance>` (or `persona-<instance>`), then
deletes the rows. A failed cleanup leaves the fence, and the next
request deletes every fenced row before it loads or enrolls. A
receipt issued before an arcad restart still authorizes the same
bytes after it. Revoked receipts never authorize again, even after
the same mailbox is enrolled again, because that enrollment gets a
new instance and key. `PERSONA_DESTROY` fences every synthetic account
row of the persona for the current Mail publisher before it erases the
persona's groups, and refuses the erasure if that fails, so a retry
fences first again. The signed fixture has one fixed persona instance,
so it fences accounts rather than the persona instance. A recreated
persona with the same name enrolls afresh, and other personas keep
their accounts.

The optional `legacy-jmap-worker` fixture adds a trusted-UI probe for the
signed synthetic Work launch. It launches a separate signed Portcullis
worker as a dedicated uid with a loopback-only stack and a private
inherited Arca channel. Arca keeps both IP stacks disabled. A synthetic
HTTPS server runs on the worker jail's own loopback using a disposable
CA and leaf key. The worker validates the TLS name, authenticates with a
fixed fixture token, and fetches Session, Email/get and the raw message.
Arca rechecks the challenge, signed Work launch, account ID, Email ID,
download identity and exact bytes. It loads the sealed account or seals the
approval, issues and verifies a receipt with that account's key inside
Arca, and gives the operator probe only a test outcome: whether the
account was new or kept, and an 8-byte tag that matches only the same
instance and key. A separate revoke request fences every active
account of the fixed binding without launching the worker. The guest
check kills arcad, lets its supervisor restart it, unlocks it, and
expects the same tag. It then revokes, restarts arcad again, and
expects a new account with a different tag.
Staged controls cover the wrong TLS name, a substituted account, direct
signed Mail requests and trusted-UI requests for Personal. No live
account, credential store lookup or provider authorization is involved.
This proves a transport path for the disposable fixture. A separately
deployed service and a trusted-sheet enrollment press for this JMAP account
remain open. The six whole-path timing
trials cover two operational failures only.

##### Removing the linked synthetic Work account

In the disposable signed bundle, the operator first enrolls the synthetic
JMAP account through the trusted probe. “Link enrolled synthetic JMAP
account” in Mail Settings asks Arca for its 16-byte instance. Arca checks
the peer's launch label, synthetic user, Work persona, configured Mail
publisher and fixture binding. Mail authenticates the daemon UID on the
connected socket. Linking stores the instance against the local fixture
account and makes it visible in Accounts.

The second Remove press commits the intent to the persona's Mail index.
While pending, Mail keeps the rows, suppresses the preview and shows the
pending status. Arca fences and cleans up that exact instance before
echoing its ID. A lost reply can be replayed after another enrollment.
Mail checks the echo against the intent and commits local deletion and
any endpoint cleanup references together. Launch and Settings reopen
retry pending work. The fixture remembers a removed account across launch
and requires an explicit link to use a fresh enrollment.

Arca keeps the linked Work instance in its private directory. A sheet
reservation captures the binding and rechecks it during the reader run,
before releasing the RSA key and at result publication. Changing or fencing
the binding invalidates the reservation. The fixture credential is synthetic
and has no live provider item. Live credential invalidation and production
receipt-backed preview remain open.

On 2026-11-28, 46 arcad tests, 24 Mail store tests and the isolated
Mail client socket regression passed on the Mac. During an active read,
normal Mail revocation closed both worker sockets and denied publication.
The host checks cover the peer UID, wrong echo, unavailable socket,
reopened Mail index, interrupted credential cleanup and replay after
re-enrollment. The signed guest script runs the Settings confirmation with
Arca unavailable and reopens Mail's store under the signed Work UID to
finish with the real daemon. Mail, arcad and their tests passed the arm64 FreeBSD cross-check. On 2026-12-01, the full signed guest gate (`scripts/mail-legacy-smime-signed-guest-check.sh`) passed (`GATE_EXIT=0`, `MAIL_LEGACY_SMIME_SIGNED_TESSERA_OK`) on a disposable FreeBSD 16.0-CURRENT `arm64` HVF Vaahana VM (`ATRIUM-NODEBUG`, `RACCT=1`, `SYSFIL=0`, `ufs` root with `volumes.policy.toml` `plain_app_data = true`): all 6 staged guest unit suites (`32 + 3 + 5 + 1 + 2 + 1 = 44 passed`), jailed `arcad` (`jid=1`), 10 Work (`uid=50000`) + 7 Personal (`uid=50001`) S/MIME UI scenarios (with `SMIME_PROBE_Y_OFFSET=65`/`24` for plain-storage Settings layout), `arca-jmap-proof` across `arcad` restarts and revocation (`authority 968b092dadbff004` -> `6e658f5ebb29a1ac`), and `signed_account_removal_recovers_in_settings` inside the Work jail (`0.66s`, `TMPDIR` resolved to the jailed app UID's home `/nonexistent`). Logs were saved in `~/atrium-vm/evidence/mail/removal-2026-11-28/` and the 2026-12-01 gate evidence archive.

##### Failure observability review

- **Remote sender and mailbox provider.** The current legacy operation
  has no path from live mail to key use. The signed gate starts in
  Settings and accepts the two synthetic stored messages under a
  disposable identity. Its Capsicum reader has no network and returns
  bounded text to Arca on a private socket. A future local preview must
  also avoid indirect effects from Mail, including sync writes, receipts,
  external content, indexing and notifications.
- **Mail and local UI.** Limen delivers only opened, closed or cancelled.
  Approval and cancellation are distinct by design. After approval, the
  fixture draws one refusal message, but Mail can observe completion
  time, and sheet attachment or loss is separately visible through
  Limen. The work differs by stage, so the elapsed time may differ too.
- **Arca and local services.** The trusted fixture can distinguish a
  clean worker exit from a launch or transport failure by the synthetic
  reply marker. The daemon audit records the operation and coarse
  status. Worker lifecycle diagnostics can distinguish operational
  failures. No reviewed public field names an RSA or content-padding
  failure. The signed fixture takes Arca's shared state lock to
  reserve an approval, locate the separate key and commit the outcome.
  Worker I/O and the private-key operation run outside that lock. A
  session lock permanently revokes a pending approval, even after
  unlock. The trusted UI keeps its own request connection open only
  while the sheet and launch remain valid. Arca watches that connection,
  the launch registry and the deadline while the worker runs. It closes
  the worker's channels when approval ends and rechecks approval before
  handing off a result. This flow uses only the allowed synthetic
  messages and fixture enrollment.
- **Private crypto and content.** OpenSSL's default provider is pinned
  and implicit rejection is required and checked. Arca selects a
  fixed-width candidate without returning the provider status or
  recovered length. The worker's CBC decryption and inner-text checks
  can do different amounts of work. The provider protection applies
  to RSA processing, and the current checks establish no equivalence
  across the composed key lookup, worker, content parser, and reply.
  CBC encryption also provides no sender authenticity.

Keep legacy receiving disabled. The staged signed gate compares
unsupported top-level MIME with a missing Personal enrollment, using
equal-length synthetic messages in the same account and persona.
It records three samples per case, alternating the cases. The driver
measures selection to attached sheet and approval press to dismissal,
excluding the deliberate pause between them. The samples cover signed
Mail, Limen, Fresco, Arca, and actual Portcullis worker startup and
teardown. Both failures have the same public outcome and preserve unread
state. The fixture records no cryptographic failure timing. Checks for
arbitrary received mail, account enrollment, and externally observable
behavior remain before enablement.

See [OpenSSL EVP documentation](https://docs.openssl.org/3.5/man3/EVP_PKEY_decrypt/#warnings)
and [RFC 8017 §6](https://www.rfc-editor.org/rfc/rfc8017.html#section-6).

## 10. Audit

Every release and every operation is logged with the item id, client label, recipient,
time and whether a user gesture was present. Values are never logged. The trusted UI shows
it per item ("used by Navigator for mail.example, 14 times today"). Anomalies go to the
monitor (legacy web §10.5) and, where exact, end the client:

- a courier asks for an item whose recipient isn't its own (exact, so it terminates);
- items are used for an origin with no open view;
- a burst of verify-each-use requests.

## 11. Build plan

This replaces threat model §6.8's C0–C3 with a sequence in which every client benefits from
each step.

| phase | work | gate |
|---|---|---|
| **A0** | Arca daemon, store format, key hierarchy, classes, peer identity from the launch registry (§4.1); Vestibulum unlock and lock (ostiarius, which verifies the passcode, derives the root key at login and locks at sign-out). Atrium has no `vestibulumd` keychain to migrate: Arca is the keychain | a test app gets EACCES on another app's item; the store fails to decrypt a record moved between recipients; the item is unreadable after lock (while-unlocked) |
| **A1** | the courier for HTTP(S): fixed request schema, TLS-then-attach, no cross-endpoint redirects, Set-Cookie records; fuzz targets | a hostile-client fuzz run finds no read of an item; a redirect test proves no attach crosses endpoints |
| **A2** | the web profile: cookies, partitioning, SameSite with broker context, private credentialed conversions | **this is the gate for any login in the Navigator** (replaces C0) |
| **A3** | password secure input, slot-filled form POST, trusted save and fill UI | password login |
| **A4** | passkeys (Arca authenticator, broker WebAuthn client), DBSC, TPM sealing | phishing-resistant and device-bound sessions |
| **A5** | slot templates for app APIs and the Navigator's bindings; SSH agent; client certificates | native apps and SPAs with tokens |
| **A6** | sync and backup through Vestibulum; FedCM and `form_post` continuation | multi-device |

## 12. Decisions, with recommendations

**Accepted by the user, 2026-11-05: all seven recommendations below.**

1. **Arca is its own daemon, and Vestibulum keeps login and the root key.** *Recommend
   yes.* `vestibulumd` draws the login screen and takes input, so it parses events and
   fonts. Keeping item values out of a UI process, and the cookie traffic out of the login
   daemon, makes both smaller.
2. **Bearer secrets default to courier-attached; app-held only by user grant.** *Recommend
   yes.* It's the only way "only the intended recipient" survives an app compromise.
3. **Cookies stay usable while the screen is locked, but only for pages already open;
   passwords are while-unlocked.** *Recommend yes,* close to what iOS does.
4. **`document.cookie` exposes non-`HttpOnly` cookies to the origin's own script** (§8.1).
   *Recommend yes;* refusing it breaks many sites for no gain, since those cookies are
   script-readable by design.
5. **TPM sealing where present. Devices without one, such as the dev VM, are allowed, with
   a warning at setup and a high Argon2id cost.** *Recommend yes.*
6. **Passwords ship together with passkeys (phase A3 and A4 together), with passkeys
   offered first in the UI.** *Recommend yes;* most sites still need passwords.
7. **The name Arca.** If agreed, it goes into `docs/NAMING.md`.
