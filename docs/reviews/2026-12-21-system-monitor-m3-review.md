# System Monitor M3 review: the window

Reviewed: `47296bc6f` on `claude/project-thread-afs7tj` (new crate
`atrium-monitor/`, `scripts/monitor-bundle.sh`, system-monitor.md §10).
Earlier: [M1–M2](2026-12-21-system-monitor-m1-m2-review.md).

Tests: atrium-monitor lib 6 and window 4 pass. No frescod run.

The manifest is least privilege: graphics only, no network, no embeds,
no files, no clipboard. It is single-instance and restarts on a crash.
Authority sits entirely in portcullisd's `installed_by_system` check, so
a copy installed by anyone else sees nothing. Names and personas come
from manifests and pass through `shown_name` (control and bidi characters
dropped, byte-bounded). A zero token from `current_activation()` is
refused by portcullisd.

No High, no Medium.

## Answers to the questions asked

1. **Can a Force Quit reach an instance other than the one the band
   named?** Not through the paths I traced. The band opens on the chosen
   row. Selecting, stepping, switching tabs, Cancel and Quit all close
   it. A refresh in which the chosen instance has gone closes it as
   well, and `ForceQuit` acts only if the band was open (`take()`). The
   instance id is portcullisd's random id, rechecked against uid, app,
   pid and start. One hardening step (L1): the band stores only the
   *name* and acts on `table.chosen()` at confirm time. Store the
   instance id in `asking` and quit that id, so any future path that
   changes the selection can't redirect it.
2. **A palette-chosen Quit carrying the key's activation token.** That
   is sound. The token is minted by frescod for a real key press in
   Monitor's own window, so it is the person's gesture. portcullisd
   spends it once, as APPROVE, for Monitor's uid. Injected input mints no
   token. Keep palette Force Quit going through `AskForce`, as it does
   now, so the band's own Enter or click spends a second press.
3. **Can manifest names spoof the row or band text?** The characters
   can't: there is no control, bidi, newline or overflow. The words can.
   A hostile app can call itself "Mail", or "Mail (Work)". The persona
   column is separate and comes from the registry, so a fake "(Work)" in
   the name still shows "Personal" beside it. But the band reads "Force
   Quit Mail?", with no persona and nothing to tell two apps called
   "Mail" apart. See L2.

## Low

**MON3-L1. The band should name an instance, not a row.** Store
`(instance, name, persona)` in `asking`, quit that instance on confirm,
and close the band if that instance is no longer in the table. Add a
test: open the band, change the selection through the model directly,
confirm, and check that the quit names the band's instance or nothing.

**MON3-L2. Say which one in the band.** Make the band read "Force Quit
Mail (Work)? Unsaved changes are lost.", using the registry persona.
When two rows share a name, add the app id in the inspector or tooltip,
which is in the registry, not the manifest, and can't be spoofed. That
way a lookalike can't be confused with the real app.

## VM-run fixes: app-usage capability (7d546d77f), Album exec name (acb70d6fe), picker stand-in (d32d327c6) — 2026-12-23

