# Music: the person's songs as a library (proposal, 2026-12-24)

Status: proposal, for review and Shankar's answers (§7). The second Tier 2
app of the everyday-apps list (image-viewer.md §8), after Photos
(photos.md), whose shape it follows.

## 1. What other systems do

Apple Music (the Mac app), Windows Media Player and GNOME Rhythmbox show the
person's songs as one library by artist, album and song, with playlists, a
queue, and playback that goes on with the window closed, steered from the
menu bar, media keys and the lock screen. They read tags (ID3, Vorbis
comments, MP4 atoms) and cover art from the files. Most also sell or stream
music; that is not here.

## 2. The Atrium way

1. **The files are the library.** Music shows the persona's `Music` folder
   as it is, with nothing imported. Music keeps only what it derives (the
   tag index, cover thumbnails, playlists, play counts) in its own overlay,
   in the persona's key group.
2. **Music never parses a song.** Tags, cover art and samples come from a
   decode worker in Capsicum, as Player's do (atrium-player.md §2): the
   same `atrium-media-demux` and `atrium-media-decode` crates, plus the
   audio-only formats a library needs (§4). The app holds PCM, short
   checked strings and small pictures.
3. **One folder, granted, read-only.** A person-grantable `music`
   capability mounts the persona's `Music` read-only, as `pictures` does for
   Photos (photos.md §2, PH-M1). Changes (Delete) go through Files on a
   press. Without the grant, Music plays only songs the person picks.
4. **Playing goes on when the window closes.** Music is a background app
   (background-apps.md §3): it stays while it plays, shows in the bar's
   now-playing through choragusd's session (atrium-player-pip-keys.md
   §4.6), takes media keys only through choragusd, and quits when stopped
   with no window.
5. **Persona-scoped.** Work's Music sees Work's Music only.
6. **CLI parity.** `music` in Music's console: `list` (artists, albums,
   songs), `play QUERY`, `pause`, `next`, `queue`, `playlist add/remove`.

## 3. Pieces

| Piece | What it does |
|---|---|
| `atrium-music/` (org.atrium.music) | The window: Artists, Albums, Songs, Playlists; a queue; Now Playing with seek and volume; Show in Files. One instance per persona. |
| `music` capability | portcullisd mounts `<persona home>/Music` read-only at `/atrium/home/Music`, as `pictures` does. Consent sheet: "Your Music folder (to listen to)". |
| `atrium-music-worker` | A separate process in Music's jail, one per job (a song's tags, or its playback), started with only the song's descriptor and its reply pipe (everything else closed with `close_range` before `cap_enter`), `RLIMIT_AS`, `RLIMIT_NOFILE` and a CPU limit per job; a refusal ends it and the next job gets a fresh one, so one song can't poison the next (MU-M1). It answers `Tags` (title, artist, album, album artist, track, disc, year, measured duration, cover bytes) and writes PCM into a ring; it never holds the Lyra stream, which the app writes. Cover bytes go on to the image decoder (`org.atrium.image-decode`), never decoded here. |
| The index | `$HOME/.local/share/atrium-music/index`: one record per song, by identity (dev, ino, birth time), as Photos' (photos.md §10). Covers as 256 px PNGs, 64 MiB cap. `playlists.toml` names songs by identity and by content (MU-M2): a restore makes new inodes, so a record whose (ino, birth) no longer matches is kept when the file at its path has the same content id (Tessera's), or, off Tessera, the same size and hash of its first and last 64 KiB. Same bytes is not the PH-M4 swap; a reused inode with other bytes is still dropped. The same rule holds for Photos' albums. |
| Playback | A Lyra stream (Choragus role `Music`, which only the system-installed org.atrium.music may claim, MU-L2; ducked by calls and alarms), gapless within an album, a queue of at most 10 000 songs. Titles shown in the bar and the lock screen go through `names::shown`; on the lock screen only if the person turned titles on (choragusd's `lock_titles`, off by default, MU-L1). |

## 4. Formats

| format | decoder | licence | in v1 |
|---|---|---|---|
| Opus, Vorbis (Ogg, WebM) | libopus, libvorbis (Player's) | BSD-3 | yes |
| FLAC | libFLAC, or claxon (Rust) | BSD-3 / Apache-2.0 | yes |
| MP3 | minimp3 (C, single header) | CC0 | yes |
| WAV, AIFF | own reader (PCM only) | ours | yes |
| AAC, ALAC (M4A) | Symphonia's are MPL-2.0 (FAAD2 is GPL, fdk-aac isn't permissive) | case by case, behind a build feature until decided (MU-L3) | §7 q2 |

Each is checked with `scripts/licence-audit.py` when it is added. Tags:
ID3v2.3/2.4 (and v1), Vorbis comments, FLAC `PICTURE`, MP4 `ilst` if M4A
is in. Our own tag readers, in safe Rust, with `cargo fuzz` targets, and
these traps closed (MU-M3): ID3v2 synchsafe sizes checked, unsynchronisation
undone within a frame only, compressed and encrypted frames skipped (no
inflate, so no bomb), at most 512 frames, UTF-16 BOM and even length
checked; every Vorbis comment and FLAC `PICTURE` length checked before
anything is allocated, at most 64 comments; MP4 at most 16 box levels, a
64-bit size bounded by the file, no child past its parent.

## 5. Bounds

- At most 100 000 songs indexed per persona; walk as Photos' (no links
  followed, 32 levels).
