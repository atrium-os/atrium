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

## N1 storage review (`ebd0276d7`)

atrium-notes `tests/store.rs` passes 7/7. The design findings are taken
in. Writes go through `O_EXCL` 0600 temporaries, then fsync, rename and a
directory fsync. The flock is real and a second opener gets the store
read-only, without cleaning up. The scan reads only `<32hex>.md`
entries whose lstat says regular file, and opens them with
`O_NOFOLLOW`. The index is bounded and refused whole when malformed.
Titles drop bidi characters. No High, no Medium.

Low:

- **N1-L1. The order of delete loses the deletion time on a crash.**
  `delete` renames first and only then `touch`es, and the new mtime is
  never fsynced. If the machine crashes or loses power after the rename
  but before the mtime reaches disk, and the index save is lost too,
  the rebuilt index takes the *last edit* time as the deletion time. A
  note last edited more than 30 days ago is then erased at the next
  start, without ever sitting in Recently deleted. Fix: `touch` the
  file and fsync it *before* the rename, then rename, then fsync both
  directories. Test: delete a note with an old mtime and simulate losing
  the index; it must still be in Recently deleted.
- **N1-L2. Bound the scan.** `open` reads every matching file, up to
  1 MiB each, with no limit on how many. The only writer besides Notes is
  the person's console, so this is cheap to bound. Stop after
  2 × `MAX_NOTES` entries (and about `MAX_ALL` bytes read), and say
  "Notes found more files than it keeps". Open with `O_NONBLOCK` and
  check `fstat` is a regular file after opening, so a FIFO swapped in
  after the lstat can't hang the start.
- **N1-L3. Recently deleted counts toward 64 MiB.** `total()` includes
  deleted notes (and the size of unreadable ones), so a full Recently
  deleted can make Notes "full". That's fine, but the full message
  should say "Empty Recently deleted to make room" when the deleted
  notes are what tips it over.

## N2 window review (`51b4d4711`, with the N1 Lows)

atrium-notes passes, lib 9 and window 6. The N1 Lows are fixed: touch
and fsync come before the rename, the scan is bounded with
`O_NONBLOCK` and an fstat check (with a FIFO test), and the full message
is clear. It's fine that a host test can't catch the reordering. Keep it
on the VM list. Shankar chose (a), with `notes` in the console.

The parts you asked about, where they hold:
- **Save and version.** Saves are ordered on one worker, `Saved` marks
  saved only when the version still matches, and the worker is flushed
  and joined on close.
- **The read-only second instance.** It opens no buffer, so it can't
  edit. Say "read-only, may be out of date" in its status bar, since its
  text cache doesn't follow the writer.

No High.

**N2-M1. Search folds every note on every change.** `rows()` runs
`fold(t)` over the *whole text of every note* each time `settle()` runs,
and `tick` calls `settle` after every edit. With a search active, each
keystroke folds the whole store. Measured with a release build of
`pergola::code::fold`: **775 ms for 64 MiB**, so about 50 ms at 4 MiB.
Typing in one note while the list is filtered stalls the window. Fix:
keep a folded copy per note in the cache (`texts: HashMap<Id, (String,
String)>`), refold only the note that changed, and re-filter only when
the query or a note changes. That doubles the cache to at most 128 MiB,
which fits in 384M. Alternatively, fold on the save worker. Add a
window test that times 100 edits with a search set over about 16 MiB of
notes.

Low:

- **N2-L1. A failing save retries every frame.** After a failure,
  `saving = u64::MAX`, so the next tick sends the same version again,
  because `due` is already true. A lasting failure (ENOSPC, or Full)
  then loops: on every frame it copies the buffer, sends it, the save
  fails, and it sends again. For I/O errors each round also makes a
  temporary. Back off: after a failure, wait 5 s (doubling up to a
  minute) or for the next edit before you try again.
- **N2-L2. `edit_line` slices with ranges it hasn't checked.**
  `lt[..r.start]` and `lt[..r.end]` panic if `f` ever returns a range
  that isn't on a character boundary. The current closures use ASCII
  markers, so they're safe today. Use `lt.get(..r.start)?` and return
  early, so a later closure can't panic the window.

## Recheck and N3 (`5c2707d24`)

atrium-notes passes (lib, window, pick and cli suites). N2-M1 is fixed:
each note has its own folded copy in the cache, and a refilter runs
only when the query changes. 100 edits over about 16 MiB take under 2 s
in a debug build, where the old code ran for more than 10 minutes. L1
(backoff from 5 s up to 60 s, reset by an edit) and L2 (`get()`) are
fixed.

N3 holds. Import reads only a regular file, up to 1 MiB, on the worker.
Export gives a sanitized name. `notes` on a tty escapes C0, DEL, C1 and
bidi characters, so a note can't send an OSC (7770 or otherwise) to the
terminal, and it accepts unique id prefixes of 4 hex characters or more.

**The console PATH change (`/atrium/console:/bin`) adds no reach.** The
console already runs as the app's uid inside the app's jail, so it could
run anything in the bundle by full path before. The PATH change only
saves typing. The toolbox comes first, so a bundle can't shadow `sh` or
`ls` for someone who expects the toolbox. One note for homes.md §4: a
bundle's commands are the app's own code, so the console is exactly as
trusted as the app. That was already true, but the text should say it.

Nothing open on Notes N1–N3 apart from the VM run.
