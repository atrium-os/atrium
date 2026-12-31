# Columen: programs from the store

Status: design, 2026-12-31, reviewed the same day; built, as §12 says. It builds on [columen-loader.md](columen-loader.md),
[columen-supervisor.md](columen-supervisor.md) and [columen-store.md](columen-store.md).

## 1. What it is for

Every cell's program is in the boot image today: its bytes are read-only data of the supervisor's own program. So
the image grows with every program there is, all of it is in memory for as long as the machine runs, and the more
there is of it the longer a boot takes. After this step a program can be a file on the store. The supervisor
starts the cell from it, and the loader refuses it unless it is, to the byte, the file that the boot image names.

## 2. Who says which file a program is

**The boot image, as today.** The loader keeps the list of hashes that is built into it (loader §3), and that list
alone decides what may run. What moves to the store are the bytes. The store, its disk and whoever carries the
bytes are not believed about anything.

One thing is new. While all files were in the supervisor's program, an entry had its own file and could have no
other. A store that lies could hand out *another program of the list*: the disk driver where an app was asked
for, with the app's capabilities. The hash of each would be on the list. So **`Begin` names the hash that this cell's
file must have**, for every file, wherever it comes from:

- `Begin` with a hash that is not on the list is `NotAllowed` at once, before memory is taken or a byte is read.
- With the last part the loader compares the hash of its own copy with the one `Begin` named, and with nothing else.
- **Until then it only copies and hashes** (C-PG-1). It reads nothing of the file, not even its first header, before the whole hash is right: so
  its ELF reader never meets bytes of the store's or of `fetch`'s making. The length is the plan's too, and a part beyond it is refused.

An entry of the plan has the hash and the length beside its file; a build script writes them, so they can't
differ from the file that was built.

**Not in this step:** a program that is newer than the boot image. That takes a list that is signed, somebody who holds the key,
and a rule against going back to an older one: the verifier's work (system design §2). When it comes, it takes the
list's place, and nothing else here changes.

## 3. Who reads the file

The supervisor does not. It is the parent of the store, of its disk's driver and of the device manager, and
if it waited for the store while the store waited to be started again, both would wait. The loader does not either: it
serves everybody, and calls nobody but the memory manager.

A small cell of its own does, **`fetch`**, and it is the one that calls: *what is wanted next?* The supervisor
answers when it wants something. So the supervisor waits for nobody, and nobody new gets a way to the loader.

| `fetch` holds | |
|---|---|
| the store, the right to read in the directory `programs` | and memory that both share, 64 KiB |
| its way to the supervisor | as every cell |
| the log | what it could not read, in words |

It holds no way to the loader. **What a broken one can do:** hand over wrong bytes, which the loader refuses, or none.
Then the cells whose programs are on the store don't start, and after six such tries they are down
until somebody starts them by hand: whether a file is there or is damaged is only its word. It can't have anything else run, and a cell that runs doesn't
notice.

A shared time is enough for it: the store runs on it while it reads, so whoever is started from the store does not
take the store's time from others.

## 4. Where the files are

In the directory `programs` of the volume, each under **its hash as its name**: SHA-256 in 64 hexadecimal digits. A new
version is a new file beside the old one and never replaces it, so an image that is booted again after an update still finds what it
names. Nobody in the plan has the right to write there. Who puts files there, and takes away those that no image names, is
the installer's matter, later; today it is the tool that makes the volume.

**What is in such a file.** An ELF file, stripped: the loader reads its header and its segments and nothing else, so symbols and
debugging information would only be bytes to carry. Those are a second file of the same build, `debug/HASH` with the hash of the *stripped* program, so that
the two can't be mixed up. No cell of the plan reads it, and a volume needn't have it. It is for a tool that turns the address in an event into a line of source, which is to be
an ordinary cell without rights beside: a reader of DWARF is large, and what it reads may be anybody's. Of that only the name is settled in this step.

## 5. What is said