- A tag string at most 1 KiB, cut and stripped of controls and bidi
  characters (atrium_photos::names); at most 64 tags a song; a cover at
  most 16 MiB read, decoded to 256 px.
- A song longer than 24 hours is refused, by its measured length (samples
  decoded), never by what its header claims. PCM goes through a bounded ring:
  the worker never gets ahead of the stream by more than 2 s.
- One worker job at a time; the walk's tag reading runs only while the
  library window is open or the person asked (`music rescan`).

## 6. Build order

- M0 the worker's formats (FLAC, MP3, WAV) and tag readers, host-tested,
  with fuzz targets; licence audit.
- M1 the `music` capability (shares P1's work for `pictures`).
- M2 the index (reusing atrium-photos' walk and identity; that code moves
  to a shared crate, `atrium-library`).
- M3 playback: worker, ring, Lyra stream, choragusd session, queue.
- M4 the window; `scripts/music-bundle.sh`.
- M5 the `music` command; Fabrica recipe.
- M6 a VM check: grant, walk, tags, play through Lyra, bar now-playing,
  media key pause, window closed keeps playing, Work sees none of
  Personal's.

## 7. Questions for Shankar

1. **How Music sees songs.** The `music` capability for the persona's Music
   folder, read-only and person-granted (recommended, as for Photos); or
   only songs the person picks.
2. **AAC and ALAC (M4A files).** Leave them out of v1 (recommended: no
   permissive mature decoder; files from Apple's stores won't play and are
   shown greyed with a reason); or take Symphonia's decoders under MPL-2.0
   after a case-by-case review.
3. **When the window closes.** Keep playing in the background with the bar's
   now-playing (recommended); or stop when the window closes.

## 8. Review

Design review: docs/reviews/2026-12-24-music-design-review.md. Taken in:
MU-M1 (worker process per job, closed descriptors, limits, no Lyra
stream), MU-M2 (identity by content after a restore, also for Photos),
MU-M3 (tag traps), MU-L1..L3.

## 9. As built: M0 tags (2026-12-24)

`atrium-music-tags/` (`#![forbid(unsafe_code)]`, no dependencies, 7 host
tests): `read(head, tail)` gives title, artist, album, album artist,
track, disc, year and the cover's bytes from ID3v2.3/2.4 (text frames in
Latin-1, UTF-8 and UTF-16 with its BOM; frame and whole-tag
unsynchronisation undone on a copy; extended header skipped by size;
compressed and encrypted frames skipped; at most 512 frames; APIC),
ID3v1 (only what the rest didn't say), FLAC metadata (Vorbis comments,
PICTURE with every length checked) and the Ogg Vorbis or Opus comment
packet (at most 512 pages, a packet at most 1 MiB). The first of each
tag wins. Values are UTF-8, controls and bidi characters removed, cut to
1 KiB; at most 64 comments; a cover at most 16 MiB. Every byte of good
tags changed four ways and every cut is a test (the stand-in for the fuzz
target). After review: the head read is at most 17 MiB (a cover and 1 MiB),
so the tag worker's `RLIMIT_AS` is at least 3 × that (the tag, an
unsynchronised copy and the cover) plus its own; a bad ID3 frame ends the
frame walk but not the read, so FLAC or Ogg tags behind it are still found;
Ogg pages of another stream are skipped; values go through the one shared
rule, `atrium-shown` (also Photos' names). 9 host tests. Not yet: MP4 `ilst` (with M4A, §7 q2), the decoders (FLAC, MP3,
WAV), the worker process.

## 10. As built: M1 the `music` capability (2026-12-24)

- portcullis-toml `Capabilities::music`, person-grantable with the console
  kept (`PERSON_GRANTABLE`), as `pictures`; portcullis-policy's grant diff
  and the sheet's words, "Play the songs in your Music folder (not change
  them)".
