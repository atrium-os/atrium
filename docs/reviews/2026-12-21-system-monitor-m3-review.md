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