`app-usage` itself is sound. It follows the same pattern as `backups`: it is in
`system_only_table`, so `restricted()` and `part_of_system()` hold it, there is no
console, Opifex installs it only under a system grant, and its one effect is the
portcullisd socket mount. `usage::viewer` still decides on its own
(`installed_by_system(MONITOR)` plus the registry's app id), so the cap adds no
authority to Usage or QuitApp. acb70d6fe and d32d327c6 are check or packaging
changes and raise nothing.

The attack point "does one more socket holder widen any other verb" does find
something. It predates this change, but every holder can reach it:

**LB-H1 (High): any holder of portcullisd's socket can Launch any installed app
with `bypass_policy = true`, which skips the person's grant.** In `serve()`
(`portcullisd/src/main.rs` ~1257), `Request::Launch` goes straight to
`handle_launch` with the caller's `bypass_policy`. `handle_launch` is not given
the caller's uid or app at all. `bypass_policy` skips the whole step 1:
`decide()` and the `LaunchNeedsApproval` delta. `launch_inner` checks the
signature again (`verify_publisher`) but never the grant. So an app that holds
the socket for some narrow reason can start any signed installed app, for the
person it runs for, with every capability that app's manifest declares, and the
person never approves it. The narrow reasons are `net-fetch`, `protected-media`,
`removable-files`, `consoles`, `app-grants`, `workspaces`, `workspace-exec`,
`network-wifi` and now `app-usage`. `--no-prompt` is meant for a developer at
their own shell, but the daemon serves it to every peer. Even without the bypass,
Launch is not gated on `app-launch` (only Catalog checks `app_may_launch_apps`),
so every holder is in effect a launcher.

Fix:
- In `serve()`, refuse `bypass_policy` when `caller_app.is_some()`, so only a
  person's own unjailed CLI can use it.
- Refuse `Launch` from an app unless `app_may_launch_apps(app)`, or another cap
  that names launching.
- As defence in depth, have `launch_inner` run `decide()` again and refuse a
  non-empty delta unless the caller is the person.

Add a host test that sends Launch{bypass_policy:true} from a registered app uid
and expects a refusal. It must fail on the current code.

### Recheck of LB-H1: b02f7f7df

LB-H1 is fixed for every caller that has a registry entry. The gate runs on the
peer uid, `load_registry` stops the daemon when the registry can't be read
instead of failing open, and `decide()` now always runs for an app. On the two
choices the apps thread asked about:
- A workspace terminal may Launch only through the approval. That is fine,
  because `LaunchNeedsApproval` goes back to the workspace, and Grant stays on
  the peer's own identity, so a workspace cannot approve its own request.
- Refusing Launch from app consoles is right, because consoles run arbitrary
  code. Note it in the spec's CLI section.

**LB-M1 (Medium): "not in the registry" is not the same as "the person's
shell".** A system service's uid is not in the app registry either, and some of
those services reach `portcullis.sock`. For example, `monstratord` (uid 65038)
connects to it first, and it takes links from apps. `may_launch(None, _, true)`
returns Ok, so such a service can send `bypass_policy` and Launch any installed
app with no grant check, with `owner = _monstrator`. Fix: allow
`bypass_policy`, and Launch at all for a caller that isn't a registered app,
only when the peer is a person. Use the same test that `usage::viewer` and
`home_of` use, a login user with a home, and refuse service uids. Add a host
test for a service uid.

### VM-run change sets: 4082ee85b, 33dfc067b, d341f88ba — 2026-12-23

- **4082ee85b, the picture channel.** Mounting the document channel for Screenshot
  or for an app with `screen-capture` does not let anything else arrive on it.
  Every deliver path picks its target by the target's own declarations:
  - OpenFile checks `app_opens(app, mime)`.
  - OpenDownload resolves among the apps that declare the type.
  - DeliverLink needs a grant whose `apps` list names the target.
  - Calendar is fixed.
  - Pictures use `pictures::route`, which takes a screen-capture app or a Screenshot
    that is `installed_by_system`.
  The channel is only a mailbox, so the id special case for Screenshot is
  acceptable. `receives_pictures` is broader than `route`, because it checks only
  the id and not `installed_by_system`, but all the extra case can get is an empty
  channel. The borrow_mut splits are right.
- **33dfc067b, Monitor Delete.** Confirm is bound to the instance the band named,
  and only while it is still listed, and it is a fresh press. **MON-L5 (Low):**
  `key()` acts on `kind.pressed()`, which includes Repeat. A key repeat carries a
  zero activation (tactus_client `repeat()`), so if Enter is still held from
  choosing "Quit App…" in the palette, the repeat takes the band
  (`asking.take()`) and portcullisd refuses the zero press. The band closes and
  nothing is quit. It is safe, but it looks broken. Act on Enter (and Delete)
  only on `KeyEventKind::Down`, and add a test that a Repeat Enter leaves the band
  open.
- **d341f88ba / acb70d6fe, Album exec name.** Nothing to raise.

## LB-M2: `portcullis launch --no-prompt` from any unjailed process as the person (2026-12-24)

Found during the Photos P5 run (cf79ad27f). After LB-H1, `may_launch`
lets `bypass_policy` through only for a caller that is not in the launch
registry and is a person (`is_person`: an unregistered uid ≥ 1000 with a
home). Workspaces and consoles are refused, and that part holds. But
`handle_launch` with `bypass_policy` skips the whole step 1: the
per-person grant, the manifest signature (`manifest_trust::verify`) and,
with them, the restricted-capability rule. So any process that runs
unjailed as the person's uid can launch any tree at
`/var/lib/atrium/apps/<id>`, unsigned, with every capability it names,
including system-only ones, and no sheet. That covers a downloaded binary
run from the login shell, or a script piped into sh. "The person typed
it" is not the same as "a process with the person's uid sent it".

**Medium.** Fix:
- Gate `bypass_policy` on a root-owned developer-mode switch: off by
  default, turned on through a Sigillum sheet in Settings, and logged.
- Even in developer mode, keep the restricted (system-only) capability
  rule and refuse those capabilities to an app that is not
  `installed_by_system`.
- Test: with dev mode off, `--no-prompt` from the person's uid is refused.
  With dev mode on, a manifest naming a system-only capability is still
  refused.