- portcullisd (`home::music_mount`, `launch.rs`): the instance's persona's
  Music (the person's for Personal, `~/.atrium/personas/<p>/Music`
  otherwise) mounted nullfs `ro,nosuid,noexec` at `/atrium/home/Music`, the
  persona's files group given for this launch only (once, if the app also
  holds `pictures`). A failure stops the launch. jaild needs nothing new
  (P1-M1's rule covers read-only mounts under the home).

## 11. As built: M2 the index (2026-12-24)

- `atrium-library/` (new, shared with Photos): the bounded walk with links
  never followed, `Identity` (device, inode, birth), `open_found` (only the
  file the walk saw), and `reconcile` over any record kept by identity,
  size and change time (`Kept`). Photos' walk and identity moved there
  (`atrium-photos/src/library.rs` re-exports them), and Photos' reconcile
  is now `atrium_library::reconcile` too. Review: at most 100,000 songs are
  kept (`put` says no past it), so artists and albums are bounded with them.
- `atrium-music/src/library.rs`: kinds FLAC, MP3, WAV, Ogg, Opus (no M4A),
  at most 100,000 songs; a `Song` record holds the worker's `Tags` (text
  only, whether there is a cover, the length) or its refusal. Artists (the
  album artist, else the artist, else "Unknown artist") and albums sorted
  as a person reads them (case and a leading "The" ignored), albums by
  year, songs by disc, track and title; search over title, artist and
  album; refused songs in no list. The index is one JSON record a line,
  written 0600 by a new file renamed over it; at load a line past the
  bounds or holding a control or bidi character is dropped (Music didn't
  write it). 3 host tests; atrium-library 2.

## 12. As built: M3a the decoders (2026-12-24)

`atrium-music-decode/` (`#![forbid(unsafe_code)]`): `Song::open` picks by
the first bytes: FLAC through claxon (Apache-2.0, its Vorbis comments not
read: our tag reader does that), WAV through our own reader (PCM 8/16/24/32
and float 32, `WAVE_FORMAT_EXTENSIBLE` by its subformat, at most 64 chunks
before `data`, a cut last frame dropped, a float that isn't finite read as
silence), else MP3 through nanomp3 (MIT OR Apache-2.0, a safe Rust port of
minimp3; replaces the C minimp3 of §4). Each gives interleaved f32 PCM;
1 to 8 channels, 8 to 192 kHz, a change of channels mid-song is an error,
and past 24 hours of decoded samples is `TooLong` whatever the header
says. Host tests: the three formats of one sine (ffmpeg-made fixtures)
decode alike (FLAC sample for sample), and cuts and scribbles of each are
errors, never panics; WAV's odd cases. Ogg Opus and Vorbis come with the
worker, through Player's `atrium-media-demux`/`-decode`.

## 13. As built: M3b the worker (2026-12-24)

`atrium-music-worker` (a bin of `atrium-music/`, `src/bin/worker.rs`):
`atrium-music-worker <song fd> <socket fd> tags | play <from frame>`. It
closes every descriptor but stdio and its two (`close_range` around them),
sets `RLIMIT_NOFILE` to just past them (room for the ring), `RLIMIT_CPU`
120 s for tags and 4 h for playing, `RLIMIT_AS` 512 MiB and no processes
(Player's `sys::limit_resources`), enters capability mode, and only then
reads the song. The song's descriptor is narrowed to read/seek/fstat and
the ring's to map/fstat before they are passed (Player's `sys::restricted`).

- `tags`: our tag reader over the first 17 MiB and the last 128 bytes,
  then the whole song decoded to measure it; one `Tags` answer, the cover
  after it in 512 KiB pieces.
- `play`: `Opened {rate, channels}`; the app makes a ring of 2 s
  (Player's `PcmRing`) and sends it; frames before `from` are decoded and
  dropped; the worker writes while the ring has room, so it is never more
  than 2 s ahead, and says `Ended {frames}`, then waits for the app to hang
  up. A word from the app while it waits is a hang-up.

The app's side (`atrium_music::worker`) presumes the worker compromised:
every frame is at most 1 MiB with no descriptors, the answer must be the
one expected, rates 8 to 192 kHz, 1 to 8 channels, a length at most 24 h,
a cover at most 16 MiB in pieces that add up exactly, every string passing
the index's own bound (`shown_within`), `Ended` only at the ring's own
write count; a tags job has 180 s, opening 10 s. Anything else kills the
worker (dropping `Worker`) and the song is a broken job; a refusal comes
back in its own bounded words. Host tests run the real worker: tags with a
cover and the measured length, playback sample for sample (whole, from part
way, MP3), refusals, and stand-in workers that quit or babble. Ogg (Opus,
Vorbis) needs an Ogg page reader: Player's demuxer has WebM and MP4 only.

### 13.1 Review of M3a/M3b taken in (2026-12-24)

- M3-M1: Player's `sys::shm_anon` (the PCM ring, and Player's own rings)
  is now `memfd_create(MFD_ALLOW_SEALING)` sealed `F_SEAL_SHRINK |
  F_SEAL_GROW | F_SEAL_SEAL` at once, besides the descriptor passed with
  map/fstat rights only: a worker can't shrink the ring under the app's
  mapping (SIGBUS). Test `whoever_holds_the_ring_can_neither_shrink_nor_grow_it`.
