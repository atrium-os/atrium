//! Server-side text: font registry + lazy R8 atlas + shaping.
//!
//! M6.3 moves the text stack from per-app to per-server. Apps no
//! longer link rustybuzz / swash, ship font files, or build their
//! own atlases. They `OP_FONT_OPEN` a font by name and
//! `OP_TEXT_RUN_INSTALL` runs by passing a UTF-8 string; the server
//! shapes, rasterizes lazily into a per-(font, size) atlas, and
//! emits the equivalent `GlyphRunParams` into the target window's
//! scene state.
//!
//! Atlas growth model: each (font_id, size) gets one R8 atlas slot
//! at a fixed reserved id. The atlas is grown by re-uploading whole;
//! steady state has no growth (all printable codepoints land on first
//! exposure). Future M6.4 will add eviction + page splits.
//!
//! Slot id allocation: server-managed slots live in the reserved
//! range `0xF000_0000..=0xFFFF_FFFF`. Client slot ids stay below.
//!
//! Font search path: `/usr/local/share/fonts/`, the installer's folders
//! under `/usr/share/fonts/atrium/` (`FONT_DIRS`), then
//! `$ATRIUM_FONT_PATH` (colon-separated). The POC ships a tiny
//! built-in registry that maps `"DejaVuSansMono"` and `"system-mono"`
//! to a single discoverable TTF.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use fresco_protocol::{GlyphInstance, GlyphRunParams};
use fresco_text::{shape_and_rasterize, GlyphAtlas};

/// Reserved slot-id range owned by the server's text stack. Client
/// slot ids must stay below this floor; the atlas manager allocates
/// upward from `SERVER_SLOT_BASE`.
pub const SERVER_SLOT_BASE: u32 = 0xF000_0000;

/// Atlas page dimensions. 1024² R8 = 1 MiB per (font, size); enough
/// for ~600 64-px glyphs which covers Latin + Greek + Cyrillic for one
/// font at one size. CJK / emoji will need page splits (M6.4).
const ATLAS_W: u32 = 1024;
const ATLAS_H: u32 = 1024;

#[derive(Debug)]
pub struct FontMetrics {
    pub units_per_em: u32,
    pub ascent_units: i32,
    pub descent_units: i32,
    /// Per-glyph advance in font-design units for monospace fonts;
    /// 0 if the font is proportional. Detected by comparing the
    /// advances of `M`, `i`, `.` — equal => monospace.
    pub mono_advance_units: i32,
}

struct LoadedFont {
    name:     String,
    bytes:    Arc<[u8]>,
    metrics:  FontMetrics,
    refcount: u32,
    /// Has colour glyphs (COLR and CPAL): emoji go on a colour atlas.
    color:    bool,
}

/// A colour atlas page (docs/spec/fonts.md §6): RGBA8 colour glyphs of one
/// (font, size) page, slot `color_atlas_slot` of that page's. Filled
/// shelf by shelf; when full it starts again empty (runs that still name
/// old places draw wrong until they are shaped again, as after the mono
/// page's compaction).
struct ColorPage {
    slot_id: u32,
    pixels:  Vec<u8>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    /// (font, size key, glyph id, foreground) to its place.
    glyphs:  HashMap<(u32, u32, u32, u32), GlyphCacheEntry>,
    allocated_on_gpu: bool,
    needs_full_resync: bool,
    dirty: Option<(u32, u32, u32, u32)>,
}

const COLOR_W: u32 = fresco_protocol::color_atlas_dims(ATLAS_W, ATLAS_H).0;
const COLOR_H: u32 = fresco_protocol::color_atlas_dims(ATLAS_W, ATLAS_H).1;

impl ColorPage {
    fn new(slot_id: u32) -> Self {
        ColorPage { slot_id, pixels: vec![0; (COLOR_W * COLOR_H * 4) as usize], shelf_x: 1, shelf_y: 1, shelf_h: 0, glyphs: HashMap::new(), allocated_on_gpu: false, needs_full_resync: false, dirty: None }
    }

    fn ensure(&mut self, font_id: u32, size_px: f32, gid: u16, fg: [f32; 4], bytes: &[u8], clock: u64) -> Option<GlyphCacheEntry> {
        let fgk = u32::from_le_bytes(fg.map(|v| (v.clamp(0.0, 1.0) * 255.0) as u8));
        let key = (font_id, (size_px * 100.0) as u32, gid as u32, fgk);
        if let Some(e) = self.glyphs.get_mut(&key) {
            e.last_used = clock;
            return Some(*e);
        }
        let bm = atrium_colr::render(bytes, gid as u32, size_px, fg)?;
        let (w, h) = (bm.width, bm.height);
        if w + 2 > COLOR_W || h + 2 > COLOR_H {
            return None;
        }
        if self.shelf_x + w + 1 > COLOR_W {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + h + 1 > COLOR_H {
            // Full: start again.
            self.pixels.fill(0);
            self.glyphs.clear();
            (self.shelf_x, self.shelf_y, self.shelf_h) = (1, 1, 0);
            self.needs_full_resync = true;
        }
        let (u, v) = (self.shelf_x, self.shelf_y);
        for row in 0..h {
            let src = &bm.rgba[(row * w * 4) as usize..((row + 1) * w * 4) as usize];
            let d = (((v + row) * COLOR_W + u) * 4) as usize;
            self.pixels[d..d + src.len()].copy_from_slice(src);
        }
        self.shelf_x += w + 1;
        self.shelf_h = self.shelf_h.max(h);
        self.dirty = Some(match self.dirty {
            None => (u, v, u + w, v + h),
            Some((a, b, c, d)) => (a.min(u), b.min(v), c.max(u + w), d.max(v + h)),
        });
        let e = GlyphCacheEntry { atlas_u: u, atlas_v: v, atlas_w: w, atlas_h: h, bearing_x: bm.left as f32, bearing_y: bm.top as f32, advance: 0.0, last_used: clock };
        self.glyphs.insert(key, e);
        Some(e)
    }

    fn drain(&mut self) -> Option<PendingAtlasUpload> {
        let (x0, y0, x1, y1) = self.dirty.take()?;
        if !self.allocated_on_gpu || self.needs_full_resync {
            self.allocated_on_gpu = true;
            self.needs_full_resync = false;
            return Some(PendingAtlasUpload::Full { slot_id: self.slot_id, width: COLOR_W, height: COLOR_H, pixels: self.pixels.clone(), rgba: true });
        }
        let (w, h) = (x1 - x0, y1 - y0);
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for row in y0..y1 {
            let s = ((row * COLOR_W + x0) * 4) as usize;
            out.extend_from_slice(&self.pixels[s..s + (w * 4) as usize]);
        }
        Some(PendingAtlasUpload::Region { slot_id: self.slot_id, dst_x: x0, dst_y: y0, width: w, height: h, pixels: out })
    }
}

#[derive(Debug, Clone, Copy)]
struct GlyphCacheEntry {
    atlas_u: u32,
    atlas_v: u32,
    atlas_w: u32,
    atlas_h: u32,
    /// `dx0` from fresco-text — pen-position offset (`pen_x +
    /// glyph_left`). With single-codepoint shaping this collapses to
    /// the glyph's left bearing because `pen_x = 0`.
    bearing_x: f32,
    /// `-dy0` — baseline-to-top, in pixels (positive when the glyph
    /// extends above the baseline).
    bearing_y: f32,
    /// Pen-advance for this glyph in pixels. For monospace fonts this
    /// is the font's `cell_w`; for proportional fonts it varies.
    advance:   f32,
    /// Logical-clock LRU stamp: bumped on every cache hit. Eviction
    /// drops the lowest stamps when the page can't fit a new glyph.
    last_used: u64,
}

struct AtlasPage {
    pixels:  Vec<u8>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    /// `(font_id, size_round, codepoint) → entry`. Keyed by integer
    /// size (px*100 rounded) to dedupe near-equal float sizes.
    glyphs:  HashMap<(u32, u32, u32, u32), GlyphCacheEntry>,  // (font, size, weight, cp)
    /// Server slot id this page is bound to.
    slot_id: u32,
    /// Whether the slot's GPU image has been allocated yet. False
    /// until the first PendingAtlasUpload::Full has been drained;
    /// after that, partial-region uploads suffice.
    allocated_on_gpu: bool,
    /// Bbox of pixels modified since the last drain. None means no
    /// changes pending. After a drain the bbox resets.
    dirty_bbox: Option<(u32, u32, u32, u32)>,
    /// Set after `evict_and_compact` rewrites the entire pixels
    /// buffer; forces the next drain to ship a Full upload (every
    /// glyph moved on the GPU side too).
    needs_full_resync: bool,
}

impl AtlasPage {
    fn new(slot_id: u32) -> Self {
        Self {
            pixels:  vec![0u8; (ATLAS_W * ATLAS_H) as usize],
            shelf_x: 1, shelf_y: 1, shelf_h: 0,
            glyphs:  HashMap::new(),
            slot_id,
            allocated_on_gpu: false,
            dirty_bbox: None,
            needs_full_resync: false,
        }
    }

