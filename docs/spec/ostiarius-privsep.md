# Ostiarius privsep — de-rooting the session launcher

Status: DESIGN (2026-06-25). Implements the last step of the §9 TCB model
(docs/spec/portcullis.md): *only* the irreducibly-privileged core runs as
root; every other component is jailed and non-root.

## 1. The gap

After frescod and the session apps (vestibulum, Forum chrome) were moved to
jailed, non-root execution, the processes still running unjailed as root are:

| Process    | Root? | Justified TCB?                                            |
|------------|-------|----------------------------------------------------------|
| jaild      | yes   | YES — the sole `jail_set(2)` caller; irreducible.         |
| portcullisd| yes   | YES — the capability broker; reaches jaild's root socket. |
| bootstrap  | yes   | YES — the supervisor; pdforks + holds procdescs.          |
| **ostiarius** | yes | **NO — re-architectable.** This spec closes it.         |

`ostiarius` is root for exactly two reasons, and only two:

1. **jaild access.** Its `JaildLauncher` connects directly to
   `/var/run/atrium/jaild.sock` (mode 0600, root-only) to create the session
   jails (vestibulum at boot; the human's Forum session on login).
2. **Authentication.** `authenticate()` today runs a dev stub (any non-empty
   credential, **no privilege**); the production PAM path needs root to read
   shadow hashes.

The naive fix — grant `_ostiarius` access to jaild's socket — is **not** a
de-rooting: anything that can call jaild can create *arbitrary* jails, which is
escape-equivalent. Real de-rooting requires that ostiarius's privileged
operations be **brokered through a capability check**, exactly like the memory
governors' `GovernReap`/`GovernSetRctl`. The broker is portcullisd (already
root, already the mediator).

## 2. Design

ostiarius becomes a **jailed, non-root `_ostiarius` service** that obtains its
two privileges as portcullisd capabilities. It keeps all *policy* (session
composition, the seat, the vestibulum↔login protocol, lifecycle); portcullisd
performs the privileged *mechanism* after a cap-check.

### 2.1 Capability: `LaunchSessionComponent`

ostiarius does not build jail specs that jaild blindly executes. Instead, the
session components are **declared** (a session-component registry, the same
shape as `services.d` manifests but session-scoped — e.g.
`/etc/atrium/session.d/{vestibulum,forum-wm,forum-bar,forum-dock,forum-shelf}.toml`).
Each declares the component's exec path, caps, mounts envelope, and devfs
ruleset — the trusted, operator-curated definition.

ostiarius (as `_ostiarius`) sends portcullisd:

    LaunchSessionComponent { component_id, owner_name, for_person }

`for_person` is for the lock screen, which has to know whose session is locked. portcullisd appends it to the
program's arguments after the option the component's own manifest names (`[exec] person_option = "--lock"` in
Vestibulum's). A component whose manifest names none is refused with one, and so is anything that isn't a plain
name. (Until 2026-12-28 the request had no such field, and the lock screen came up as an ordinary login screen.)

portcullisd:
1. Confirms the peer is `_ostiarius` (getpeereid) and holds the
   `session_launch` grant (its services.d manifest capability).
2. Looks up `component_id` in the session-component registry. **Unknown id →
   refused.** This is what bounds `_ostiarius`: it can launch only the declared
   session set, never an arbitrary jail.
3. **Allocates + registers** the per-session uid itself — `owner_name` is the
   only ostiarius-supplied parameter. `portcullis_peer::allocate` picks a free
   uid from the 50000+ range AND writes the launch registry
   (`/var/run/atrium/app-registry`, root-owned), so the registry write stays in
   the TCB and a jailed `_ostiarius` never touches it. (vestibulum uses the
   reserved `_login` identity.) The allocated uid replaces the registry spec's
   placeholder `exec.uid`.
4. Forwards the fully-formed `CreateJail` to jaild and returns the pid/jid to
   ostiarius, holding the procdesc (below).

Note: the step-3 implementation (commit 5dccaea) currently takes `owner_uid`
from ostiarius — the move to portcullisd-side allocate+register is the small
refinement step 4 makes when ostiarius is switched onto the broker.

jaild returns the session jail's procdesc fd to portcullisd (`Client::send` ->
`(Response, Option<fd>)`). **portcullisd holds that fd in daemon state**, keyed
by jail name (it is the long-lived root TCB daemon, already `Arc<Mutex>`-stated)
— so the procdesc, and thus the session jail's lifetime, lives in the TCB, not
in ostiarius. A `TeardownSessionComponent { jail_name }` verb (logout, or the
component exiting) closes the fd, killing the persist=0 jail, and is gated on the
same `session_launch` grant. This preserves the die-with-holder safety inside the
TCB and means a crashed/compromised `_ostiarius` can neither leak nor silently
keep session jails alive.

