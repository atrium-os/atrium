# Notes design review

Reviewed: docs/spec/notes.md at `3b7ee1fca` on `claude/project-thread-afs7tj`
(proposal, before N1). The premise is the same as in the earlier designs:
workspace and console code is an untrusted caller.

The shape is right. The notes live in the persona's app overlay (the at-rest
rule), Notes asks for no network, workers or `home-files`, imports come only
through the picker, writes are atomic, and the bounds are stated. Notes
owns its directory, so rename-based saves avoid Text Editor's torn-save
problem (M1 there).

No High.

## §3 Storage

**N-M1. "Removed" isn't erased on Tessera.** Every autosave writes a new
file, and Tessera keeps `__last_n_commits` (3 snapshots, 7 days by
default) plus dedup'd blobs until GC. So a note that was emptied from
Recently deleted, or text that was edited away, stays on disk inside the
persona's key group for up to about a week. On plain storage it stays
until the blocks are reused. That is acceptable for notes, since it is
still the persona's key group, but the UI must not promise more than it
does. "Empty Recently deleted" should say "removes them from Notes"
rather than "for good" or "erased". §3 should state the retention. Real
erasure is locked notes later (an Arca key, crypto-erase) or removing
the persona.

**N-M2. One writer.** `instances = "single"` is per persona, but a
crash-restart race, or the person's console in Notes' jail (see §6),
can make two processes write the index and notes. Each rename is
atomic, but two writers can still lose each other's index updates. Take
an `flock` on `$HOME/notes/.lock` at start. A second instance shows
"Notes is open elsewhere" and is read-only.

Low:

- **N-L1. What the scan accepts.** At start, list only regular files named
  `^[0-9a-f]{32}\.md$`, opened with `O_NOFOLLOW` and checked with `fstat`
  as regular files. Skip anything else, and remove stale temporaries that
  match Notes' own temp pattern without counting them toward the bounds.
- **N-L2. The deletion time must survive losing the index.** `rename`
  keeps the mtime, so a rebuilt index can't tell when a note was deleted
  and would either purge it at once or never. Set the file's mtime to
  the deletion time on the move (`futimens`), or keep a small
  `deleted/<id>.when`.
- **N-L3. A full Recently deleted shouldn't block Delete.** At 4096, have
  Delete offer "the oldest deleted note is removed" in a band rather than
  refusing, as Passwords does now.
- **N-L4. Save off the UI thread, and less often for big notes.**
  `fsync` of the file and the directory on every pause can stall typing.
  Save on a worker thread in order. For notes over about 64 KiB, save at
  most every 10 s while typing goes on (and always on switch, hide and
  close), so a 1 MiB note isn't rewritten on every pause.
- **N-L5. Titles from imported text.** Strip bidi and control characters
  from shown titles and row snippets (as Monitor's `shown_name` does), so
  an imported file can't make one note look like another.
- **N-L6. Reuse the fixed folding.** Search should use Text Editor's
  case and accent folding after its M3 fix (İ, ẞ), not a new one.

## §6 The command

I agree with (a): no workspace command and no relay. But Shankar's
standing rule is that the CLI can do everything the GUI does, and (a) as
written leaves no CLI. There is a cheap route that adds no new trust:
**a `notes` binary in Notes' bundle, for Notes' own console.**
homes.md H5 gives a third-party app, and an app that isn't
system-granted, a console in its own jail as its own uid. Run there,
`notes list | show ID | new | export ID | import FILE` works on the same
store, with the same `flock` (N-M2), the same bounds and the same
atomic writes as the window, and a workspace still reaches nothing.
That means Notes is not system-granted, which suits it: it holds only
the person's own data, and the console exists so the person can reach
their data by hand. Put that as the answer to §8 Q2, rather than (b) or
(c).

(c), a Notes folder in home, gives up the per-app privacy for every app
with `home-files` and every workspace given the folder. I agree it is
not the default.

## §8 questions

Q1 (where notes live): the private store, as you recommend. Q3 (locked
notes): later, and then built as Arca crypto-erase, which is also the
honest answer to N-M1.