    /// Drop the bottom `evict_pct` of the LRU and re-shelf-pack the
    /// survivors into a freshly-zeroed page. Survivor pixels are
    /// copied from the old atlas *into a side buffer* before we wipe
    /// `pixels`, then written back into the new packing — no
    /// re-rasterization, no per-glyph raster cache.
    ///
    /// Marks the page as needing a Full upload on next drain (every
    /// glyph moved on the GPU side too).
    fn evict_and_compact(&mut self, evict_pct: u32) {
        type GKey = (u32, u32, u32, u32);  // (font_id, size_key, weight, codepoint)
        let mut by_lru: Vec<(&GKey, &GlyphCacheEntry)> =
            self.glyphs.iter().collect();
        by_lru.sort_by(|a, b| b.1.last_used.cmp(&a.1.last_used)); /* newest first */
        let keep_n = ((by_lru.len() as u64
                       * (100 - evict_pct as u64) + 99) / 100) as usize;

        /* Capture survivor pixel blocks from the existing atlas
         * before we wipe it. (key, entry, pixel_bytes_or_empty). */
        let mut survivors: Vec<(GKey, GlyphCacheEntry, Vec<u8>)> =
            Vec::with_capacity(keep_n);
        for (k, e) in by_lru.into_iter().take(keep_n) {
            let bytes = if e.atlas_w == 0 || e.atlas_h == 0 {
                Vec::new()
            } else {
                let mut b = Vec::with_capacity((e.atlas_w * e.atlas_h) as usize);
                for row in 0..e.atlas_h {
                    let s = ((e.atlas_v + row) * ATLAS_W + e.atlas_u) as usize;
                    b.extend_from_slice(&self.pixels[s..s + e.atlas_w as usize]);
                }
                b
            };
            survivors.push((*k, *e, bytes));
        }
        let dropped = self.glyphs.len() - survivors.len();

        for px in &mut self.pixels { *px = 0; }
        self.shelf_x = 1; self.shelf_y = 1; self.shelf_h = 0;
        let mut new_map: HashMap<GKey, GlyphCacheEntry> =
            HashMap::with_capacity(survivors.len());

        for (key, mut e, src) in survivors {
            let gw = e.atlas_w; let gh = e.atlas_h;
            if gw == 0 || gh == 0 {
                new_map.insert(key, e);
                continue;
            }
            if self.shelf_x + gw + 1 > ATLAS_W {
                self.shelf_x = 1;
                self.shelf_y += self.shelf_h + 1;
                self.shelf_h = 0;
            }
            if self.shelf_y + gh + 1 > ATLAS_H { break; }
            if gh > self.shelf_h { self.shelf_h = gh; }
            for row in 0..gh {
                let dst = ((self.shelf_y + row) * ATLAS_W
                           + self.shelf_x) as usize;
                let s = (row * gw) as usize;
                self.pixels[dst..dst + gw as usize]
                    .copy_from_slice(&src[s..s + gw as usize]);
            }
            e.atlas_u = self.shelf_x;
            e.atlas_v = self.shelf_y;
            new_map.insert(key, e);
            self.shelf_x += gw + 1;
        }

        self.glyphs = new_map;
        self.needs_full_resync = true;
        self.dirty_bbox = Some((0, 0, ATLAS_W, ATLAS_H));
        log::info!("evicted {dropped} glyph(s) from atlas slot={}; \
                    {} survivors repacked", self.slot_id, self.glyphs.len());
    }

    fn mark_dirty(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let (x1, y1) = (x + w, y + h);
        self.dirty_bbox = Some(match self.dirty_bbox {
            None => (x, y, x1, y1),
            Some((px0, py0, px1, py1)) =>
                (px0.min(x), py0.min(y), px1.max(x1), py1.max(y1)),
        });
    }

    /// Slice the dirty bbox out of `pixels` into a tightly-packed
    /// (no row stride) buffer ready for `upload_texture_region`.
    /// Returns `(dst_x, dst_y, w, h, bytes)`.
    fn extract_dirty(&self) -> Option<(u32, u32, u32, u32, Vec<u8>)> {
        let (x0, y0, x1, y1) = self.dirty_bbox?;
        let w = x1 - x0;
        let h = y1 - y0;
        let mut out = Vec::with_capacity((w * h) as usize);
        for row in y0..y1 {
            let start = (row * ATLAS_W + x0) as usize;
            let end   = start + w as usize;
            out.extend_from_slice(&self.pixels[start..end]);
        }
        Some((x0, y0, w, h, out))
    }

