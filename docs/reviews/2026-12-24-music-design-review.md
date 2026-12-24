# Music design review (docs/spec/music.md, 72268de81), 2026-12-24

Reviewer: the everyday-apps adversarial review thread. Ranked High, Medium or
Low. I edited no code.

It follows Photos, which is right: read-only and person-granted, nothing
parsed in the app, persona-scoped, with a CLI. The questions asked first.

## (1)/(2) Worker in Music's jail under Capsicum, or a system decoder

Capsicum in the app's jail is acceptable, and it is consistent with Shankar's
choice for Player's decoder (Capsicum, not a system worker). A separate uid
would only add a second fence behind Capsicum, since the worker is handed the
file's fd either way. Make the fence real (MU-M1, Medium):
- The worker is a separate process. Before `cap_enter`, `close_range` all but
  the song fd and the reply pipe, and set RLIMIT_AS, RLIMIT_CPU per job and
  RLIMIT_NOFILE. **It never holds the Lyra stream.** PCM goes to the app over
  the bounded ring, and the app writes to Lyra. Say so in §3.
- Tags and PCM come from one worker process per job, not one long-lived one,
  or a crafted song can poison what the next song's tags say. Or else:
  restart the worker after any refusal.
- Cover bytes go on to image-decode capped at 16 MiB (as written), and the
  app never decodes them itself.

## (3) Playlists by identity across a restore: MU-M2 (Medium; it applies to Photos' albums too)

BK_RESTORE makes new inodes and birth times. With "drop on mismatch", every
playlist and every Photos album empties after a restore, or after a copy to a
new machine (B4). That is quiet data loss. Tessera is content-addressed, so
use the file's content id as the identity that survives, with (dev, ino,
birth) as the fast path:
- On a mismatch of (ino, birth), look for a file with the same content id,
  and adopt that file. Same bytes means the same song or picture, so this is
  not the PH-M4 swap.
- Off Tessera (no content id), fall back to (path, size, a hash of the first
  and last 64 KiB), and say in the spec that a mismatch is dropped.
Add a test that a restore-like change (new inode, same bytes) keeps a
playlist entry, while a new file reusing the same inode does not.

## MU-M3 (Medium): tag readers, bound each format's traps

"Our own readers in safe Rust, with fuzz targets" is right. Spell out the
bounds that matter:
- **ID3v2**: synchsafe sizes, checked against the file. Undo unsynchronisation
  within the frame's bound. **Skip compressed (zlib) and encrypted frames**:
  no inflate in the worker, which rules out a decompression bomb. Bound the
  frame count. For text encodings 0..3, UTF-16 needs a BOM and has an odd
  length checked. Handle APIC's MIME and description bounds before the
  picture's.
- **Vorbis comments and FLAC PICTURE**: every u32 length is checked against the
  bytes that remain before allocating, and the comment count is capped (64).
- **MP4 ilst, if M4A is in**: box depth capped, the 64-bit `largesize` handled
  and bounded, and no box that runs past its parent.
- The 24-hour bound uses the duration the decoder measures, not the
  header's claim. A header that claims 1 h but streams forever stops at the
  ring's cap.

## Lows

- **MU-L1: tags are attacker text in system chrome.** The bar's now-playing and
  the lock screen show title and artist strings, so they go through
  `names::shown`, PH2-L2's list included. Decide whether the lock screen shows
  titles (a privacy choice, as for Clock's labels). Default off, or a setting.
- **MU-L2: the Choragus role `Music`.** Say who may claim it (Music's
  installed_by_system id only), so that another app can't take its ducking
  class or the media keys.
- **MU-L3, §7 q2:** for AAC, FAAD2 is GPL and fdk-aac's licence isn't
  permissive, so Symphonia (MPL-2.0) is the only route. MPL is file-level and
  acceptable for an unmodified crate under LICENSING-POLICY's case-by-case
  rule. That is Shankar's call. Keep it behind a cargo feature, so it isn't
  in the build until he says yes.
