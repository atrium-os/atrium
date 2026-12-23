# Photos: the person's pictures as a library (proposal, 2026-12-23)

Status: proposal, for review and Shankar's answers (§7). The first Tier 2 app
of the everyday-apps list (image-viewer.md §8).

## 1. What other systems do

macOS Photos, Windows Photos and GNOME Shotwell show every picture the person
has as one timeline (by the date taken), with albums, a viewer, light edits
and import from cameras and cards. macOS and Google also index faces and
places, with on-device or cloud models.

## 2. The Atrium way

1. **The files are the library.** Photos shows the persona's `Pictures`
   folder as it is: no import into a private database, no copy. A picture
   saved by Screenshot, the browser or Files is in the library. Photos keeps
   only what it derives (thumbnails, dates, albums) in its own overlay, in
   the persona's key group (AGENTS.md, at-rest rule).
2. **Photos never parses a picture.** Pixels, sizes and the date taken
   (EXIF) come from the jailed `org.atrium.image-decode` worker, as Image
   gets them (image-viewer.md). The app holds decoded, screen-sized pixels
   and small numbers only.
3. **One folder, granted.** A new person-grantable capability, `pictures`,
   mounts the persona's `Pictures` (and nothing else of the home) in Photos'
   jail. Without it Photos shows only pictures the person picks.
4. **Persona-scoped.** Work's Photos sees Work's Pictures only.
5. **CLI parity.** `photos` in Photos' console: `list`, `albums`, `album
   add/remove`, `show ID` (path and date), `thumbs --rebuild`.

## 3. Pieces

| Piece | What it does |
|---|---|
| `atrium-photos/` (org.atrium.photos) | The window: a timeline grid by month, albums, a full-size viewer (Image's tiled drawing), Show in Files, Open with Image, Delete (confirmed on a band; Files has no trash yet). |
| `pictures` capability | portcullisd mounts `<persona home>/Pictures` read-write at `/atrium/home/Pictures` through the persona's files group, as `home-files` does for Files, for this one folder. Person-granted, listed in the consent sheet as "Your Pictures folder". |
| image-decode, `Thumb` + `Meta` | Two new calls on the existing worker: a thumbnail at a given box (≤ 512 px), and the date taken, the size and the orientation from EXIF, bounded (64 KiB of EXIF read, words cut and controls stripped). |
| The index | `$HOME/.local/share/atrium-photos/index` in Photos' overlay: one record per file (inode, size, mtime, date taken, size), thumbnails as PNG files beside it, a 256 MiB cap with oldest-first eviction. Rebuilt from the files at any time. |
| Albums | `albums.toml` in the same folder: names and file identities (path + inode). Exported as a folder of links in Files on request. |

## 4. Bounds

- At most 200 000 pictures indexed per persona; a larger folder is shown
  newest first, the rest named in a band.
- The walk of `Pictures` is `openat` + `O_NOFOLLOW` beneath the mount, at
  most 32 levels, one thumbnail job in the decoder at a time, newest first.
- A file that the decoder refuses is shown as a grey tile with its name and
  the decoder's words; it never stops the walk.

## 5. Not in v1

Faces, places, search by content, sharing links, cloud sync, RAW
development, video (Player plays those), import from cameras and phones
(PTP/MTP) — a stick or card is imported by Files' copy into Pictures today.

## 6. Build order

- P0 the decoder's `Thumb` and `Meta` calls, host-tested, with bounds tests.
- P1 the `pictures` capability in portcullis-toml, portcullis-policy and
  portcullisd's mounts; consent words; jaild policy entry.
- P2 the index and walk (`atrium-photos/src/library.rs`), host-tested on a
  folder of fixtures.
- P3 the window, albums and viewer; `scripts/photos-bundle.sh`.
- P4 the `photos` command; Fabrica recipe.
- P5 a VM check: grant, walk, thumbnails through the decoder, an album,
  delete, Work's Photos sees none of Personal's.

## 7. Questions for Shankar

1. **How Photos sees pictures.** The `pictures` capability for the
   persona's Pictures folder, person-granted (recommended); or only pictures
   the person picks, kept in Photos' own library (a copy).
2. **Edits.** None in v1 beyond rotate, written as a new copy beside the
   original (recommended); or crop and light adjustments too, also as
   copies.
3. **Faces and places.** Left out (recommended: no model and no network);
   or planned for later with an on-device model in its own jail.