    /// Rasterize `codepoint` from `font_bytes` at `size_px` and pack
    /// into the atlas, returning the cache entry. Idempotent — repeat
    /// calls for the same triple return the cached entry without
    /// re-rasterizing.
    fn ensure(
        &mut self,
        font_id: u32, size_px: f32, weight: u16, codepoint: u32,
        font_bytes: &[u8],
        clock: u64,
    ) -> Option<GlyphCacheEntry> {
        let size_key = (size_px * 100.0) as u32;
        let key = (font_id, size_key, weight as u32, codepoint);
        if let Some(e) = self.glyphs.get_mut(&key) {
            e.last_used = clock;
            return Some(*e);
        }

        let s = char::from_u32(codepoint)?.to_string();
        let atlas: GlyphAtlas = shape_and_rasterize(font_bytes, &s, size_px, weight as f32).ok()?;
        /* Whitespace (space, tab) shapes to a positive advance with no
         * rasterized glyph — `atlas.glyphs` is empty. Still cache the
         * advance so the layout loop progresses correctly. */
        let Some(&q) = atlas.glyphs.first() else {
            let entry = GlyphCacheEntry {
                atlas_u: 0, atlas_v: 0, atlas_w: 0, atlas_h: 0,
                bearing_x: 0.0, bearing_y: 0.0,
                advance: atlas.advance,
                last_used: clock,
            };
            self.glyphs.insert(key, entry);
            return Some(entry);
        };
        let su0 = (q.u0 * atlas.width  as f32).round() as u32;
        let sv0 = (q.v0 * atlas.height as f32).round() as u32;
        let su1 = (q.u1 * atlas.width  as f32).round() as u32;
        let sv1 = (q.v1 * atlas.height as f32).round() as u32;
        let gw = su1.saturating_sub(su0);
        let gh = sv1.saturating_sub(sv0);
        if gw == 0 || gh == 0 {
            /* Whitespace / no-render glyph. Cache an empty entry with
             * just the advance so the layout loop still progresses. */
            let entry = GlyphCacheEntry {
                atlas_u: 0, atlas_v: 0, atlas_w: 0, atlas_h: 0,
                bearing_x: 0.0, bearing_y: 0.0,
                advance: atlas.advance,
                last_used: clock,
            };
            self.glyphs.insert(key, entry);
            return Some(entry);
        }

        if self.shelf_x + gw + 1 > ATLAS_W {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + gh + 1 > ATLAS_H {
            /* Page exhausted — evict the oldest 25% of glyphs by LRU
             * stamp, repack, and retry. The new glyph itself is the
             * most-recently-used (clock just bumped before this call)
             * so it can't be evicted by its own miss. */
            self.evict_and_compact(25);
            if self.shelf_x + gw + 1 > ATLAS_W {
                self.shelf_x = 1;
                self.shelf_y += self.shelf_h + 1;
                self.shelf_h = 0;
            }
            if self.shelf_y + gh + 1 > ATLAS_H {
                log::warn!("atlas page slot={} still doesn't fit U+{:04X} \
                            after eviction; dropping",
                           self.slot_id, codepoint);
                return None;
            }
        }
        if gh > self.shelf_h { self.shelf_h = gh; }

        for row in 0..gh {
            for col in 0..gw {
                let src = (((sv0 + row) * atlas.width + (su0 + col)) * 4) as usize;
                let dst = ((self.shelf_y + row) * ATLAS_W
                           + (self.shelf_x + col)) as usize;
                self.pixels[dst] = atlas.pixels[src + 3];
            }
        }

        let entry = GlyphCacheEntry {
            atlas_u: self.shelf_x,
            atlas_v: self.shelf_y,
            atlas_w: gw,
            atlas_h: gh,
            bearing_x: q.dx0,
            bearing_y: -q.dy0,
            advance: atlas.advance,
            last_used: clock,
        };
        self.glyphs.insert(key, entry);
        self.mark_dirty(self.shelf_x, self.shelf_y, gw, gh);
        self.shelf_x += gw + 1;
        Some(entry)
    }
}

/// Glyph-cache keys for glyphs placed by id (shaped runs) carry this bit,
/// so they never meet the codepoint keys of the per-character path.
const GLYPH_KEY: u32 = 0x8000_0000;

impl AtlasPage {
    /// Rasterize glyph `gid` of `font_bytes` (a shaped run's glyph) and
    /// pack it, like `ensure` does for a codepoint. The advance comes from
    /// the shaper, so the entry's is 0.
    fn ensure_glyph(
        &mut self,
        font_id: u32, size_px: f32, weight: u16, gid: u16,
        font_bytes: &[u8],
        clock: u64,
    ) -> Option<GlyphCacheEntry> {
        let key = (font_id, (size_px * 100.0) as u32, weight as u32, GLYPH_KEY | gid as u32);
        if let Some(e) = self.glyphs.get_mut(&key) {
            e.last_used = clock;
            return Some(*e);
        }
        let font = swash::FontRef::from_index(font_bytes, 0)?;
        let mut ctx = swash::scale::ScaleContext::new();
        let mut scaler = ctx.builder(font).size(size_px).hint(true).variations(&[("wght", weight as f32)]).build();
        let img = swash::scale::Render::new(&[swash::scale::Source::Outline])
            .format(swash::zeno::Format::Alpha)
            .render(&mut scaler, swash::GlyphId::from(gid));
        let empty = GlyphCacheEntry { atlas_u: 0, atlas_v: 0, atlas_w: 0, atlas_h: 0, bearing_x: 0.0, bearing_y: 0.0, advance: 0.0, last_used: clock };
        let Some(img) = img else {
            self.glyphs.insert(key, empty);
            return Some(empty);
        };
        let (gw, gh) = (img.placement.width, img.placement.height);
        if gw == 0 || gh == 0 {
            self.glyphs.insert(key, empty);
            return Some(empty);
        }
        if self.shelf_x + gw + 1 > ATLAS_W {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + 1;
            self.shelf_h = 0;
        }
        if self.shelf_y + gh + 1 > ATLAS_H {
            self.evict_and_compact(25);
            if self.shelf_x + gw + 1 > ATLAS_W {
                self.shelf_x = 1;
                self.shelf_y += self.shelf_h + 1;
                self.shelf_h = 0;
            }
            if self.shelf_y + gh + 1 > ATLAS_H {
                log::warn!("atlas page slot={} still doesn't fit glyph {gid} after eviction; dropping", self.slot_id);
                return None;
            }
        }
        if gh > self.shelf_h { self.shelf_h = gh; }
        for row in 0..gh {
            let dst = ((self.shelf_y + row) * ATLAS_W + self.shelf_x) as usize;
            let src = (row * gw) as usize;
            self.pixels[dst..dst + gw as usize].copy_from_slice(&img.data[src..src + gw as usize]);
        }
        let entry = GlyphCacheEntry {
            atlas_u: self.shelf_x, atlas_v: self.shelf_y, atlas_w: gw, atlas_h: gh,
            bearing_x: img.placement.left as f32, bearing_y: img.placement.top as f32,
            advance: 0.0, last_used: clock,
        };
        self.glyphs.insert(key, entry);
        self.mark_dirty(self.shelf_x, self.shelf_y, gw, gh);
        self.shelf_x += gw + 1;
        Some(entry)
    }
}

/// One step of a laid-out run.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    /// A character of the run's own font, drawn on its own (the
    /// per-character path Pergola's measuring matches).
    Cp(u32),
    /// A shaped glyph: of a fallback face, or of a complex script, where
    /// characters only make sense shaped together. Offsets and advance in
    /// pixels, `dy` down.
    Glyph { font: u32, gid: u16, dx: f32, dy: f32, adv: f32 },
}

/// Pending atlas upload generated by a `shape_text_run` call. The
/// first upload for a (font, size) page is `Full` — it allocates the
/// GPU image and seeds it. Subsequent uploads are `Region` — patch
/// just the rectangle that grew since the last drain.
#[derive(Debug)]
pub enum PendingAtlasUpload {
    Full {
        slot_id: u32,
        width:   u32,
        height:  u32,
        pixels:  Vec<u8>,
        /// RGBA8 (a colour atlas), else R8.
        rgba:    bool,
    },
    Region {
        slot_id: u32,
        dst_x:   u32,
        dst_y:   u32,
        width:   u32,
        height:  u32,
        pixels:  Vec<u8>,
    },
}

/// Where the interface fonts ("system-sans", "system-mono", "system-icons") are looked for, in
/// order. The `/usr/share/fonts/atrium` ones are where the installer puts them.
const FONT_DIRS: &[&str] = &[
    "/usr/local/share/fonts",
    "/usr/local/share/fonts/ibm-plex",
    "/usr/local/share/fonts/phosphor",
    "/usr/local/share/fonts/dejavu",
    "/usr/share/fonts/atrium/ibm-plex",
    "/usr/share/fonts/atrium/phosphor",
    "/mnt/host/test-assets",
];

pub struct TextEngine {
    next_font_id: u32,
    next_slot_id: u32,
    fonts:  HashMap<u32, LoadedFont>,
    /// `(font_id, size_key) → AtlasPage`. Each (font, size) gets
    /// its own page; future M6.4 will share pages across sizes via
    /// signed-distance-field rendering.
    pages:  HashMap<(u32, u32), AtlasPage>,
    /// Colour pages, by the same key as `pages`.
    color_pages: HashMap<(u32, u32), ColorPage>,
    search_paths: Vec<PathBuf>,
    /// System font library faces loaded as fallbacks: library id to font id.
    fallbacks: HashMap<usize, u32>,
    /// Monotonic LRU clock. Each `ensure()` call bumps it; entries
    /// stamp `last_used` from this. Eviction sorts by `last_used`.
    lru_clock: u64,
}

impl TextEngine {
    pub fn new() -> Self {
        let mut paths: Vec<PathBuf> = FONT_DIRS.iter().map(PathBuf::from).collect();
        if let Ok(extra) = std::env::var("ATRIUM_FONT_PATH") {
            paths.extend(extra.split(':').map(PathBuf::from));
        }
        Self {
            next_font_id: 1,
            next_slot_id: SERVER_SLOT_BASE,
            fonts: HashMap::new(),
            pages: HashMap::new(),
            color_pages: HashMap::new(),
            search_paths: paths,
            fallbacks: HashMap::new(),
            lru_clock: 0,
        }
    }

