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
| `atrium-music-worker` | In Music's jail, `cap_enter` after setup, like Player's worker: given one open file at a time, answers `Tags` (title, artist, album, album artist, track, disc, year, duration, cover picture bytes) and streams PCM for `Play`. Cover bytes go on to the image decoder (`org.atrium.image-decode`), never decoded here. |
| The index | `$HOME/.local/share/atrium-music/index`: one record per song, by identity (dev, ino, birth time), as Photos' (photos.md §10). Covers as 256 px PNGs, 64 MiB cap. `playlists.toml` names songs by identity. |
| Playback | A Lyra stream (Choragus role `Music`, ducked by calls and alarms), gapless within an album, a queue of at most 10 000 songs. |

## 4. Formats

| format | decoder | licence | in v1 |
|---|---|---|---|
| Opus, Vorbis (Ogg, WebM) | libopus, libvorbis (Player's) | BSD-3 | yes |
| FLAC | libFLAC, or claxon (Rust) | BSD-3 / Apache-2.0 | yes |
| MP3 | minimp3 (C, single header) | CC0 | yes |
| WAV, AIFF | own reader (PCM only) | ours | yes |
| AAC, ALAC (M4A) | Symphonia's are MPL-2.0; no permissive mature C AAC | case by case | §7 q2 |

Each is checked with `scripts/licence-audit.py` when it is added. Tags:
ID3v2.3/2.4 (and v1), Vorbis comments, FLAC `PICTURE`, MP4 `ilst` if M4A
is in. Our own tag readers, in safe Rust, with `cargo fuzz` targets.

## 5. Bounds

- At most 100 000 songs indexed per persona; walk as Photos' (no links
  followed, 32 levels).
- A tag string at most 1 KiB, cut and stripped of controls and bidi
  characters (atrium_photos::names); at most 64 tags a song; a cover at
  most 16 MiB read, decoded to 256 px.
- A song longer than 24 hours is refused. PCM goes through a bounded ring:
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
