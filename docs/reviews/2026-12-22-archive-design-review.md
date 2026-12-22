# Archive design review

Reviewed: docs/spec/archive.md at `b3571f17a` on
`claude/project-thread-afs7tj` (proposal, before A0).

The shape is right. The app parses nothing. A one-shot decoder with no
capability, in capability mode, holds only the descriptor. The app
re-checks every name and size and writes with `openat`/`mkdirat`
`O_EXCL|O_NOFOLLOW` under a fresh folder. Links, devices and setuid
bits are dropped, and nested archives aren't opened. There's no RAR,
and every crate goes through licence-audit. No High.

## Medium

**AR-M1. A damaged or cancelled entry leaves a truncated file that looks
whole.** §5 says "never truncates silently", but §4 keeps "what was
written" on Cancel or error. Damaged archives are the common case, so
the file that was being written when the stream broke ends up in the
folder at a plausible size with no sign anything is wrong.
- Write each file as a fresh hidden name (`.<name>.part-<rand>`,
  `O_EXCL`).
- `renameat` it into place only when its bytes reach the declared size,
  and, for zip, match the declared CRC-32, which the app computes itself
  as the bytes arrive. Both values come from the decoder, so this guards
  against damage, not a hostile decoder, and that's the point here.
- On a stop, remove the part file. The band names the entries that
  didn't finish.
- Test: an archive truncated in the middle of an entry, where that
  entry's name never appears in the destination.

## Low

- **AR-L1. Bound the list by bytes as well as by count.** 1,000,000
  entries × 1,024-byte names is about 1 GiB of names, while the app has
  512 MiB, so a crafted list can get the app OOM-killed. Cap the total
  name bytes (say 64 MiB) in the decoder and again in the app, and stop
  the list with words when it is reached. Listing a `.tar.gz` means
  decompressing all of it: bound the list pass by the same 64 GiB
  ratio and the same silence rule, so a tarball of zeros can't keep the
  decoder busy for minutes before anything shows.
- **AR-L2. Mask the modes.** Keep only `0755` for folders and `0755`/`0644`
  for files (the owner's `rwx`, `r-x`/`r--` for group and other).
  Group or other *write* from an archive has no use in a person's
  folder; bsdtar run as non-root does the same (umask).
- **AR-L3. Collisions between kinds.** "A name that repeats gets
  `name 2`" covers file/file. Say what happens when a file `a` is
  followed by `a/b` (or the other way round): the later entries' folder
  becomes `a 2/`, and every entry under it is mapped the same way, with
  a test. Without that rule, a mkdirat EEXIST mid-job is an error path
  nobody tested.
- **AR-L4. The new folder's name comes from the archive's name.** That
  name is a single component: strip `/`, NUL and controls, leave out a
  leading `.`, and cap it at 255 bytes. Stripping the extension can leave
  it empty (`.zip`), so fall back to "Archive".
- **AR-L5. Open one file.** Hand the opener a read-only *descriptor*,
  never the temporary's path, and remove the file as soon as the opener
  has it, not when the window closes. The entry's name (that is, the
  archive's author) picks which app opens it, so it goes through the
  same Files "open with" rules as any file. A bundle or manifest opens
  only through Opifex's install sheet, which shows the signature. The
  title says "from <archive>". The temporary is in Archive's own app
  data, in the persona's key group, which is correct.
- **AR-L6. The password goes only to the decoder**, as stated. Also hold
  it in a zeroized buffer in the app, never in the window's text model
  after it is sent, and never in the "last destinations" data.
- **AR-L7. Packing reads the picked folders** through the picker's
  folder grant. Walk them with `openat(O_NOFOLLOW)` and `fdopendir`,
  store links as links (as stated), and skip FIFOs and devices with
  words, because opening a FIFO blocks. Bound the walk (entries, depth)
  as for extraction.

## §9

Q1: (a), the Rust crates. The app's re-check is the real defence either
way, and memory-safe parsers make a takeover of the decoder much less
likely. Q2: (a) is fine for CLI parity. The workspace's bsdtar already
refuses `..` and absolute paths unless `-P` is given, and doesn't
restore setuid as non-root; that's worth one line in §7. Q3: (a) is
fine, because packing parses nothing untrusted.