    /// Resolve `name` against the server's font registry + search
    /// path. Returns `(font_id, metrics)`. `font_id == 0` means
    /// not found.
    pub fn open(&mut self, name: &str) -> Option<(u32, FontMetrics)> {
        /* Existing-font dedup: bump refcount, reuse id. */
        if let Some((&fid, _)) = self.fonts.iter().find(|(_, f)| f.name == name) {
            self.fonts.get_mut(&fid).unwrap().refcount += 1;
            let m = &self.fonts[&fid].metrics;
            return Some((fid, FontMetrics {
                units_per_em: m.units_per_em,
                ascent_units: m.ascent_units,
                descent_units: m.descent_units,
                mono_advance_units: m.mono_advance_units,
            }));
        }

        let bytes = self.read_font(name)?;
        let fid = self.insert_font(name.to_string(), Arc::from(bytes), 1)?;
        let m = &self.fonts[&fid].metrics;
        Some((fid, FontMetrics {
            units_per_em: m.units_per_em,
            ascent_units: m.ascent_units,
            descent_units: m.descent_units,
            mono_advance_units: m.mono_advance_units,
        }))
    }

    fn insert_font(&mut self, name: String, bytes: Arc<[u8]>, refcount: u32) -> Option<u32> {
        let face  = ttf_parser::Face::parse(&bytes, 0).ok()?;
        /* Monospace detection: compare advances of three glyphs with
         * very different widths in proportional fonts (M, i, .). If
         * all three match, treat as monospace and report the advance.
         * Falls back to 0 (= "proportional") if any glyph is missing. */
        let advance_for = |c: char| -> Option<i32> {
            let gid = face.glyph_index(c)?;
            face.glyph_hor_advance(gid).map(|a| a as i32)
        };
        let mono_advance_units = match (advance_for('M'), advance_for('i'), advance_for('.')) {
            (Some(m), Some(i), Some(d)) if m == i && i == d => m,
            _ => 0,
        };
        let metrics = FontMetrics {
            units_per_em: face.units_per_em() as u32,
            ascent_units: face.ascender() as i32,
            descent_units: face.descender() as i32,
            mono_advance_units,
        };
        let fid = self.next_font_id;
        self.next_font_id += 1;
        log::info!("font {} '{}': units_per_em={}", fid, name, metrics.units_per_em);
        let color = atrium_colr::is_color_font(&bytes);
        self.fonts.insert(fid, LoadedFont { name, bytes, metrics, refcount, color });
        Some(fid)
    }

    /// A system font library face as a fallback, loaded once and kept.
    fn library_fallback(&mut self, family: &str, bold: bool) -> Option<u32> {
        let id = atrium_fonts::Library::face(family, bold, false)?;
        if let Some(&f) = self.fallbacks.get(&id) {
            return Some(f);
        }
        let bytes = atrium_fonts::Library::system().bytes(id).map_err(|e| log::warn!("fallback {family}: {e}")).ok()?;
        let fid = self.insert_font(format!("atrium-fonts:{id}"), Arc::from(bytes), u32::MAX / 2)?;
        self.fallbacks.insert(id, fid);
        Some(fid)
    }

    /// `family`'s face for `ch`, its colour twin first (frescod draws
    /// colour glyphs), when the face has the character.
    fn library_pick(&mut self, family: &str, bold: bool, ch: char) -> Option<u32> {
        atrium_fonts::Library::color_twin(family)
            .into_iter()
            .chain([family])
            .find_map(|fam| self.library_fallback(fam, bold).filter(|&f| self.has_glyph(f, ch)))
    }

    /// A system emoji face (outline or colour).
    fn is_emoji_face(&self, font: u32) -> bool {
        self.fonts
            .get(&font)
            .and_then(|f| f.name.strip_prefix("atrium-fonts:")?.parse::<usize>().ok())
            .and_then(|id| atrium_fonts::extra::faces().get(id))
            .is_some_and(|f| f.family.contains("Emoji"))
    }

    fn has_glyph(&self, font: u32, ch: char) -> bool {
        self.fonts.get(&font).and_then(|f| ttf_parser::Face::parse(&f.bytes, 0).ok()).is_some_and(|f| f.glyph_index(ch).is_some())
    }