`fetch` calls the supervisor by the same way as `READY`. From an entry that does not have `fetches` each of these is, as
today, something it had not to say, and its end.

| call | words | meaning |
|---|---|---|
| `NEXT` | none | what is wanted? Nothing was read |
| `PART` | the bytes, 238 words at most | the next part of what was wanted, and what is wanted now? |
| `NONE` | why | it can't be had, and what is wanted now? |

The answer to all three is `WANTED`: from which byte on, the file's length, and its hash. While nothing is wanted, the caller
is held with the Reply object it came by, as one that has stopped is: one cell has one thread, so its entry's place is enough.

- **The supervisor knows what it asked for last**: for which instance and from which byte. An answer for an instance that has been ended
  meanwhile is dropped, whatever it says, and never goes to the instance after it, though that may want the same byte: the answer is what is wanted
  now. So is one to nothing. `fetch` says no number that would have to be believed, and which `fetch` says it is in the badge: one that was ended is nobody.
- A part that is empty, longer than what is left, or not whole though more is to come is what a cell has not to say.
- The supervisor copies the part out of its message and passes it on to the loader at once, in the same turn. Nothing
  is kept in it: the bytes gather in the loader's copy, which nobody else can write (loader §2).
- One file at a time, to its end; then the next entry in the plan's order after it, so that everybody's turn comes.
- `fetch` can be started again at any time. The next one asks, and is told the byte at which the last one stopped.

`fetch` reads 64 KiB at once into the shared memory and hands it on part by part. The store checks each block against its own
hashes. That is no part of the argument here; it only finds damage sooner, and tells it apart from a wrong file.

## 6. A start from the store

As supervisor §4, with these differences:

1. Before `Begin`: if `fetch` is not ready, the start waits, as a driver's for the device manager, and holds no memory meanwhile. If `fetch` is down
   for good, so is the entry. If somebody stopped it by hand, it waits.
2. In place of `File` by the supervisor's own bytes: the entry waits for its parts. It is not due by time.
3. All else is the same: what it is given, `Start`, `READY`, its patience.

| what happens | then |
|---|---|
| there is no such file, or its length is another; it is damaged; its hash is another | the start has failed, which counts: again after 0, 100 ms, 200 ms, 400 ms ..., and down at the sixth within a minute (supervisor §5). The event says which of these it was |
| the store gives no answer, or is being started again | no failure of the entry's, which goes on waiting. `fetch` tries for up to 10 s, says so, and is asked again |
| the store is down for good | as if there were no such file: `fetch` has lost its way there. Who starts the store by hand is told that `fetch` lost its way, and starts it too |
| `fetch` says nothing for 30 s after it was told what is wanted | it is ended for its silence, and the next one goes on with that part |

**Nobody waits unseen.** An entry that waits for its file, or for a `fetch` to ask, says so in its state (`State`, columen-supervisor.md §16), and since when. After 30 s of it there
is an event, once for each start. It counts as no failure.

The order of the plan does not matter: the supervisor starts all entries side by side, one step each in turn, and waits for the `READY` of none
before it goes on with another.

## 7. What has to stay in the boot image

Whatever is needed to read the first file: `fetch`, and everything its calls can lead to, directly or through others. In the
trial's plan that is the store, its disk's driver, the device manager and the log. The plan's check follows the calls, as it does for circles, and
refuses to build a plan in which one of these comes from the store: it would wait for itself. What the supervisor itself calls
while it passes parts on, the loader, the memory manager and the scheduler, is below it and started by the root task from the image. The memory that `fetch` and
the store share is made by the supervisor at its own start. The check refuses a plan too that has an entry from
the store and nobody who `fetches`, or two who do.

For the same reason a machine whose store is broken still has all of these, and whatever else is to be there to mend it has
to be in the image as well: a console and a shell, when there are any.

## 8. What it costs

- **A start that comes again reads again.** The image's bytes were always there. A cell that faults waits for the store now,
  and while that is being started again nothing from the store is. That is why services that others wait for stay in the image until it
  has been measured (§11).
