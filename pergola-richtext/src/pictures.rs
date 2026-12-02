//! Decoded pictures for the pages on screen (officina.md §7.4: layout needs
//! sizes, not pixels).
//!
//! A picture is decoded the first time a page showing it is drawn, at about
//! the size it is drawn (never above its natural size), by the app's
//! installed decoder (officina_text::picture: Write's runs in its convert
//! worker), or else, built with `local-decode`, by the Navigator's
//! memory-safe decoders here, with their ceilings checked on the header. Decoded
//! pixels stay in a least-recently-used cache with a fixed budget; a picture
//! that can't be decoded draws a placeholder in its frame, and since layout
//! used only the frame, nothing moves either way.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use officina_text::model::ImageData;
use pergola::node::Image;

/// Decoded bytes kept across all documents in this process.
pub const BUDGET: usize = 256 << 20;

struct Entry {
    source: Weak<[u8]>,
    image: Option<Image>,
    bytes: usize,
    used: u64,
}

struct InlineEntry {
    raw: Arc<[u8]>,
    image: Option<Image>,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct Cache {
    map: HashMap<(usize, u32, u32), Entry>,
    inline: HashMap<(u64, usize, u32, u32), InlineEntry>,
    bytes: usize,
    tick: u64,
    pub decodes: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// Rounds a drawn size up, so small zoom changes reuse the decode.
fn bucket(v: f64) -> u32 {
    let v = if v.is_finite() { v.ceil().clamp(1.0, 4096.0) as u32 } else { 64 };
    v.div_ceil(64) * 64
}

fn target_dims(data: &ImageData, w: f64, h: f64) -> (u32, u32) {
    let bw = bucket(w).min(4096);
    let bh = bucket(h).min(4096);
    let tw = if data.width > 0 { bw.min(data.width.max(1)) } else { bw };
    let th = if data.height > 0 { bh.min(data.height.max(1)) } else { bh };
    (tw.max(1), th.max(1))
}

fn evict_lru(c: &mut Cache, incoming: usize) {
    while c.bytes.saturating_add(incoming) > BUDGET && (!c.map.is_empty() || !c.inline.is_empty()) {
        let map_min = c.map.iter().min_by_key(|(_, e)| e.used).map(|(&k, e)| (k, e.used));
        let inline_min = c.inline.iter().min_by_key(|(_, e)| e.used).map(|(&k, e)| (k, e.used));
        match (map_min, inline_min) {
            (Some((mk, mu)), Some((ik, iu))) => {
                if mu <= iu {
                    if let Some(e) = c.map.remove(&mk) {
                        c.bytes = c.bytes.saturating_sub(e.bytes);
                    }
                } else if let Some(e) = c.inline.remove(&ik) {
                    c.bytes = c.bytes.saturating_sub(e.bytes);
                }
            }
            (Some((mk, _)), None) => {
                if let Some(e) = c.map.remove(&mk) {
                    c.bytes = c.bytes.saturating_sub(e.bytes);
                }
            }
            (None, Some((ik, _))) => {
                if let Some(e) = c.inline.remove(&ik) {
                    c.bytes = c.bytes.saturating_sub(e.bytes);
                }
            }
            (None, None) => break,
        }
    }
}

/// `data` decoded for drawing `w` × `h` device pixels; None when it can't be.
pub fn picture(data: &ImageData, w: f64, h: f64) -> Option<Image> {
    let target = target_dims(data, w, h);
    let key = (Arc::as_ptr(&data.bytes) as *const u8 as usize, target.0, target.1);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.tick += 1;
        let tick = c.tick;
        if let Some(e) = c.map.get_mut(&key) {
            if e.source.upgrade().is_some_and(|s| Arc::ptr_eq(&s, &data.bytes)) {
                e.used = tick;
                return e.image.clone();
            }
        }
        if let Some(old) = c.map.remove(&key) {
            c.bytes = c.bytes.saturating_sub(old.bytes);
        }
        c.decodes += 1;
        let t = std::time::Instant::now();
        let image = decode(&data.bytes, target).map(|(w, h, rgba)| Image::new(w, h, rgba));
        if c.decodes <= 3 {
            // The first few, for measuring where pictures are decoded.
            eprintln!("officina: picture {} decoded in {:.1} ms ({})", c.decodes, t.elapsed().as_secs_f64() * 1000.0,
                      if officina_text::picture::decoder().is_some() { "worker" } else { "in-process" });
        }
        let bytes = image.as_ref().map_or(0, |i| i.data().rgba.len());
        // Make room, least recently used first.
        evict_lru(&mut c, bytes);
        c.bytes = c.bytes.saturating_add(bytes);
        c.map.insert(key, Entry { source: Arc::downgrade(&data.bytes), image: image.clone(), bytes, used: tick });
        image
    })
}

/// Decodes self-contained inline image bytes (such as embedded `.odiagram` raster
/// media whose `Arc<[u8]>` may be re-created across repaints), caching the raw
/// decoded `Image` (and its GPU `ImageId`) by content hash + exact byte match.
pub fn picture_inline(data: &ImageData, w: f64, h: f64) -> Option<Image> {
    use std::hash::{Hash, Hasher};
    if data.bytes.is_empty() {
        return None;
    }
    let target = target_dims(data, w, h);
    let mut hs = std::collections::hash_map::DefaultHasher::new();
    data.bytes.hash(&mut hs);
    let key = (hs.finish(), data.bytes.len(), target.0, target.1);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.tick += 1;
        let tick = c.tick;
        if let Some(e) = c.inline.get_mut(&key) {
            if *e.raw == *data.bytes {
                e.used = tick;
                return e.image.clone();
            }
        }
        if let Some(old) = c.inline.remove(&key) {
            c.bytes = c.bytes.saturating_sub(old.bytes);
        }
        c.decodes += 1;
        let image = decode(&data.bytes, target).map(|(w, h, rgba)| Image::new(w, h, rgba));
        let bytes = image.as_ref().map_or(0, |i| i.data().rgba.len()).saturating_add(data.bytes.len());
        evict_lru(&mut c, bytes);
        c.bytes = c.bytes.saturating_add(bytes);
        c.inline.insert(key, InlineEntry { raw: data.bytes.clone(), image: image.clone(), bytes, used: tick });
        image
    })
}

/// `bytes` decoded at about `target`: by the installed decoder, else here.
fn decode(bytes: &[u8], target: (u32, u32)) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(d) = officina_text::picture::decoder() {
        return d.decode(bytes, Some(target)).map(|p| (p.width, p.height, p.rgba));
    }
    #[cfg(feature = "local-decode")]
    {
        use navigator_image::image::{decode_unaddressed, Ceilings};
        let ceil = Ceilings { target: Some(target), ..Ceilings::default() };
        decode_unaddressed(bytes, ceil).ok().map(|px| (px.width, px.height, px.rgba))
    }
    #[cfg(not(feature = "local-decode"))]
    None
}

/// Decodes so far, for tests.
pub fn decodes() -> u64 {
    CACHE.with(|c| c.borrow().decodes)
}