    /// The face that draws `ch` in a run of `primary`: its script's Noto
    /// face for the scripts that need shaping (the system faces have none),
    /// else the run's font, else the library's general fallbacks.
    fn face_for(&mut self, primary: u32, primary_face: Option<&ttf_parser::Face<'_>>, ch: char, bold: bool, han: Option<atrium_fonts::Han>) -> u32 {
        let prim_has = primary_face.is_some_and(|f| f.glyph_index(ch).is_some());
        if let Some(fam) = atrium_fonts::Library::script_family(ch) {
            if prim_has && self.fonts.get(&primary).is_some_and(|f| atrium_fonts::Library::resolve(&f.name).is_some_and(|r| r.family == fam)) {
                return primary;
            }
            if let Some(f) = self.library_pick(fam, bold, ch) {
                return f;
            }
        }
        if prim_has {
            return primary;
        }
        for fam in atrium_fonts::Library::fallback_in(ch, han) {
            if let Some(f) = self.library_pick(fam, bold, ch) {
                return f;
            }
        }
        // No face has it: a font package may have been installed since
        // (opifex.md §8.1); the pin list is read again at most once a second.
        if atrium_fonts::extra::refresh() {
            for fam in atrium_fonts::extra::families_for(ch, han) {
                if let Some(f) = self.library_fallback(fam, bold).filter(|&f| self.has_glyph(f, ch)) {
                    return f;
                }
            }
        }
        primary
    }

    /// Lay `text` out in `font_id`: characters the font draws alone stay
    /// per character; runs of a fallback face or of a complex script are
    /// shaped whole (rustybuzz), so Devanagari conjuncts, Tamil vowel
    /// signs and Arabic joining come out right.
    ///
    /// Text with right-to-left characters is put in visual order first
    /// (UAX #9, the run as one line, base direction from its first strong
    /// character): each level run is laid out in its own direction, and a
    /// right-to-left one is shaped whole so neutrals and mirrored brackets
    /// land where they belong.
    fn layout(&mut self, font_id: u32, size_px: f32, weight: u16, text: &str) -> Vec<Item> {
        use unicode_bidi::BidiClass::{AL, AN, R, RLE, RLI, RLO};
        if !text.chars().any(|c| matches!(unicode_bidi::bidi_class(c), R | AL | AN | RLE | RLO | RLI)) {
            return self.layout_dir(font_id, size_px, weight, text, false);
        }
        let info = unicode_bidi::BidiInfo::new(text, None);
        let mut out = Vec::new();
        for para in &info.paragraphs {
            let (levels, runs) = info.visual_runs(para, para.range.clone());
            for r in runs {
                let rtl = levels[r.start].is_rtl();
                out.extend(self.layout_dir(font_id, size_px, weight, &text[r], rtl));
            }
        }
        out
    }