**Each person's parts have jails of their own.** Two people can be signed in, each with a dock. The jail of a
person's component is named after the manifest and the uid it runs as (`app-org-atrium-forum-dock-50007`), and so
is its root folder; that uid is one per person and component, so it stays the same over a restart. portcullisd
(`session_jail.rs`) makes the name, answers the launch with it, and finds the component and the folder again from
it; the watch, the teardown and the unmounting all go by that name. A name that belongs to no component is
refused, and so is a component whose own name ends in a number, which could be taken for a person's. The root
folder outlives a launch: what portcullisd makes in it (the empty files that single files are mounted over) is
made without following a link anywhere on the way. The login and lock screen is the machine's, one at a time, and keeps the plain name.

`AwaitSessionComponent { jail_name, pid }` (same grant) is answered when that component's process has ended, or at
once if there is none or a later launch has the name. portcullisd watches the process without a second copy of its descriptor, since the last
close is what kills it. Ostiarius uses it for the login and lock screen ([lock-screen.md](lock-screen.md) §4.1)
and for the parts of a desktop.

**A part that ends is launched again.** The window manager, the bar, the dock and the printing status never end by
themselves, so when one does, ostiarius clears its jail away and launches it again for the same person, after the
pauses of lock-screen.md §4.1 (1 s, doubling to 32 s while it keeps ending within a minute). The person's programs
are left alone, and those that open at sign-in are not opened a second time. This goes on until the person signs
out, behind the lock screen too. A part that ends while somebody else is in front is cleared away and launched
when its person is back. Not launched again: a part that could not be
launched at the sign-in (a machine without printing has no status program), and a console shell, which ends
because the person left it. An ostiarius that is itself started again knows of no session, so it no longer
watches the parts of one.

What comes back with them: the window manager reads its layout, spaces and the bar's and dock's heights from its
state folder, and places the windows frescod already holds; the bar and the dock ask it for everything else each
time. A Windows program's menu is published again by its bridge ([peregrinus.md](peregrinus.md) §12). Any other
program with a status item or a bar menu must connect again itself; none in the installed image has one.

**One window manager at a time.** It serves the bar, the dock and the apps at socket paths that name nobody, so
when another person takes the seat, ostiarius ends the window manager of the one who leaves, and launches it again
when they are back, from its state folder, as after a crash. The rest of their desktop and their apps run on. An
app of theirs that connects meanwhile finds the window manager of the one in front, which closes a connection
from another person's program without an answer; a Windows program's bridge tries again each second. Socket
folders of each person's own would let both run (not built).

**What a component may ask for** is read from its `atrium.toml` under `/usr/local/share/atrium/apps`, the
platform's own folder, which no installer writes to. What an app may do is decided by its id, so an id with a
manifest there is the platform's alone: `opifex` refuses to install a package under it, the launch gate
(`portcullis-trust`, which every launch path goes through) refuses to start one however well it is signed, and
portcullisd never reads one, in lists or for a capability. A component without a manifest there (a development
machine) is still looked up as an installed app.

**A component's sockets.** A session manifest may list `[[sockets]]` as a service's may
([fast-boot.md](fast-boot.md) §5). portcullisd binds them in the host's folders and hands them over, so the
window manager serves its four although its jail's user can't write there. One path serves the machine: with two
people signed in, the second one's window manager takes the paths over.