- For each 1904 bytes one call of `fetch` to the supervisor, beside the supervisor's to the loader, which is there today. The
  supervisor's time for a part grows by about one receive and one copy; its other work goes on between two parts.
- A file is hashed once, by the loader, as today.

## 9. What is not in it

Signed lists and programs newer than the image (§2); programs that share pages or are mapped from the store; reading ahead; a compressed file; the
verifier's tickets, which come from the loader's `ExecGrant` as today; `atrium.toml`.

## 10. What is changed

| where | what |
|---|---|
| loader | `Begin` has four more words, the hash; refuses what is not on the list there; compares at the end. Its callers (supervisor, the root task's tests) name it |
| supervisor | an entry's `file` is bytes or a length, with a hash; `fetches`; the three calls; two rules of the plan; a reason in the event of a failed start |
| `fetch` | new crate `columen/cells/fetch`: a library that is tested on the host, and the program |
| store | one more place, `programs` |
| scripts | the volume gets the trial's programs; the loader's list has them |

Nothing in the kernel, its ABI, the root task's program that runs, or the count of `unsafe` blocks.

## 11. Tests

**On the host,** with the real loader, memory manager and scheduler over the small kernel, as the supervisor's are now:

- a cell starts from parts, and its loader's copy is the file; every trap fails once and every answer is lost once;
- another file of the list in its place is refused, likewise one changed byte, a shorter and a longer file; a hash not on the list at `Begin`;
- `fetch` faults, falls silent, or says too much, at every part: the entry goes on with the next `fetch`; an entry is stopped and started by hand at every part, and a late part reaches no other instance;
- the random runs say the three calls too, from every entry;
- plans that must not build: the store from the store, its driver, no `fetch`, two of them;
- `fetch` over a store that is slow, silent, gone, damaged, or answers fewer bytes than asked.

**On a boot:** a cell whose program is nowhere in the image runs, and again after a stop by hand; one whose file has one byte changed never runs, and
the event says why; one whose file isn't there likewise; both are down after their tries, and the rest goes on. The script checks that the
program's bytes are in the volume and not in the image, and that its hash is.

**Planted faults,** at least: the loader compares with the list only; it compares nothing at `Begin`; the supervisor passes a late part on; the plan's check looks at
`fetch` alone and not at whom it calls; the caller that is held isn't let go when something is wanted; a silent `fetch` is waited for for ever.

To be measured under KVM when there is a slot: a start from the image against one from the store, and a restart.

## 12. As built (2026-12-31)

- **The loader** compares with the list at `Begin` and with `Begin`'s hash at the end; `client::Named` is a length and a hash, and `client::begin` takes it.
- **The supervisor's** part is `supervisor/src/fetch.rs`. A `Program` of the plan has `named` and `bytes`, which are `None` for one in the store. The bytes of a
  part are copied out of the message buffer before the loader is called, since that call uses the same buffer.
- **A part is 238 words, or all that is left**, and the bytes behind the file's end in its last word are nought. So the byte on which the next one
  begins is always a whole word's, and there is one right answer for each question. `fetch` waits until it has that many, however few the store gave at once.
- **What the supervisor can't tell from rest:** a `fetch` that said `READY` and never asks. It was asked nothing, so it is not silent. The entries
  that wait for it say so (§6).
- **The state's fifth word** is the time since which an entry waits; the event is `Waits`. A failure is `Wrong::File` with one of six reasons:
  absent, damaged, length, gone, later (never seen in an event), changed.
- **On the boot** there are four entries more: `stored`, whose program is nowhere in the image; `spoiled`, the same program and one byte behind its end,
  which on the volume is another one; `absent`, likewise, and not on the volume; and `fetch`. The changed byte is one that nobody reads, so
  if the hash weren't compared this cell would run and say so.
- **The boot's rule for those that fail each time** is six starts or a few more, and that they are down: with four entries more the software machine sometimes
  takes over a minute for six, and only the failures of the last minute count (supervisor §5). The host's tests hold the number exactly.