    fn layout_dir(&mut self, font_id: u32, size_px: f32, weight: u16, text: &str, rtl: bool) -> Vec<Item> {
        let Some(prim) = self.fonts.get(&font_id) else { return Vec::new() };
        let prim_bytes = prim.bytes.clone();
        let prim_face = ttf_parser::Face::parse(&prim_bytes, 0).ok();
        let bold = weight >= 600;
        let han = atrium_fonts::Han::for_text(text);
        // (font, shaped, text)
        let mut segs: Vec<(u32, bool, String)> = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let cp = ch as u32;
            // VS16 asks for the emoji form (❤️, ☺️, keycaps).
            let emoji_vs = chars.peek() == Some(&'\u{FE0F}');
            /* A text run is a single shaped baseline. Line breaks,
             * tabs, and other C0/C1 control codes have no defined
             * meaning here — apps split into multiple runs and
             * compute tab stops themselves. Skip silently rather
             * than let the shaper emit a `.notdef` box. */
            if cp < 0x20 || cp == 0x7f { continue; }
            let (font, shaped) = match segs.last() {
                // A space stays in the stretch it is in (shaping needs it),
                // except after emoji: their faces' spaces are emoji-wide.
                Some(&(f, sh, _)) if (ch.is_whitespace() && !self.is_emoji_face(f)) || (sh && is_mark(ch) && (self.has_glyph(f, ch) || matches!(cp, 0xFE00..=0xFE0F))) => (f, sh),
                _ => {
                    let f = match emoji_vs.then(|| self.library_pick("Noto Emoji", bold, ch)).flatten() {
                        Some(f) => f,
                        None => self.face_for(font_id, prim_face.as_ref(), ch, bold, han),
                    };
                    (f, rtl || f != font_id || atrium_fonts::Library::script_family(ch).is_some())
                }
            };
            match segs.last_mut() {
                Some((f, sh, t)) if *f == font && *sh == shaped => t.push(ch),
                _ => segs.push((font, shaped, ch.to_string())),
            }
        }
        if rtl {
            // Right to left: the last stretch is drawn first.
            segs.reverse();
        }
        let mut out = Vec::new();
        for (font, shaped, t) in segs {
            if !shaped {
                out.extend(t.chars().map(|c| Item::Cp(c as u32)));
                continue;
            }
            let Some(f) = self.fonts.get(&font) else { continue };
            let Some(mut face) = rustybuzz::Face::from_slice(&f.bytes, 0) else { continue };
            face.set_variations(&[rustybuzz::Variation { tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"), value: weight as f32 }]);
            let k = size_px / face.units_per_em().max(1) as f32;
            let mut buf = rustybuzz::UnicodeBuffer::new();
            buf.push_str(&t);
            buf.guess_segment_properties();
            buf.set_direction(if rtl { rustybuzz::Direction::RightToLeft } else { rustybuzz::Direction::LeftToRight });
            let shaped = rustybuzz::shape(&face, &[], buf);
            for (gi, gp) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
                out.push(Item::Glyph { font, gid: gi.glyph_id as u16, dx: gp.x_offset as f32 * k, dy: -gp.y_offset as f32 * k, adv: gp.x_advance as f32 * k });
            }
        }
        out
    }

    pub fn close(&mut self, font_id: u32) {
        let mut should_drop = false;
        if let Some(f) = self.fonts.get_mut(&font_id) {
            f.refcount = f.refcount.saturating_sub(1);
            if f.refcount == 0 { should_drop = true; }
        }
        if should_drop {
            /* Drop pages owned by this font too. The slots they
             * occupy stay bound until the next text install reclaims
             * them; a future M6.4 will explicitly free. */
            self.pages.retain(|(fid, _), _| *fid != font_id);
            self.fonts.remove(&font_id);
            log::info!("font {} dropped", font_id);
        }
    }

    /// Atlas pages held (one per font and size, 1 MiB each).
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Whether text at (`font_id`, `size_px`) needs a page that `max`
    /// pages leave no room for (`crate::budget`).
    pub fn page_needed(&self, font_id: u32, size_px: f32, max: usize) -> bool {
        let key = (font_id, (size_px * 100.0) as u32);
        !self.pages.contains_key(&key) && self.pages.len() >= max
    }

    /// Drop the pages whose slot is not in `live` (no text run draws from
    /// them); returns their slots, for the renderer to free.
    pub fn evict_unused(&mut self, live: &std::collections::HashSet<u32>) -> Vec<u32> {
        let mut gone = Vec::new();
        self.pages.retain(|_, p| {
            let keep = live.contains(&p.slot_id);
            if !keep {
                gone.push(p.slot_id);
            }
            keep
        });
        let pages = &self.pages;
        self.color_pages.retain(|k, p| {
            let keep = pages.contains_key(k);
            if !keep {
                gone.push(p.slot_id);
            }
            keep
        });
        gone
    }

    /// Shape `text` with `font_id` at `size_px`, ensure every glyph
    /// is in the atlas, and return a fully-formed `GlyphRunParams`
    /// the caller can install into the per-window scene state.
    /// Also returns a `PendingAtlasUpload` if the atlas grew during
    /// this call (caller is responsible for handing it to the GPU
    /// upload pump before the next render).
    pub fn shape_text_run(
        &mut self,
        font_id: u32,
        size_px: f32,
        x: f32, y: f32,
        color: [f32; 4],
        text: &str,
        weight: u16,
    ) -> Option<(GlyphRunParams, Vec<PendingAtlasUpload>)> {
        /* Wire convention: `y` is the top of the text em-box (so apps
         * compute it as e.g. `field_y + (field_h - text_h)/2` for
         * vertical centering, without needing font metrics). The
         * compute kernel expects `origin.y` to be the baseline (it
         * does `origin.y - bearing.y` to derive each glyph's top).
         * Add the font's ascender here so the on-wire bbox-top
         * convention resolves to a baseline before reaching the GPU. */
        let font = self.fonts.get(&font_id)?;
        let upe = font.metrics.units_per_em as f32;
        let ascender_px =
            font.metrics.ascent_units as f32 * size_px / upe;
        let y = y + ascender_px;
        let font_bytes = font.bytes.clone();
        let items = self.layout(font_id, size_px, weight, text);
        let faces: HashMap<u32, Arc<[u8]>> = items.iter().filter_map(|it| match *it {
            Item::Glyph { font, .. } => self.fonts.get(&font).map(|f| (font, f.bytes.clone())),
            Item::Cp(_) => None,
        }).collect();
        let color_faces: std::collections::HashSet<u32> = faces.keys().copied().filter(|f| self.fonts.get(f).is_some_and(|l| l.color)).collect();

        let size_key = (size_px * 100.0) as u32;
        let page_key = (font_id, size_key);
        let slot_id = if let Some(p) = self.pages.get(&page_key) {
            p.slot_id
        } else {
            let id = self.next_slot_id;
            self.next_slot_id += 1;
            self.pages.insert(page_key, AtlasPage::new(id));
            id
        };
        let mut clock = self.lru_clock;
        if !color_faces.is_empty() && !self.color_pages.contains_key(&page_key) {
            self.color_pages.insert(page_key, ColorPage::new(fresco_protocol::color_atlas_slot(slot_id)));
        }
        let page = self.pages.get_mut(&page_key).unwrap();
        let mut cpage = self.color_pages.get_mut(&page_key);

        /* The run's own characters go one glyph per character with the
         * font's advance (what Pergola's per-character measuring
         * expects); fallback faces and complex scripts come shaped
         * (`layout`). Every glyph lands on this (font, size) page, so the
         * run stays one atlas slot. */
        let mut glyphs: Vec<GlyphInstance> = Vec::with_capacity(items.len());
        let mut pen_x: f32 = 0.0;
        for it in items {
            clock += 1;
            let (entry, dx, dy, adv) = match it {
                Item::Cp(cp) => match page.ensure(font_id, size_px, weight, cp, &font_bytes, clock) {
                    Some(e) => (e, 0.0, 0.0, e.advance),
                    None => continue,
                },
                Item::Glyph { font, gid, dx, dy, adv } => {
                    // A colour glyph (emoji) on the colour page, its place
                    // marked GLYPH_COLOR; else (or when it has no colour
                    // version) the mono page.
                    let colored = if color_faces.contains(&font) {
                        cpage.as_mut().and_then(|c| c.ensure(font, size_px, gid, color, &faces[&font], clock))
                    } else {
                        None
                    };
                    match colored {
                        Some(mut e) => {
                            e.atlas_u |= fresco_protocol::GLYPH_COLOR;
                            (e, dx, dy, adv)
                        }
                        None => match page.ensure_glyph(font, size_px, weight, gid, &faces[&font], clock) {
                            Some(e) => (e, dx, dy, adv),
                            None => { pen_x += adv; continue }
                        },
                    }
                }
            };
            if entry.atlas_w > 0 && entry.atlas_h > 0 {
                glyphs.push(GlyphInstance {
                    dx: pen_x + dx,
                    dy,
                    atlas_u: entry.atlas_u,
                    atlas_v: entry.atlas_v,
                    atlas_w: entry.atlas_w,
                    atlas_h: entry.atlas_h,
                    bearing_x: entry.bearing_x,
                    bearing_y: entry.bearing_y,
                });
            }
            pen_x += adv;
        }
        self.lru_clock = clock;
        let page = self.pages.get_mut(&page_key).unwrap();

        let pending = if page.dirty_bbox.is_some() {
            if !page.allocated_on_gpu || page.needs_full_resync {
                /* First upload for this slot — or a post-eviction
                 * resync where every glyph moved on the GPU side.
                 * Either way ship the whole atlas. Happens exactly
                 * once per (font, size) per process lifetime in the
                 * common case (no eviction). */
                page.allocated_on_gpu = true;
                page.needs_full_resync = false;
                page.dirty_bbox = None;
                Some(PendingAtlasUpload::Full {
                    slot_id: page.slot_id,
                    width:   ATLAS_W,
                    height:  ATLAS_H,
                    pixels:  page.pixels.clone(),
                    rgba:    false,
                })
            } else {
                let (dst_x, dst_y, w, h, bytes) = page.extract_dirty().unwrap();
                page.dirty_bbox = None;
                Some(PendingAtlasUpload::Region {
                    slot_id: page.slot_id,
                    dst_x, dst_y,
                    width:  w, height: h,
                    pixels: bytes,
                })
            }
        } else { None };

        let run = GlyphRunParams {
            x, y,
            atlas_slot_id: slot_id,
            atlas_width:   ATLAS_W,
            atlas_height:  ATLAS_H,
            r: color[0], g: color[1], b: color[2], a: color[3],
            glyphs,
        };
        let mut ups: Vec<PendingAtlasUpload> = pending.into_iter().collect();
        if let Some(up) = self.color_pages.get_mut(&page_key).and_then(ColorPage::drain) {
            ups.push(up);
        }
        Some((run, ups))
    }

    /// Shape `text` with `font_id` at `size_px` and return the run's
    /// pixel-space metrics. Reuses `shape_text_run`'s machinery — the
    /// caching side-effect is intentional, so a measure followed by an
    /// install in the same frame doesn't pay double.
    pub fn measure(
        &mut self,
        font_id: u32,
        size_px: f32,
        weight: u16,
        text: &str,
    ) -> Option<(f32, f32, f32)> {
        let f = self.fonts.get(&font_id)?;
        let upe = f.metrics.units_per_em as f32;
        let ascent_px  = f.metrics.ascent_units  as f32 * size_px / upe;
        let descent_px = -(f.metrics.descent_units as f32) * size_px / upe;

        let font_bytes = f.bytes.clone();
        let items = self.layout(font_id, size_px, weight, text);
        let size_key = (size_px * 100.0) as u32;
        let page_key = (font_id, size_key);
        if !self.pages.contains_key(&page_key) {
            let id = self.next_slot_id;
            self.next_slot_id += 1;
            self.pages.insert(page_key, AtlasPage::new(id));
        }
        let mut clock = self.lru_clock;
        let page = self.pages.get_mut(&page_key).unwrap();
        let mut width = 0.0_f32;
        for it in items {
            match it {
                Item::Cp(cp) => {
                    clock += 1;
                    if let Some(e) = page.ensure(font_id, size_px, weight, cp, &font_bytes, clock) {
                        width += e.advance;
                    }
                }
                Item::Glyph { adv, .. } => width += adv,
            }
        }
        self.lru_clock = clock;
        Some((width, ascent_px, descent_px))
    }

    fn read_font(&self, name: &str) -> Option<Vec<u8>> {
        /* Built-in name aliases first. */
        let candidates: &[&str] = match name {
            // Atrium system faces = IBM Plex (visual-language §2); DejaVu kept as a
            // fallback so a system without Plex installed still renders text.
            "IBMPlexMono" | "DejaVuSansMono" | "system-mono" =>
                &["IBMPlexMono-Regular.ttf", "DejaVuSansMono.ttf", "DejaVuSansMono-Bold.ttf"],
            "IBMPlexSans" | "DejaVuSans" | "system-sans" =>
                &["IBMPlexSans.ttf", "DejaVuSans.ttf"],
            "IBMPlexSans-Italic" =>
                &["IBMPlexSans-Italic.ttf", "DejaVuSans-Oblique.ttf", "IBMPlexSans.ttf"],
            // System icon set (visual-language §9) as a glyph font —
            // icons ride the text pipeline: measured, atlased, tinted.
            "Phosphor" | "system-icons" =>
                &["Phosphor.ttf"],
            "DejaVuSerif" | "system-serif" =>
                &["DejaVuSerif.ttf"],
            other => {
                /* The system font library (atrium-fonts): a family we
                 * ship by name, or its stand-in ("Calibri" is Carlito),
                 * checked against its pinned address. */
                if let Some(b) = library_font(other) {
                    log::info!("font '{}' resolved from the system font library", name);
                    return Some(b);
                }
                /* Fall through to literal-name lookup so callers can
                 * pass a basename like "MyFont.ttf" directly. */
                return self.read_font_file(Path::new(other));
            }
        };
        for c in candidates {
            for dir in &self.search_paths {
                let p = dir.join(c);
                if let Some(b) = self.read_font_file(&p) {
                    log::info!("font '{}' resolved to {}", name, p.display());
                    return Some(b);
                }
            }
        }
        None
    }

    fn read_font_file(&self, p: &Path) -> Option<Vec<u8>> {
        if !p.is_file() { return None; }
        std::fs::read(p).ok()
    }
}

/// `name`'s regular face from the system font library: a family it ships
/// (any spacing or case, "NotoSansTamil" or "Noto Sans Tamil"), or a name it
/// maps to a stand-in.
fn library_font(name: &str) -> Option<Vec<u8>> {
    let family = atrium_fonts::Library::resolve(name)?.family;
    let id = atrium_fonts::Library::face(family, false, false)?;
    match atrium_fonts::Library::system().bytes(id) {
        Ok(b) => Some(b.to_vec()),
        Err(e) => {
            log::warn!("font '{name}': {e}");
            None
        }
    }
}

/// A combining mark (it belongs with the character before it): the
/// general combining blocks and the Indic, Thai and other script ranges'
/// vowel signs, which `layout` keeps in their base's face anyway.
fn is_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0x200C | 0x200D | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F)
}