### 2.2 Capability: `VerifyCredential`

ostiarius forwards the credential it received from vestibulum:

    VerifyCredential { user, password }  ->  Ok(user) | Err

It does so only for a person without an Arca store; with one, arcad checks the
passcode ([arca.md](arca.md) §4.2.1, `ostiarius::check_passcode`). portcullisd
holds to that itself: it looks for the person's store on disk, as root, and
refuses if there is one or it can't tell. So with arcad stopped, a system
password still opens no account that has a passcode.

The first sign-in of an account made by hand, with a system password and no
store, is checked by PAM first; only then does ostiarius ask arcad to make the
store, with that same password as its passcode (`Request::Login`:
`authenticate`, then `unlock_secrets`). An account with neither can't be signed
in to, so nobody who merely reaches the screen first can set a passcode for it.

portcullisd performs the check (PAM, or the dev stub) — it is root and can read
shadow / drive PAM — and returns only a yes/no plus the canonical username.
**The shadow hashes never leave portcullisd; `_ostiarius` never reads them.**

Rationale for putting this in portcullisd rather than a dedicated auth helper:
portcullisd is already the root mediator, so this adds no new root process and
no privilege it doesn't already have, and the OpenSSH "isolate the complex
pre-auth parser" argument doesn't apply (the input is a clean pair from an
identified peer, not a network protocol). **Revisit trigger:** if the PAM stack
ever loads complex/third-party modules, move *only the PAM call* into a minimal
helper to bound the blast radius of a buggy module — the protocol above is
unchanged, the implementation of the verify step moves.

### 2.3 ostiarius jailed

- A `_ostiarius` system uid (e.g. 50093).
- A `40-... `-style services.d manifest (started by bootstrap, before the
  session): real root, `_ostiarius`, rootfs mounts, the portcullisd cap socket
  (`/atrium/sockets/portcullis.sock`) and its own control socket dir under
  `/atrium/sockets/ostiarius/` (so jailed vestibulum keeps reaching it — already
  moved there, commit 41e8c16).
- No jaild socket, no `/etc/master.passwd`, no devfs beyond basics.

## 3. Security analysis

A compromised `_ostiarius` can:
- Request launches of the **declared session components only** (registry-bounded)
  — not arbitrary jails. It cannot escalate to jail-creation primitives.
- Request credential verification — i.e. act as a **brute-force oracle** against
  portcullisd's verify. Mitigation: portcullisd rate-limits / delays failed
  verifies (same as any login surface); this oracle already exists implicitly at
  the login UI and is not widened.
- It **cannot** read shadow hashes, call jaild, see the host filesystem, or
  touch another user's session (structural — per §9 each session is a distinct
  jail it can only ask the broker to create).

Net: ostiarius drops from "full root, direct jaild" to "non-root, two bounded
broker capabilities." The root TCB shrinks to **jaild + portcullisd +
bootstrap** — the three genuinely-irreducible components.

## 4. Migration

1. portcullis-ipc: add `Request::LaunchSessionComponent` + `Request::VerifyCredential`
   and their responses.
2. portcullisd: `handle_launch_session_component` (registry lookup + param fill +
   forward to jaild) and `handle_verify_credential` (PAM/stub); gate both on the
   peer holding `session_launch` (services.d capability), mirroring `memory_govern`.
3. Session-component registry loader (`/etc/atrium/session.d/`), reusing the
   services.d manifest parser.
4. ostiarius: replace `JaildLauncher`'s direct jaild calls with broker calls;
   replace `authenticate()`'s privileged path with `VerifyCredential`.
5. `_ostiarius` uid + the jailed services.d manifest; bootstrap launches it;
   disable the root `atrium-ostiarius` rc.d.
6. Verify: login path end-to-end with ostiarius non-root; confirm `_ostiarius`
   cannot create a non-registered jail (negative test).

Implement in this order; steps 1–3 are additive (no behaviour change until
ostiarius is switched in step 4), so the risky cutover (5) lands last on a
snapshot.