- (a) A tags job no longer decodes: `atrium_music_decode::length` counts
  MP3 frame headers (ID3v2 skipped, a frame counts once the next header
  agrees, then each must match the stream's version/layer/rate, the
  Xing/Info frame left out, TooLong by count), WAV by its data, FLAC by
  STREAMINFO (decoded only when it gives none). Tags CPU 60 s, wall 90 s;
  a job that times out gets one fresh worker, then is refused for good as
  "took too long to read".
- (c) A seek is a new `Playing` (a new worker and ring) from the frame;
  the app never moves the write count.
- (g) The worker checks with fstat that its song is a regular file and its
  socket a socket before it uses them.
- (d) open: frames before `from` are still decoded (bounded by the 4 h CPU
  cap); FLAC seektable and MP3 header seeking later.

## 14. As built: M3c Ogg (2026-12-24)

`atrium-music-decode/src/ogg.rs`: our own Ogg page reader. It reads only
the first logical stream (other serials' pages are stepped over) up to its
end-of-stream page, and checks every page's CRC. A stream must begin with
a BOS page, and a packet cut off by an uncontinued page is an error. A
packet past 1 MiB is dropped without being kept. That is allowed only for
the comment header, which can hold cover art; our tag reader reads that
header from the file instead, and the decoder is given an empty comment
header in its place. An audio packet that large is an error. The output
ends at the last page's granule (RFC 7845 §4.5, Opus pre-skip
subtracted). Decoding goes through Player's `atrium-media-decode` (libopus
and libvorbis, BSD-3), which now has a `video` feature, on by default.
Music builds it without that feature, so dav1d and libvpx are not in
Music's worker; `ldd` shows only libopus and libvorbis. Length: the last
page's granule, read by stepping over page bodies. The host tests decode a
Vorbis fixture and an Opus fixture, each to its exact length. Further
tests cover:

- a 1 MiB+ comment header and another stream's page, which play
  unchanged;
- an oversized audio packet, a bad CRC and a missing BOS, which are
  errors;
- a shorter end granule, which trims the output;
- cuts and scribbles, which never cause a panic;
- the worker's tags and playback of Opus.

## 15. As built: M3d sound out and the queue (2026-12-24)