impl Default for TextEngine {
    fn default() -> Self { Self::new() }
}

/// `Arc<RwLock<TextEngine>>` shared between EnvelopeFrontend and
/// the dispatcher.
pub type SharedTextEngine = Arc<RwLock<TextEngine>>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every folder the installer copies an interface font to is one that is searched.
    #[test]
    fn the_installers_font_folders_are_searched() {
        let script = include_str!("../../scripts/build-live-installer.sh");
        let mut found = std::collections::BTreeSet::new();
        for line in script.lines().filter(|l| l.trim_start().starts_with("cp ")) {
            let Some((_, to)) = line.split_once("$ROOT_STAGE/usr/share/fonts/atrium/") else { continue };
            let dir = to.split(['/', '"']).next().unwrap();
            assert!(FONT_DIRS.contains(&format!("/usr/share/fonts/atrium/{dir}").as_str()), "{dir} is not searched");
            found.insert(dir);
        }
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["ibm-plex", "phosphor"]);
    }

    fn plex(t: &mut TextEngine) -> u32 {
        static PLEX: &[u8] = include_bytes!("../../fonts/ibm-plex/IBMPlexSans.ttf");
        t.insert_font("system-sans".into(), Arc::from(PLEX), 1).unwrap()
    }

    #[test]
    fn plex_sans_italic_alias_opens_the_italic_face() {
        let mut engine = TextEngine::new();
        engine.search_paths = vec![PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../fonts/ibm-plex"))];
        let (id, _) = engine.open("IBMPlexSans-Italic").unwrap();
        let face = ttf_parser::Face::parse(&engine.fonts[&id].bytes, 0).unwrap();
        assert!(face.is_italic());
        assert!(face.is_variable());
    }

    /// Latin in the run's font stays per character; another script goes to
    /// its Noto face and comes shaped.
    #[test]
    fn scripts_fall_back_to_their_noto_faces_shaped() {
        let mut t = TextEngine::new();
        let f = plex(&mut t);
        let items = t.layout(f, 16.0, 400, "ab");
        assert_eq!(items, vec![Item::Cp('a' as u32), Item::Cp('b' as u32)]);
        // क्ष: three characters, one conjunct.
        let items = t.layout(f, 16.0, 400, "क्ष");
        assert!(!items.is_empty() && items.len() < 3, "{items:?}");
        let Item::Glyph { font, .. } = items[0] else { panic!("{items:?}") };
        assert_ne!(font, f);
        assert_eq!(t.fonts[&font].name, format!("atrium-fonts:{}", atrium_fonts::Library::face("Noto Sans Devanagari", false, false).unwrap()));
        // Mixed: Latin, a space, Tamil; bold picks the bold Noto face.
        let items = t.layout(f, 16.0, 700, "Hi வணக்கம்");
        assert_eq!(&items[..2], &[Item::Cp('H' as u32), Item::Cp('i' as u32)]);
        let tamil: Vec<u32> = items.iter().filter_map(|i| match *i { Item::Glyph { font, .. } => Some(font), _ => None }).collect();
        assert!(!tamil.is_empty());
        assert_eq!(t.fonts[&tamil[0]].name, format!("atrium-fonts:{}", atrium_fonts::Library::face("Noto Sans Tamil", true, false).unwrap()));
        // One page, the run's: glyphs from the fallback land on it.
        let (run, up) = t.shape_text_run(f, 16.0, 0.0, 0.0, [1.0; 4], "नमस्ते abc", 400).unwrap();
        assert!(run.glyphs.len() >= 6 && !up.is_empty());
        assert_eq!(t.page_count(), 1);
        let (w, _, _) = t.measure(f, 16.0, 400, "नमस्ते abc").unwrap();
        let last = run.glyphs.last().unwrap();
        assert!(w > last.dx, "{w} {}", last.dx);
        // Emoji: a ZWJ family, a skin tone and a flag are one glyph each.
        for seq in ["👨\u{200D}👩\u{200D}👧", "👍\u{1F3FD}", "🇮🇳"] {
            let items = t.layout(f, 16.0, 400, seq);
            assert_eq!(items.len(), 1, "{seq}: {items:?}");
            let Item::Glyph { font, .. } = items[0] else { panic!("{items:?}") };
            assert_eq!(t.fonts[&font].name, format!("atrium-fonts:{}", atrium_fonts::Library::face("Noto Color Emoji", false, false).unwrap()));
        }
        // A character no face has is dropped, not a crash.
        assert!(t.shape_text_run(f, 16.0, 0.0, 0.0, [1.0; 4], "\u{10FFFD}", 400).is_some());
    }

    /// Right-to-left text comes in visual order: a Hebrew sentence's last
    /// letter is drawn first, Latin inside it keeps its own order, and an
    /// opening bracket is mirrored.
    #[test]
    fn right_to_left_runs_are_in_visual_order() {
        let mut t = TextEngine::new();
        let f = plex(&mut t);
        let gid = |t: &TextEngine, it: &Item, ch: char| match *it {
            Item::Glyph { font, gid, .. } => ttf_parser::Face::parse(&t.fonts[&font].bytes, 0).unwrap().glyph_index(ch).map(|g| g.0) == Some(gid),
            Item::Cp(cp) => cp == ch as u32,
        };
        let items = t.layout(f, 16.0, 400, "שלום עולם");
        assert!(gid(&t, &items[0], 'ם'), "{items:?}");
        assert!(gid(&t, items.last().unwrap(), 'ש'));
        // An LTR label with a Hebrew word: Latin first, then the word reversed.
        let items = t.layout(f, 16.0, 400, "ab שלום");
        assert_eq!(&items[..3], &[Item::Cp('a' as u32), Item::Cp('b' as u32), Item::Cp(' ' as u32)]);
        assert!(gid(&t, &items[3], 'ם'));
        // A Hebrew sentence with Latin inside: the Latin word reads left to right.
        let items = t.layout(f, 16.0, 400, "שלום abc עולם");
        let a = items.iter().position(|i| gid(&t, i, 'a')).unwrap();
        let c = items.iter().position(|i| gid(&t, i, 'c')).unwrap();
        assert!(a < c && gid(&t, &items[0], 'ם'));
    }

    /// Emoji take the colour face: their glyphs are marked GLYPH_COLOR and
    /// drawn into the page's RGBA twin, Latin beside them stays on the R8 page.
    #[test]
    fn emoji_land_on_the_colour_page() {
        let mut t = TextEngine::new();
        let f = plex(&mut t);
        let (run, up) = t.shape_text_run(f, 24.0, 0.0, 0.0, [1.0; 4], "ab😀🚀", 400).unwrap();
        let color: Vec<_> = run.glyphs.iter().filter(|g| g.atlas_u & fresco_protocol::GLYPH_COLOR != 0).collect();
        assert_eq!((run.glyphs.len(), color.len()), (4, 2), "{:?}", run.glyphs);
        let rgba: Vec<_> = up.iter().filter_map(|u| match u { PendingAtlasUpload::Full { slot_id, width, rgba: true, pixels, .. } => Some((*slot_id, *width, pixels)), _ => None }).collect();
        assert_eq!(rgba.len(), 1, "one colour page");
        // A space after an emoji is the run font's, not an emoji-wide one.
        let (two, _) = t.shape_text_run(f, 24.0, 0.0, 0.0, [1.0; 4], "😀 🚀", 400).unwrap();
        let gap = two.glyphs[1].dx - two.glyphs[0].dx;
        assert!(gap < 24.0 * 1.6, "{gap}");
        // VS16 picks the emoji form of a character a text face also has.
        let items = t.layout(f, 24.0, 400, "1\u{FE0F}\u{20E3}");
        assert_eq!(items.len(), 1, "a keycap is one glyph: {items:?}");
        let items = t.layout(f, 24.0, 400, "\u{2764}\u{FE0F}");
        let Item::Glyph { font, .. } = items[0] else { panic!("{items:?}") };
        assert!(t.fonts[&font].color, "{items:?}");
        let (slot, w, px) = rgba[0];
        assert_eq!(slot, fresco_protocol::color_atlas_slot(run.atlas_slot_id));
        assert_eq!(w, fresco_protocol::color_atlas_dims(run.atlas_width, run.atlas_height).0);
        // Something coloured was drawn: a texel whose channels differ.
        assert!(px.chunks(4).any(|p| p[3] > 0 && (p[0] != p[1] || p[1] != p[2])));
        // A second run reuses the page and uploads nothing new for 😀.
        let (_, up2) = t.shape_text_run(f, 24.0, 0.0, 0.0, [1.0; 4], "😀", 400).unwrap();
        assert!(up2.iter().all(|u| !matches!(u, PendingAtlasUpload::Full { rgba: true, .. })), "page already sent");
    }

    #[test]
    fn library_families_and_stand_ins_open() {
        let mut t = TextEngine::new();
        let carlito = t.read_font("Carlito").expect("Carlito");
        assert_eq!(t.read_font("Calibri").as_deref(), Some(&carlito[..]));
        assert!(t.read_font("NotoSansTamil").is_some());
        assert!(t.read_font("No Such Family").is_none());
    }

    /// The page budget: a new size past it needs room; pages no live run
    /// draws from are evicted and their slots returned.
    #[test]
    fn atlas_pages_are_budgeted_and_unused_ones_evicted() {
        let mut t = TextEngine::new();
        for size in 0..4u32 {
            let id = t.next_slot_id;
            t.next_slot_id += 1;
            t.pages.insert((1, size * 100), AtlasPage::new(id));
        }
        assert_eq!(t.page_count(), 4);
        assert!(!t.page_needed(1, 2.0, 4), "an existing size needs no page");
        assert!(t.page_needed(1, 9.0, 4));
        assert!(!t.page_needed(1, 9.0, 5));
        let live: std::collections::HashSet<u32> = [SERVER_SLOT_BASE, SERVER_SLOT_BASE + 2].into();
        let mut gone = t.evict_unused(&live);
        gone.sort();
        assert_eq!(gone, vec![SERVER_SLOT_BASE + 1, SERVER_SLOT_BASE + 3]);
        assert_eq!(t.page_count(), 2);
        assert!(!t.page_needed(1, 9.0, 4));
    }
}