- Lyra has a `Music` role (`lyra_protocol::wire::Role::Music`, last in
  the enum so older peers keep their numbering). Only
  `wire::MUSIC_APP` (`org.atrium.music`, by the registry's app id) may
  open one: choragusd's `role_allowed`, which also holds the alarm rule
  now, has a test. Calls duck it as they duck Media.
- `atrium_music::play`: a `Deck` holds a queue of at most 10 000 songs and
  plays them into one `Lyra` stream (role Music, 200 ms). When the playing
  song's worker has put its last frame in the ring, the next song's worker
  starts, once per song, so songs of one format follow each other with no
  gap. A song in another format gets a new stream, opened only after the
  old one has played out. A song that won't open, or whose worker breaks,
  is reported as `Refused(place, why)` and skipped; one `pump` skips at
  most 8 such songs and then waits for the next call.
- Tests:
  - a fake source and sink: two songs end to end in one stream, a bad
    song reported, a new stream for 48 kHz, the bounds;
  - the real worker: two WAVs, sample for sample back to back.

### 15.1 Review of M3c/M3d taken in (2026-12-24)

- The MP3 count stops once more than 64 KiB has been stepped over since
  the last frame (after the stream is found), so a file can't make the scan
  crawl through near-headers.
- A new format waits at most 2 s (`DRAIN_WAIT`) for the old stream to play
  out, then opens anyway; `Lyra::drained` is room at least what it was at open.
- The Ogg comment packet, when dropped, is never buffered: its pages are
  read one body (at most 64 KiB) at a time, bounded by the file.
- `role_allowed` trusts the registry's app id; Opifex's catalog refuses
  `org.atrium.*` ids to other publishers (opifex-catalog tests). Also
  asking `installed_by_system` in choragusd needs its jail to mount the
  policy and the apps folder (as arcad's and horreumd's do): owed, Low.

## 16. As built: M4 the window and bundle (2026-12-24)

- `atrium_music::ui`: a `MusicView` (HeaderBar with AppMark, CapsuleTabs
  Songs/Albums/Artists, a QuickAccessBar of Previous, Play/Pause, Next
  and Look for New Music, a StatusBar, the CommandPalette; no accent CTA)
  and a `Run`. The `Run` reconciles the walk with the index, asks for one
  tags job at a time, saves the index every 64 records and at the end, and
  builds the lists:
  - Songs: by title;
  - Albums: by artist, with "The" ignored, then year;
  - an album's songs: by disc and track;
  - Artists, then one artist's albums.
  Songs the worker refused aren't listed. A click on a song plays the list
  as the queue from that song. Back goes to where the album was opened
  from. Keys: Space, Ctrl+Left/Right, Escape. The window logs only counts
  and words, never names.
- `src/bin/atrium-music.rs`: opens the mount, runs the walk and the tags
  jobs on their own threads, and runs the `Deck` in the loop. Each song is
  opened with `open_found`, so it must still be the file the walk saw.
  Pause stops pumping and pauses the stream.
- `atrium.toml`: graphics, audio, `music`, no network, no embeds, 1 GiB.
  `scripts/music-bundle.sh` installs `bin/atrium-music` and
  `bin/atrium-music-worker`.
- Tests:
  - the window headless: the lists, playing from a click, Back, the index
    saved and loaded again, a click on a drawn row;
  - the manifest passes portcullis-toml's validator (app_manifests.rs).
- Not yet: covers (the worker hands them over; they go to the image
  decoder with Photos' session code), seek and the position, Show in
  Files, search in the palette.

## 17. As built: M5 the `music` command and the recipe (2026-12-24)

`music` (`src/bin/music.rs`, `src/cli.rs`), in Music's console, reads only
Music's own index: `songs [ARTIST]` (artist, album, track, title, length,
by album order), `artists`, `refused` (path and the worker's words) and
`forget` (removes the index; the window reads the tags again). Every name,
and each path name by itself, goes through `atrium_shown::shown`.
`recipes/org.atrium.music/recipe.toml` builds `atrium-music`,
`atrium-music-worker` and `music` (needs `c-dev` for libopus/libvorbis).

## 18. M6 the VM check (passed 2026-12-24)

`scripts/vm-music-check.sh` (28 checks) runs Music from alice's grant in its
own jail on a headless frescod, with the real lyrad (`LYRA_DUMP`) and
choragusd, on a guest booted with Vaahana's HDA codec. Three songs (FLAC and
MP3 at 44.1 kHz, Opus at 48 kHz), a file that only looks like an MP3 and a
link to `/etc/master.passwd`. The dump is judged by `scripts/lib/music-tones.py`:
lyrad now logs the mix rate and the dump frame each time it opens the device,
so the dump is read at the rate it was mixed and a song played at the wrong
rate shows as the wrong pitch. Each 50 ms window on each channel counts as a
tone only within 3% of it; the order must be Alpha, Bravo, Charlie on both
channels, each song about 3 s, 90% of each song's span in tune, and no silent
window between Alpha and Bravo. While paused the dump must keep growing
(silence), Music must still run, and a second Space must bring Alpha back.
Review of M4-M6 (2026-12-24) also added host tests: transport, rows and the
palette with no songs or every song refused ask for nothing to play
(`tests/ui.rs`, `play.rs`), and hostile index lines between good ones cost
only themselves (`library.rs`).

Run on the Ubuntu box (amd64 KVM, 2026-12-24) after `vm-automount-check.sh`
(0 failed): 28 ok, 0 failed on run5. The runs before it fixed the check, not
Music: the box has no ffmpeg, so `scripts/lib/music-songs.py` makes the same
songs with GStreamer; choragusd exits unless every one of its socket
directories exists, so the check makes them all (as `lyra-service.sh` does)
and makes sure it is still running; lyrad's and choragusd's `daemon(8)` held
the setup's ssh open, so they run with `-f`; alice's policy folder is 0755,
as portcullisd makes it, or choragusd (as `_choragus`) can't read her audio
grant and refuses Music; the worker is looked for while a song plays too,
since a fast host reads four tags before the first look; and the pause lands
1 s into Alpha, so a second Space finds Alpha still playing.
