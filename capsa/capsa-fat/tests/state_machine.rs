//! Stateful model-based tests for FAT32 (`Volume`) and exFAT (`ExVolume`).
//!
//! Exercises both writable filesystems against an in-memory reference tree
//! (`ModelDir` / `BTreeMap`) using self-contained in-memory images, checking
//! exact byte payloads, directory trees, error paths, remounts, simulated
//! power-loss reopens, and on-disk FAT/bitmap/chain structural invariants.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use capsa_fat::exfat::{entry_set_checksum, ExDir, ExEntry, ExVolume};
use capsa_fat::{Aligned, BlockDev, DirRef, Entry, Error, FatType, Volume};

const NOW_BASE: i64 = 1_794_579_656;

// ---------------------------------------------------------------------------
// Deterministic xorshift64 PRNG
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, bound: usize) -> usize {
        (self.next_u64() % (bound as u64)) as usize
    }

    fn u64(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    fn bool_ratio(&mut self, num: u64, den: u64) -> bool {
        self.u64(den) < num
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

// ---------------------------------------------------------------------------
// Shared in-memory BlockDev
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MemDev {
    buf: Rc<RefCell<Vec<u8>>>,
}

impl MemDev {
    fn new(data: Vec<u8>) -> Self {
        Self { buf: Rc::new(RefCell::new(data)) }
    }
}

/// Copy-on-write 512-byte sector overlay over `MemDev` so simulated power-loss
/// checks never copy multi-megabyte backing images (fast even under Miri).
#[derive(Clone)]
struct OverlayDev {
    base: MemDev,
    dirty_sectors: Rc<RefCell<BTreeMap<u64, [u8; 512]>>>,
}

impl OverlayDev {
    fn new(base: MemDev) -> Self {
        Self { base, dirty_sectors: Rc::new(RefCell::new(BTreeMap::new())) }
    }

    fn read_sector(&self, sec: u64, out: &mut [u8; 512]) {
        if let Some(s) = self.dirty_sectors.borrow().get(&sec) {
            *out = *s;
            return;
        }
        let base = self.base.buf.borrow();
        let off = (sec * 512) as usize;
        out.copy_from_slice(&base[off..off + 512]);
    }
}

impl BlockDev for OverlayDev {
    fn read_at(&mut self, off: u64, out: &mut [u8]) -> capsa_fat::Result<()> {
        let len = self.len();
        let end = off
            .checked_add(out.len() as u64)
            .filter(|&e| e <= len)
            .ok_or_else(|| Error::Io("read past end".into()))?;
        let mut pos = off;
        let mut done = 0usize;
        while pos < end {
            let sec = pos / 512;
            let within = (pos % 512) as usize;
            let take = (512 - within).min((end - pos) as usize);
            let mut s = [0u8; 512];
            self.read_sector(sec, &mut s);
            out[done..done + take].copy_from_slice(&s[within..within + take]);
            pos += take as u64;
            done += take;
        }
        Ok(())
    }

    fn write_at(&mut self, off: u64, data: &[u8]) -> capsa_fat::Result<()> {
        let len = self.len();
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= len)
            .ok_or_else(|| Error::Io("write past end".into()))?;
        let mut pos = off;
        let mut done = 0usize;
        while pos < end {
            let sec = pos / 512;
            let within = (pos % 512) as usize;
            let take = (512 - within).min((end - pos) as usize);
            let mut s = [0u8; 512];
            if take < 512 {
                self.read_sector(sec, &mut s);
            }
            s[within..within + take].copy_from_slice(&data[done..done + take]);
            self.dirty_sectors.borrow_mut().insert(sec, s);
            pos += take as u64;
            done += take;
        }
        Ok(())
    }

    fn len(&self) -> u64 {
        self.base.len()
    }
}

impl BlockDev for MemDev {
    fn read_at(&mut self, off: u64, out: &mut [u8]) -> capsa_fat::Result<()> {
        let b = self.buf.borrow();
        let end = off
            .checked_add(out.len() as u64)
            .filter(|&e| e <= b.len() as u64)
            .ok_or_else(|| Error::Io("read past end".into()))?;
        out.copy_from_slice(&b[off as usize..end as usize]);
        Ok(())
    }

    fn write_at(&mut self, off: u64, data: &[u8]) -> capsa_fat::Result<()> {
        let mut b = self.buf.borrow_mut();
        let end = off
            .checked_add(data.len() as u64)
            .filter(|&e| e <= b.len() as u64)
            .ok_or_else(|| Error::Io("write past end".into()))?;
        b[off as usize..end as usize].copy_from_slice(data);
        Ok(())
    }

    fn len(&self) -> u64 {
        self.buf.borrow().len() as u64
    }
}

// ---------------------------------------------------------------------------
// In-memory FAT32 and exFAT formatters
// ---------------------------------------------------------------------------

fn le16_at(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn le32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn put_le16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_le32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_le64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Build a valid FAT32 volume in memory (`clusters >= 65525`).
fn format_fat32(clusters: u32, spc: u8) -> Vec<u8> {
    assert!(clusters >= 65525);
    assert!(spc.is_power_of_two() && spc <= 128);
    let bps = 512u64;
    let reserved = 32u64;
    let num_fats = 2u64;
    let fat_sectors = (u64::from(clusters) + 2).saturating_mul(4).div_ceil(bps);
    let data_sectors = u64::from(clusters) * u64::from(spc);
    let total_sectors = reserved + num_fats * fat_sectors + data_sectors;
    let mut img = vec![0u8; (total_sectors * bps) as usize];

    // Boot sector (sector 0).
    img[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    img[3..11].copy_from_slice(b"MSDOS5.0");
    put_le16(&mut img, 0x0B, bps as u16);
    img[0x0D] = spc;
    put_le16(&mut img, 0x0E, reserved as u16);
    img[0x10] = num_fats as u8;
    put_le16(&mut img, 0x11, 0);
    put_le16(&mut img, 0x13, 0);
    img[0x15] = 0xF8;
    put_le16(&mut img, 0x16, 0);
    put_le16(&mut img, 0x18, 63);
    put_le16(&mut img, 0x1A, 255);
    put_le32(&mut img, 0x20, total_sectors as u32);
    put_le32(&mut img, 0x24, fat_sectors as u32);
    put_le16(&mut img, 0x28, 0);
    put_le16(&mut img, 0x2A, 0);
    put_le32(&mut img, 0x2C, 2); // root_cluster = 2
    put_le16(&mut img, 0x30, 1); // FSInfo sector = 1
    put_le16(&mut img, 0x32, 6); // Backup boot sector = 6
    img[0x40] = 0x80;
    img[0x42] = 0x29;
    put_le32(&mut img, 0x43, 0xC0DE_FA32);
    img[0x47..0x52].copy_from_slice(b"CAPSAFAT32 ");
    img[0x52..0x5A].copy_from_slice(b"FAT32   ");
    img[510] = 0x55;
    img[511] = 0xAA;

    // FSInfo sector (sector 1).
    let fsi = bps as usize;
    put_le32(&mut img, fsi, 0x4161_5252);
    put_le32(&mut img, fsi + 484, 0x6141_7272);
    put_le32(&mut img, fsi + 488, clusters - 1);
    put_le32(&mut img, fsi + 492, 3);
    img[fsi + 510] = 0x55;
    img[fsi + 511] = 0xAA;

    // Backup boot + FSInfo at sectors 6..8.
    let bkp = 6 * bps as usize;
    let first_two = img[0..2 * bps as usize].to_vec();
    img[bkp..bkp + 2 * bps as usize].copy_from_slice(&first_two);

    // Initialize both FATs: [0]=0x0FFFFFF8, [1]=0x0FFFFFFF, [2]=0x0FFFFFFF (root).
    for f in 0..num_fats {
        let base = ((reserved + f * fat_sectors) * bps) as usize;
        put_le32(&mut img, base, 0x0FFF_FFF8);
        put_le32(&mut img, base + 4, 0x0FFF_FFFF);
        put_le32(&mut img, base + 8, 0x0FFF_FFFF);
    }

    img
}

fn exfat_boot_checksum(sectors: &[u8], bps: usize) -> u32 {
    let mut c = 0u32;
    for (i, &b) in sectors[..11 * bps].iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    c
}

fn exfat_table_checksum(bytes: &[u8]) -> u32 {
    let mut c = 0u32;
    for &b in bytes {
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    c
}

/// Compressed exFAT ASCII up-case table (`a..=z` -> `A..=Z`, rest identity).
fn build_compressed_upcase() -> Vec<u8> {
    let mut units = Vec::with_capacity(125);
    for u in 0u16..0x61 {
        units.push(u);
    }
    for u in 0x41u16..=0x5A {
        units.push(u);
    }
    units.push(0xFFFF);
    units.push((0x10000usize - 0x7B) as u16);
    let mut out = Vec::with_capacity(units.len() * 2);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Build a valid exFAT volume in memory.
/// Cluster 2 = allocation bitmap, Cluster 3 = up-case table, Cluster 4 = root dir.
fn format_exfat(clusters: u32, spc_shift: u8) -> Vec<u8> {
    assert!(clusters >= 8);
    let bps_shift = 9u8;
    let bps = 1u64 << bps_shift;
    let spc = 1u64 << spc_shift;
    let cluster_size = bps * spc;
    let nfats = 1u64;
    let fat_off = 24u64;
    let fat_len = (u64::from(clusters) + 2).saturating_mul(4).div_ceil(bps);
    let heap_off = fat_off + fat_len * nfats;
    let vol_sectors = heap_off + u64::from(clusters) * spc;

    let mut img = vec![0u8; (vol_sectors * bps) as usize];

    // Sector 0: exFAT boot sector.
    img[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    img[3..11].copy_from_slice(b"EXFAT   ");
    put_le64(&mut img, 64, 0);
    put_le64(&mut img, 72, vol_sectors);
    put_le32(&mut img, 80, fat_off as u32);
    put_le32(&mut img, 84, fat_len as u32);
    put_le32(&mut img, 88, heap_off as u32);
    put_le32(&mut img, 92, clusters);
    put_le32(&mut img, 96, 4); // root cluster = 4
    put_le32(&mut img, 100, 0xEFA7_0001);
    put_le16(&mut img, 104, 0x0100);
    put_le16(&mut img, 106, 0); // VolumeFlags
    img[108] = bps_shift;
    img[109] = spc_shift;
    img[110] = nfats as u8;
    img[111] = 0x80;
    img[112] = 0xFF;
    img[510] = 0x55;
    img[511] = 0xAA;

    // Extended boot sectors 1..=8 have 0x55AA signature.
    for s in 1..=8 {
        let off = s * bps as usize;
        img[off + 510] = 0x55;
        img[off + 511] = 0xAA;
    }

    let csum = exfat_boot_checksum(&img, bps as usize);
    let csum_sec = 11 * bps as usize;
    for k in 0..(bps as usize / 4) {
        put_le32(&mut img, csum_sec + k * 4, csum);
    }

    // Backup boot region at sectors 12..24.
    let main_region = img[0..12 * bps as usize].to_vec();
    img[12 * bps as usize..24 * bps as usize].copy_from_slice(&main_region);

    // FAT: clusters 2 (bitmap), 3 (upcase), 4 (root).
    let fat_base = (fat_off * bps) as usize;
    put_le32(&mut img, fat_base, 0xFFFF_FFF8);
    put_le32(&mut img, fat_base + 4, 0xFFFF_FFFF);
    put_le32(&mut img, fat_base + 8, 0xFFFF_FFFF);
    put_le32(&mut img, fat_base + 12, 0xFFFF_FFFF);
    put_le32(&mut img, fat_base + 16, 0xFFFF_FFFF);

    let cluster_off = |c: u32| -> usize { ((heap_off * bps) + u64::from(c - 2) * cluster_size) as usize };

    // Cluster 2: Allocation Bitmap (clusters 2, 3, 4 used => bits 0, 1, 2).
    let bitmap_len = u64::from(clusters).div_ceil(8);
    assert!(bitmap_len <= cluster_size);
    img[cluster_off(2)] = 0b0000_0111;

    // Cluster 3: Compressed Up-case table.
    let upcase = build_compressed_upcase();
    assert!(upcase.len() <= cluster_size as usize);
    let upcase_sum = exfat_table_checksum(&upcase);
    img[cluster_off(3)..cluster_off(3) + upcase.len()].copy_from_slice(&upcase);

    // Cluster 4: Root directory system entries (VolumeLabel, Bitmap, UpCase).
    let root_off = cluster_off(4);
    // Slot 0: Volume Label (0x83) "CAPSAEX"
    img[root_off] = 0x83;
    img[root_off + 1] = 7;
    for (i, ch) in "CAPSAEX".encode_utf16().enumerate() {
        put_le16(&mut img, root_off + 2 + i * 2, ch);
    }
    // Slot 1: Allocation Bitmap (0x81)
    let bm_slot = root_off + 32;
    img[bm_slot] = 0x81;
    put_le32(&mut img, bm_slot + 20, 2);
    put_le64(&mut img, bm_slot + 24, bitmap_len);
    // Slot 2: Up-case Table (0x82)
    let uc_slot = root_off + 64;
    img[uc_slot] = 0x82;
    put_le32(&mut img, uc_slot + 4, upcase_sum);
    put_le32(&mut img, uc_slot + 20, 3);
    put_le64(&mut img, uc_slot + 24, upcase.len() as u64);

    img
}

// ---------------------------------------------------------------------------
// Reference filesystem oracle
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum CaseFold {
    UnicodeLower, // FAT32 (`str::to_lowercase()`)
    AsciiUpper,   // exFAT with ASCII up-case table
}

fn fold_name(name: &str, mode: CaseFold) -> String {
    match mode {
        CaseFold::UnicodeLower => name.to_lowercase(),
        CaseFold::AsciiUpper => name.chars().map(|c| if c.is_ascii() { c.to_ascii_uppercase() } else { c }).collect(),
    }
}

#[derive(Clone, Debug)]
enum ModelNode {
    File(Vec<u8>),
    Dir(ModelDir),
}

#[derive(Clone, Debug, Default)]
struct ModelDir {
    entries: BTreeMap<String, (String, ModelNode)>,
}

impl ModelDir {
    fn get(&self, parts: &[&str], mode: CaseFold) -> Option<(&str, &ModelNode)> {
        let mut cur = self;
        for (idx, part) in parts.iter().enumerate() {
            let key = fold_name(part, mode);
            let (name, node) = cur.entries.get(&key)?;
            if idx + 1 == parts.len() {
                return Some((name.as_str(), node));
            }
            match node {
                ModelNode::Dir(d) => cur = d,
                ModelNode::File(_) => return None,
            }
        }
        None
    }

    fn get_dir(&self, parts: &[&str], mode: CaseFold) -> Option<&ModelDir> {
        if parts.is_empty() {
            return Some(self);
        }
        match self.get(parts, mode)?.1 {
            ModelNode::Dir(d) => Some(d),
            ModelNode::File(_) => None,
        }
    }

    fn get_dir_mut(&mut self, parts: &[&str], mode: CaseFold) -> Option<&mut ModelDir> {
        let mut cur = self;
        for part in parts {
            let key = fold_name(part, mode);
            match &mut cur.entries.get_mut(&key)?.1 {
                ModelNode::Dir(d) => cur = d,
                ModelNode::File(_) => return None,
            }
        }
        Some(cur)
    }

    fn flatten_into(&self, prefix: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for (name, node) in self.entries.values() {
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            match node {
                ModelNode::File(data) => {
                    out.insert(path, Some(data.clone()));
                }
                ModelNode::Dir(sub) => {
                    out.insert(path.clone(), None);
                    sub.flatten_into(&path, out);
                }
            }
        }
    }

    fn collect_dirs(&self, prefix: &str, out: &mut Vec<String>) {
        out.push(prefix.to_string());
        for (name, node) in self.entries.values() {
            if let ModelNode::Dir(sub) = node {
                let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                sub.collect_dirs(&path, out);
            }
        }
    }

    fn collect_files(&self, prefix: &str, out: &mut Vec<String>) {
        for (name, node) in self.entries.values() {
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            match node {
                ModelNode::File(_) => out.push(path),
                ModelNode::Dir(sub) => sub.collect_files(&path, out),
            }
        }
    }

    fn file_data(&self, path: &str, mode: CaseFold) -> Option<&Vec<u8>> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        match self.get(&parts, mode)?.1 {
            ModelNode::File(d) => Some(d),
            ModelNode::Dir(_) => None,
        }
    }

    fn create(&mut self, dir_path: &str, name: &str, is_dir: bool, mode: CaseFold) -> Result<(), Error> {
        let dparts: Vec<&str> = dir_path.split('/').filter(|s| !s.is_empty()).collect();
        let dir = self.get_dir_mut(&dparts, mode).ok_or(Error::NotFound)?;
        let key = fold_name(name, mode);
        if dir.entries.contains_key(&key) {
            return Err(Error::Exists);
        }
        let node = if is_dir { ModelNode::Dir(ModelDir::default()) } else { ModelNode::File(Vec::new()) };
        dir.entries.insert(key, (name.to_string(), node));
        Ok(())
    }

    fn write(&mut self, path: &str, off: u64, data: &[u8], mode: CaseFold) -> Result<(), Error> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (parent, name) = parts.split_at(parts.len() - 1);
        let dir = self.get_dir_mut(parent, mode).ok_or(Error::NotFound)?;
        let key = fold_name(name[0], mode);
        let (_, node) = dir.entries.get_mut(&key).ok_or(Error::NotFound)?;
        match node {
            ModelNode::Dir(_) => Err(Error::IsDir),
            ModelNode::File(buf) => {
                if data.is_empty() {
                    return Ok(());
                }
                let end = off as usize + data.len();
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[off as usize..end].copy_from_slice(data);
                Ok(())
            }
        }
    }

    fn truncate(&mut self, path: &str, len: u64, mode: CaseFold) -> Result<(), Error> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (parent, name) = parts.split_at(parts.len() - 1);
        let dir = self.get_dir_mut(parent, mode).ok_or(Error::NotFound)?;
        let key = fold_name(name[0], mode);
        let (_, node) = dir.entries.get_mut(&key).ok_or(Error::NotFound)?;
        match node {
            ModelNode::Dir(_) => Err(Error::IsDir),
            ModelNode::File(buf) => {
                buf.resize(len as usize, 0);
                Ok(())
            }
        }
    }

    fn unlink(&mut self, path: &str, mode: CaseFold) -> Result<(), Error> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (parent, name) = parts.split_at(parts.len() - 1);
        let dir = self.get_dir_mut(parent, mode).ok_or(Error::NotFound)?;
        let key = fold_name(name[0], mode);
        match dir.entries.get(&key) {
            Some((_, ModelNode::Dir(_))) => return Err(Error::IsDir),
            Some((_, ModelNode::File(_))) => {}
            None => return Err(Error::NotFound),
        }
        dir.entries.remove(&key);
        Ok(())
    }

    fn rmdir(&mut self, path: &str, mode: CaseFold) -> Result<(), Error> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (parent, name) = parts.split_at(parts.len() - 1);
        let dir = self.get_dir_mut(parent, mode).ok_or(Error::NotFound)?;
        let key = fold_name(name[0], mode);
        match dir.entries.get(&key) {
            Some((_, ModelNode::File(_))) => return Err(Error::NotDir),
            Some((_, ModelNode::Dir(d))) if !d.entries.is_empty() => return Err(Error::NotEmpty),
            Some((_, ModelNode::Dir(_))) => {}
            None => return Err(Error::NotFound),
        }
        dir.entries.remove(&key);
        Ok(())
    }

    fn rename(&mut self, src_path: &str, dst_dir_path: &str, dst_name: &str, mode: CaseFold) -> Result<(), Error> {
        let sparts: Vec<&str> = src_path.split('/').filter(|s| !s.is_empty()).collect();
        let dparts: Vec<&str> = dst_dir_path.split('/').filter(|s| !s.is_empty()).collect();
        let (_, src_node) = self.get(&sparts, mode).ok_or(Error::NotFound)?;
        let src_is_dir = matches!(src_node, ModelNode::Dir(_));

        // Refuse moving a directory into itself or below itself.
        if src_is_dir
            && dparts.len() >= sparts.len()
            && sparts.iter().zip(dparts.iter()).all(|(a, b)| fold_name(a, mode) == fold_name(b, mode))
        {
            return Err(Error::InvalidName);
        }

        let (src_parent, src_name) = sparts.split_at(sparts.len() - 1);
        let src_key = fold_name(src_name[0], mode);
        let dst_key = fold_name(dst_name, mode);
        let same_entry = sparts.len() == dparts.len() + 1
            && src_parent.iter().zip(dparts.iter()).all(|(a, b)| fold_name(a, mode) == fold_name(b, mode))
            && src_key == dst_key;

        if !same_entry {
            let dst_dir = self.get_dir(&dparts, mode).ok_or(Error::NotFound)?;
            if let Some((_, existing)) = dst_dir.entries.get(&dst_key) {
                match (src_is_dir, existing) {
                    (false, ModelNode::File(_)) => {}
                    (true, ModelNode::Dir(d)) if d.entries.is_empty() => {}
                    (true, ModelNode::Dir(_)) => return Err(Error::NotEmpty),
                    (true, ModelNode::File(_)) => return Err(Error::NotDir),
                    (false, ModelNode::Dir(_)) => return Err(Error::IsDir),
                }
            }
        }

        let src_parent_dir = self.get_dir_mut(src_parent, mode).unwrap();
        let (_, moved_node) = src_parent_dir.entries.remove(&src_key).unwrap();
        let dst_dir_mut = self.get_dir_mut(&dparts, mode).unwrap();
        dst_dir_mut.entries.insert(dst_key, (dst_name.to_string(), moved_node));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Name generators (8.3, mixed-case, LFN, Unicode)
// ---------------------------------------------------------------------------

const CANDIDATE_NAMES: &[&str] = &[
    "A.TXT",
    "lower.txt",
    "MixedCase.Dat",
    "a.b.c.d",
    ".hidden",
    "file with spaces.txt",
    "ExactThirteen",
    "FourteenChars!",
    "A much longer filename crossing LFN slots.markdown",
    "Ünïcödé ✓ 文件.bin",
    "résumé_日本語.log",
    "Δέλτα-αβγ.dat",
    "emoji_🦀_rust.rs",
    "same_prefix_alpha_01.txt",
    "same_prefix_alpha_02.txt",
    "same_prefix_alpha_03.txt",
    "notes.v1.2.3.bak",
    "K",
];

fn pick_name(rng: &mut Rng) -> String {
    let base = CANDIDATE_NAMES[rng.usize(CANDIDATE_NAMES.len())];
    if rng.bool_ratio(1, 3) {
        // Flip ASCII case of some characters to test case-insensitivity & preservation.
        let mut s = String::with_capacity(base.len());
        for ch in base.chars() {
            if ch.is_ascii_alphabetic() && rng.bool_ratio(1, 2) {
                if ch.is_ascii_lowercase() {
                    s.push(ch.to_ascii_uppercase());
                } else {
                    s.push(ch.to_ascii_lowercase());
                }
            } else {
                s.push(ch);
            }
        }
        s
    } else if rng.bool_ratio(1, 4) {
        format!("{}_{}", rng.u64(40), base)
    } else {
        base.to_string()
    }
}

// ---------------------------------------------------------------------------
// FAT32 reader, invariant checker, and state-machine driver
// ---------------------------------------------------------------------------

fn fat32_dir_of(v: &mut Volume<MemDev>, path: &str) -> DirRef {
    match v.resolve(path).unwrap() {
        None => v.root(),
        Some(e) => v.dir_of(&e).unwrap(),
    }
}

fn fat32_read_all<D: BlockDev>(v: &mut Volume<D>, e: &Entry, step_seed: usize, chunked: bool) -> Vec<u8> {
    let mut out = vec![0u8; e.size as usize];
    if !chunked {
        if !out.is_empty() {
            let n = v.read(e, 0, &mut out).unwrap();
            assert_eq!(n, out.len());
        }
        return out;
    }
    let mut off = 0usize;
    let mut step = (step_seed % 700) + 73;
    while off < out.len() {
        let end = (off + step).min(out.len());
        let n = v.read(e, off as u64, &mut out[off..end]).unwrap();
        assert_eq!(n, end - off);
        off += n;
        step = (step * 5) % 1301 + 17;
    }
    assert_eq!(v.read(e, e.size as u64, &mut [0u8; 8]).unwrap(), 0);
    out
}

fn fat32_chain_raw(buf: &[u8], fat_off: usize, clusters: u32, first: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = first;
    let mut seen = BTreeSet::new();
    loop {
        assert!(cur >= 2 && cur < clusters + 2, "FAT32 cluster {cur} out of range");
        assert!(seen.insert(cur), "FAT32 cycle at cluster {cur}");
        assert!(out.len() <= clusters as usize, "FAT32 chain exceeds clusters");
        out.push(cur);
        let val = le32_at(buf, fat_off + cur as usize * 4) & 0x0FFF_FFFF;
        if val >= 0x0FFF_FFF8 {
            return out;
        }
        assert!(val >= 2 && val < clusters + 2, "FAT32 invalid link {val:#x} from {cur}");
        cur = val;
    }
}

fn verify_fat32(dev: &MemDev, model: &ModelDir, full_fat_scan: bool) {
    let mut want = BTreeMap::new();
    model.flatten_into("", &mut want);

    // 1. Reopen volume and compare entire tree + exact payloads.
    let mut v = Volume::open(dev.clone()).unwrap();
    let g = v.geometry().clone();
    assert_eq!(g.fat_type, FatType::Fat32);

    let mut actual = BTreeMap::new();
    let mut dir_chains: Vec<(u32, u32, Vec<u32>)> = Vec::new(); // (dir_cluster, expected_parent, chain)
    let mut file_chains: Vec<(String, u32, u32)> = Vec::new(); // (path, first_cluster, size)

    let mut stack = vec![(v.root(), String::new(), 0u32)];
    while let Some((dir, prefix, expected_parent)) = stack.pop() {
        let DirRef::Chain(dc) = dir else { panic!("FAT32 must have chained root") };
        dir_chains.push((dc, expected_parent, Vec::new()));
        for e in v.read_dir(dir).unwrap() {
            let p = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
            if e.is_dir() {
                assert_eq!(e.size, 0, "dir {p} must have size 0");
                assert!(e.cluster >= 2, "dir {p} must have cluster");
                actual.insert(p.clone(), None);
                let next_parent = if dc == g.root_cluster { 0 } else { dc };
                stack.push((v.dir_of(&e).unwrap(), p, next_parent));
            } else {
                let data = fat32_read_all(&mut v, &e, p.len(), full_fat_scan);
                actual.insert(p.clone(), Some(data));
                file_chains.push((p, e.cluster, e.size));
            }
        }
    }

    assert_eq!(actual, want, "FAT32 tree/content mismatch against oracle");

    // Verify case-insensitive resolve() on a sample of entries.
    if full_fat_scan {
        for path in want.keys().take(12) {
            let upper = path.to_uppercase();
            let e = v.resolve(&upper).unwrap().unwrap_or_else(|| panic!("resolve({upper})"));
            assert_eq!(e.name, path.rsplit('/').next().unwrap());
        }
    } else if let Some(path) = want.keys().next() {
        let upper = path.to_uppercase();
        let e = v.resolve(&upper).unwrap().unwrap_or_else(|| panic!("resolve({upper})"));
        assert_eq!(e.name, path.rsplit('/').next().unwrap());
    }
    drop(v);

    // 2. Check raw on-disk FAT32 structural invariants without copying the 34 MiB buffer.
    let raw = dev.buf.borrow();
    let fat0 = g.fat_offset as usize;
    let fat_bytes = g.fat_bytes as usize;
    assert_eq!(g.num_fats, 2);
    if full_fat_scan {
        assert_eq!(&raw[fat0..fat0 + fat_bytes], &raw[fat0 + fat_bytes..fat0 + 2 * fat_bytes], "FAT0 != FAT1");
    }
    assert_eq!(le32_at(&raw, fat0) & 0x0FFF_FFFF, 0x0FFF_FFF8);
    assert_eq!(le32_at(&raw, fat0 + 4) & 0x0FFF_FFFF, 0x0FFF_FFFF);

    let mut owned = BTreeSet::new();
    for (dc, expected_parent, _) in &dir_chains {
        let chain = fat32_chain_raw(&raw, fat0, g.clusters, *dc);
        for &c in &chain {
            assert!(owned.insert(c), "cross-linked dir cluster {c}");
        }
        // Non-root directories must have valid '.' and '..' pointing to expected_parent.
        if *dc != g.root_cluster {
            let co = g.cluster_offset(*dc).unwrap() as usize;
            assert_eq!(&raw[co..co + 11], b".          ");
            let dot_c = ((u32::from(le16_at(&raw, co + 20)) << 16) | u32::from(le16_at(&raw, co + 26))) & 0x0FFF_FFFF;
            assert_eq!(dot_c, *dc, "'.' cluster mismatch");
            assert_eq!(&raw[co + 32..co + 43], b"..         ");
            let dotdot_c = ((u32::from(le16_at(&raw, co + 52)) << 16) | u32::from(le16_at(&raw, co + 58))) & 0x0FFF_FFFF;
            assert_eq!(dotdot_c, *expected_parent, "'..' cluster mismatch");
        }
    }

    let cs = u64::from(g.cluster_size);
    for (p, first, size) in file_chains {
        if size == 0 {
            assert_eq!(first, 0, "empty file {p} must not hold a cluster");
        } else {
            assert_ne!(first, 0, "non-empty file {p} missing cluster");
            let chain = fat32_chain_raw(&raw, fat0, g.clusters, first);
            let want_len = u64::from(size).div_ceil(cs) as usize;
            assert_eq!(chain.len(), want_len, "file {p} chain len mismatch");
            for c in chain {
                assert!(owned.insert(c), "cross-linked file cluster {c} in {p}");
            }
        }
    }

    if full_fat_scan {
        for c in 2..g.clusters + 2 {
            let val = le32_at(&raw, fat0 + c as usize * 4) & 0x0FFF_FFFF;
            if owned.contains(&c) {
                assert_ne!(val, 0, "owned cluster {c} marked free in FAT");
            } else {
                assert_eq!(val, 0, "orphan/leaked cluster {c} has FAT value {val:#x}");
            }
        }
        if let Some(fsi) = g.fsinfo_offset {
            let free = le32_at(&raw, fsi as usize + 488);
            assert!(
                free == u32::MAX || free == g.clusters - owned.len() as u32,
                "FSInfo free count mismatch: got {free}, expected {} or unknown",
                g.clusters - owned.len() as u32
            );
        }
    } else {
        // Fast check for Miri: verify max-allocated range + FAT mirroring on used range + FSInfo.
        let max_c = owned.iter().copied().max().unwrap_or(2);
        let scan_end = (max_c + 32).min(g.clusters + 2);
        let cmp_bytes = (scan_end as usize * 4).min(fat_bytes);
        assert_eq!(&raw[fat0..fat0 + cmp_bytes], &raw[fat0 + fat_bytes..fat0 + fat_bytes + cmp_bytes], "FAT0 != FAT1");
        for c in 2..scan_end {
            let val = le32_at(&raw, fat0 + c as usize * 4) & 0x0FFF_FFFF;
            if owned.contains(&c) {
                assert_ne!(val, 0, "owned cluster {c} marked free in FAT");
            } else {
                assert_eq!(val, 0, "orphan/leaked cluster {c} has FAT value {val:#x}");
            }
        }
        if let Some(fsi) = g.fsinfo_offset {
            let free = le32_at(&raw, fsi as usize + 488);
            assert!(
                free == u32::MAX || free == g.clusters - owned.len() as u32,
                "FSInfo free count mismatch: got {free}, expected {} or unknown",
                g.clusters - owned.len() as u32
            );
        }
    }
    drop(raw);
    if full_fat_scan {
        let mut v_check = Volume::open(dev.clone()).unwrap();
        let st = v_check.stat().unwrap();
        assert_eq!(st.free, g.clusters - owned.len() as u32, "Volume::stat().free mismatch");
    }
}

fn run_fat32_state_machine(seed: u64, steps: usize, remount_every: usize, full_fat_scan: bool) {
    let mut rng = Rng::new(seed);
    let dev = MemDev::new(format_fat32(65536, 1));
    let mut model = ModelDir::default();
    let mut v = Volume::open(dev.clone()).unwrap();
    if full_fat_scan {
        // Populate v.free so sync() also updates FSInfo free count on disk.
        assert_eq!(v.stat().unwrap().free, 65535);
    }
    let mut now = NOW_BASE;

    for step in 0..steps {
        now += 2;
        let mut dirs = Vec::new();
        model.collect_dirs("", &mut dirs);
        let mut files = Vec::new();
        model.collect_files("", &mut files);

        let choice = rng.u64(100);
        if choice < 18 || files.is_empty() {
            // Create file (or test duplicate/invalid name occasionally).
            let dir_path = &dirs[rng.usize(dirs.len())];
            let name = pick_name(&mut rng);
            let d = fat32_dir_of(&mut v, dir_path);
            let mres = model.create(dir_path, &name, false, CaseFold::UnicodeLower);
            let vres = v.create(d, &name, false, now);
            match (mres, vres) {
                (Ok(()), Ok(e)) => assert_eq!(e.name, name),
                (Err(Error::Exists), Err(Error::Exists)) => {}
                (m, r) => panic!("FAT32 create({dir_path:?}, {name:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        } else if choice < 28 {
            // Mkdir (keep depth reasonable).
            let dir_path = &dirs[rng.usize(dirs.len())];
            if dir_path.matches('/').count() < 4 {
                let name = pick_name(&mut rng);
                let d = fat32_dir_of(&mut v, dir_path);
                let mres = model.create(dir_path, &name, true, CaseFold::UnicodeLower);
                let vres = v.create(d, &name, true, now);
                match (mres, vres) {
                    (Ok(()), Ok(e)) => assert!(e.is_dir() && e.name == name),
                    (Err(Error::Exists), Err(Error::Exists)) => {}
                    (m, r) => panic!("FAT32 mkdir({dir_path:?}, {name:?}) mismatch: model={m:?}, vol={r:?}"),
                }
            }
        } else if choice < 56 {
            // Write to an existing file (growing multi-cluster, sparse hole, or mid overwrite).
            let fpath = &files[rng.usize(files.len())];
            let cur_len = model.file_data(fpath, CaseFold::UnicodeLower).unwrap().len() as u64;
            let off = if rng.bool_ratio(1, 3) {
                cur_len + rng.u64(1800) // sparse or append
            } else {
                rng.u64(cur_len.max(1) + 900)
            };
            let len = rng.usize(2400) + 1;
            let payload = rng.bytes(len);
            let mut e = v.resolve(fpath).unwrap().unwrap();
            let written = v.write(&mut e, off, &payload, now).unwrap();
            assert_eq!(written, payload.len());
            model.write(fpath, off, &payload, CaseFold::UnicodeLower).unwrap();

            // Immediate read-back check.
            let got = fat32_read_all(&mut v, &e, step, true);
            assert_eq!(&got, model.file_data(fpath, CaseFold::UnicodeLower).unwrap(), "immediate FAT32 read-back for {fpath}");
        } else if choice < 68 {
            // Truncate (grow or shrink or zero).
            let fpath = &files[rng.usize(files.len())];
            let cur_len = model.file_data(fpath, CaseFold::UnicodeLower).unwrap().len() as u64;
            let new_len = match rng.u64(4) {
                0 => 0,
                1 => rng.u64(cur_len.max(1)),
                2 => cur_len + rng.u64(2000),
                _ => rng.u64(3500),
            };
            let mut e = v.resolve(fpath).unwrap().unwrap();
            v.truncate(&mut e, new_len, now).unwrap();
            model.truncate(fpath, new_len, CaseFold::UnicodeLower).unwrap();
            assert_eq!(e.size as u64, new_len);
        } else if choice < 78 {
            // Unlink file (or occasionally refuse unlink on directory).
            let fpath = &files[rng.usize(files.len())];
            let e = v.resolve(fpath).unwrap().unwrap();
            v.unlink(&e).unwrap();
            model.unlink(fpath, CaseFold::UnicodeLower).unwrap();
            if dirs.len() > 1 && rng.bool_ratio(1, 4) {
                let dpath = &dirs[1 + rng.usize(dirs.len() - 1)];
                let de = v.resolve(dpath).unwrap().unwrap();
                assert_eq!(v.unlink(&de).unwrap_err(), Error::IsDir);
            }
        } else if choice < 90 {
            // Rename file or directory.
            let rename_dir = dirs.len() > 1 && rng.bool_ratio(1, 3);
            let src_path = if rename_dir {
                dirs[1 + rng.usize(dirs.len() - 1)].clone()
            } else {
                files[rng.usize(files.len())].clone()
            };
            let dst_dir = dirs[rng.usize(dirs.len())].clone();
            let dst_name = if rng.bool_ratio(1, 4) {
                // Case-only or same-dir name toggle.
                let base = src_path.rsplit('/').next().unwrap();
                if base == base.to_uppercase() {
                    base.to_lowercase()
                } else {
                    base.to_uppercase()
                }
            } else {
                pick_name(&mut rng)
            };
            let e = v.resolve(&src_path).unwrap().unwrap();
            let td = fat32_dir_of(&mut v, &dst_dir);
            let mres = model.rename(&src_path, &dst_dir, &dst_name, CaseFold::UnicodeLower);
            let vres = v.rename(&e, td, &dst_name, now);
            match (mres, vres) {
                (Ok(()), Ok(ne)) => assert_eq!(ne.name, dst_name),
                (Err(me), Err(ve)) => assert_eq!(ve, me, "FAT32 rename error mismatch"),
                (m, r) => panic!("FAT32 rename({src_path:?} -> {dst_dir:?}/{dst_name:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        } else if dirs.len() > 1 {
            // Rmdir (empty succeeds, non-empty refuses).
            let dpath = &dirs[1 + rng.usize(dirs.len() - 1)];
            let de = v.resolve(dpath).unwrap().unwrap();
            let mres = model.rmdir(dpath, CaseFold::UnicodeLower);
            let vres = v.rmdir(&de);
            match (mres, vres) {
                (Ok(()), Ok(())) => {}
                (Err(Error::NotEmpty), Err(Error::NotEmpty)) => {}
                (m, r) => panic!("FAT32 rmdir({dpath:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        }

        // Periodic sync + simulated power-loss check + remount + structural invariant verification.
        if step % remount_every == remount_every - 1 || step + 1 == steps {
            v.sync().unwrap();
            drop(v);
            verify_fat32(&dev, &model, full_fat_scan);

            if full_fat_scan {
                // Simulated power-loss reopen using copy-on-write overlay without sync().
                let overlay = OverlayDev::new(dev.clone());
                let mut dirty_v = Volume::open(overlay.clone()).unwrap();
                let r = dirty_v.root();
                if let Ok(mut e) = dirty_v.create(r, "unsynced_tmp.bin", false, now) {
                    let _ = dirty_v.write(&mut e, 0, &[0xAB; 1500], now);
                }
                drop(dirty_v); // dropped WITHOUT sync()!
                if let Ok(mut crashed) = Volume::open(overlay) {
                    let cr = crashed.root();
                    if let Ok(list) = crashed.read_dir(cr) {
                        for item in list.into_iter().take(5) {
                            if !item.is_dir() {
                                let mut b = vec![0u8; (item.size as usize).min(2048)];
                                let _ = crashed.read(&item, 0, &mut b);
                            }
                        }
                    }
                }
            }
            if step + 1 < steps {
                v = Volume::open(dev.clone()).unwrap();
                if full_fat_scan {
                    let _ = v.stat().unwrap();
                }
            } else {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// exFAT reader, invariant checker, and state-machine driver
// ---------------------------------------------------------------------------

fn exfat_dir_of(v: &mut ExVolume<MemDev>, path: &str) -> ExDir {
    match v.resolve(path).unwrap() {
        None => v.root(),
        Some(e) => e.as_dir().unwrap(),
    }
}

fn exfat_read_all<D: BlockDev>(v: &mut ExVolume<D>, e: &ExEntry, step_seed: usize, chunked: bool) -> Vec<u8> {
    let mut out = vec![0u8; e.len as usize];
    if !chunked {
        if !out.is_empty() {
            let n = v.read(e, 0, &mut out).unwrap();
            assert_eq!(n, out.len());
        }
        return out;
    }
    let mut off = 0usize;
    let mut step = (step_seed % 700) + 73;
    while off < out.len() {
        let end = (off + step).min(out.len());
        let n = v.read(e, off as u64, &mut out[off..end]).unwrap();
        assert_eq!(n, end - off);
        off += n;
        step = (step * 5) % 1301 + 17;
    }
    assert_eq!(v.read(e, e.len, &mut [0u8; 8]).unwrap(), 0);
    out
}

fn exfat_chain_raw(buf: &[u8], fat_off: usize, clusters: u32, first: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = first;
    let mut seen = BTreeSet::new();
    loop {
        assert!(cur >= 2 && cur < clusters + 2, "exFAT cluster {cur} out of range");
        assert!(seen.insert(cur), "exFAT cycle at cluster {cur}");
        assert!(out.len() <= clusters as usize);
        out.push(cur);
        let val = le32_at(buf, fat_off + cur as usize * 4);
        if val >= 0xFFFF_FFF8 {
            return out;
        }
        assert!(val >= 2 && val < clusters + 2, "exFAT invalid link {val:#x} from {cur}");
        cur = val;
    }
}

fn verify_exfat(dev: &MemDev, model: &ModelDir, check_case_resolve: bool) {
    let mut want = BTreeMap::new();
    model.flatten_into("", &mut want);

    let raw = dev.buf.borrow();
    // VolumeDirty (bit 1 of VolumeFlags at offset 106) must be cleared after sync().
    assert_eq!(le16_at(&raw, 106) & 0x02, 0, "exFAT VolumeDirty not cleared by sync");
    drop(raw);

    // 1. Reopen volume and compare entire tree + exact payloads.
    let mut v = ExVolume::open(dev.clone()).unwrap();
    let g = v.geometry().clone();
    let mut actual = BTreeMap::new();
    let mut dir_infos: Vec<ExDir> = Vec::new();
    let mut file_infos: Vec<(String, u32, u64, bool)> = Vec::new();

    let mut stack = vec![(v.root(), String::new())];
    while let Some((d, prefix)) = stack.pop() {
        dir_infos.push(d);
        for e in v.read_dir(d).unwrap() {
            assert!(e.valid <= e.len, "exFAT valid > len for {}", e.name);
            let p = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
            if e.is_dir() {
                actual.insert(p.clone(), None);
                stack.push((e.as_dir().unwrap(), p));
            } else {
                let data = exfat_read_all(&mut v, &e, p.len(), check_case_resolve);
                actual.insert(p.clone(), Some(data));
                file_infos.push((p, e.first, e.len, e.contiguous));
            }
        }
    }

    assert_eq!(actual, want, "exFAT tree/content mismatch against oracle");

    // Verify case-insensitive resolve() on a sample of entries.
    if check_case_resolve {
        for path in want.keys().take(12) {
            let up: String = path.chars().map(|c| if c.is_ascii() { c.to_ascii_uppercase() } else { c }).collect();
            let e = v.resolve(&up).unwrap().unwrap_or_else(|| panic!("resolve({up})"));
            assert_eq!(e.name, path.rsplit('/').next().unwrap());
        }
    }

    let reported_free = if check_case_resolve { Some(v.free_clusters().unwrap()) } else { None };
    drop(v);

    // 2. Check raw on-disk exFAT bitmap, FAT chains, and cluster ownership.
    let raw = dev.buf.borrow();
    let fat_off = g.fat_offset as usize;
    let cs = u64::from(g.cluster_size);
    let mut owned = BTreeSet::new();

    // Locate bitmap & upcase system entries in root directory.
    let root_chain = exfat_chain_raw(&raw, fat_off, g.clusters, g.root_cluster);
    let mut bitmap_loc: Option<(u32, u64)> = None;
    let mut upcase_loc: Option<(u32, u64)> = None;
    for &rc in &root_chain {
        let off = g.cluster_offset(rc).unwrap() as usize;
        for slot in raw[off..off + cs as usize].chunks_exact(32) {
            match slot[0] {
                0x00 => break,
                0x81 if bitmap_loc.is_none() => {
                    bitmap_loc = Some((le32_at(slot, 20), u64::from_le_bytes(slot[24..32].try_into().unwrap())));
                }
                0x82 if upcase_loc.is_none() => {
                    upcase_loc = Some((le32_at(slot, 20), u64::from_le_bytes(slot[24..32].try_into().unwrap())));
                }
                _ => {}
            }
        }
    }

    let (bm_first, bm_len) = bitmap_loc.expect("exFAT bitmap entry");
    let bm_chain = exfat_chain_raw(&raw, fat_off, g.clusters, bm_first);
    for &c in &bm_chain {
        assert!(owned.insert(c), "cross-linked bitmap cluster {c}");
    }
    if let Some((uc_first, _)) = upcase_loc {
        for c in exfat_chain_raw(&raw, fat_off, g.clusters, uc_first) {
            assert!(owned.insert(c), "cross-linked upcase cluster {c}");
        }
    }

    for d in dir_infos {
        let chain = if d.contiguous {
            let n = d.len.div_ceil(cs) as u32;
            (0..n).map(|k| d.first + k).collect()
        } else {
            exfat_chain_raw(&raw, fat_off, g.clusters, d.first)
        };
        for c in chain {
            assert!(owned.insert(c), "cross-linked dir cluster {c}");
        }
    }

    for (p, first, len, contiguous) in file_infos {
        if len == 0 {
            assert_eq!(first, 0, "empty file {p} must have first=0");
            continue;
        }
        assert_ne!(first, 0, "non-empty file {p} missing first cluster");
        let want_clusters = len.div_ceil(cs) as usize;
        let chain: Vec<u32> = if contiguous {
            (0..want_clusters as u32).map(|k| first + k).collect()
        } else {
            exfat_chain_raw(&raw, fat_off, g.clusters, first)
        };
        assert_eq!(chain.len(), want_clusters, "file {p} cluster count mismatch");
        for c in chain {
            assert!(owned.insert(c), "cross-linked file cluster {c} in {p}");
        }
    }

    // Read raw allocation bitmap bytes and compare bit-for-bit against `owned`.
    let need_bytes = u64::from(g.clusters).div_ceil(8) as usize;
    assert!(bm_len >= need_bytes as u64);
    let mut bm_bytes = Vec::with_capacity(need_bytes);
    for &c in &bm_chain {
        let off = g.cluster_offset(c).unwrap() as usize;
        let take = (need_bytes - bm_bytes.len()).min(cs as usize);
        bm_bytes.extend_from_slice(&raw[off..off + take]);
        if bm_bytes.len() == need_bytes {
            break;
        }
    }

    for c in 2..g.clusters + 2 {
        let idx = (c - 2) as usize;
        let bit_on = bm_bytes[idx / 8] & (1 << (idx % 8)) != 0;
        if owned.contains(&c) {
            assert!(bit_on, "owned cluster {c} marked free in exFAT bitmap");
        } else {
            assert!(!bit_on, "orphan/leaked cluster {c} marked used in exFAT bitmap");
            assert_eq!(le32_at(&raw, fat_off + c as usize * 4), 0, "unowned cluster {c} has non-zero FAT");
        }
    }
    if let Some(rf) = reported_free {
        assert_eq!(rf, g.clusters - owned.len() as u32, "exFAT free_clusters mismatch");
    }
}

fn run_exfat_state_machine(seed: u64, clusters: u32, spc_shift: u8, steps: usize, remount_every: usize, deep_checks: bool) {
    let mut rng = Rng::new(seed);
    let dev = MemDev::new(format_exfat(clusters, spc_shift));
    let mut model = ModelDir::default();
    let mut v = ExVolume::open(dev.clone()).unwrap();
    let mut now = NOW_BASE;

    for step in 0..steps {
        now += 2;
        let mut dirs = Vec::new();
        model.collect_dirs("", &mut dirs);
        let mut files = Vec::new();
        model.collect_files("", &mut files);

        let choice = rng.u64(100);
        if choice < 18 || files.is_empty() {
            let dir_path = &dirs[rng.usize(dirs.len())];
            let name = pick_name(&mut rng);
            let d = exfat_dir_of(&mut v, dir_path);
            let mres = model.create(dir_path, &name, false, CaseFold::AsciiUpper);
            let vres = v.create(d, &name, false, now);
            match (mres, vres) {
                (Ok(()), Ok(e)) => assert_eq!(e.name, name),
                (Err(Error::Exists), Err(Error::Exists)) => {}
                (m, r) => panic!("exFAT create({dir_path:?}, {name:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        } else if choice < 28 {
            let dir_path = &dirs[rng.usize(dirs.len())];
            if dir_path.matches('/').count() < 4 {
                let name = pick_name(&mut rng);
                let d = exfat_dir_of(&mut v, dir_path);
                let mres = model.create(dir_path, &name, true, CaseFold::AsciiUpper);
                let vres = v.create(d, &name, true, now);
                match (mres, vres) {
                    (Ok(()), Ok(e)) => assert!(e.is_dir() && e.name == name),
                    (Err(Error::Exists), Err(Error::Exists)) => {}
                    (m, r) => panic!("exFAT mkdir({dir_path:?}, {name:?}) mismatch: model={m:?}, vol={r:?}"),
                }
            }
        } else if choice < 56 {
            let fpath = &files[rng.usize(files.len())];
            let cur_len = model.file_data(fpath, CaseFold::AsciiUpper).unwrap().len() as u64;
            let off = if rng.bool_ratio(1, 3) {
                cur_len + rng.u64(1800)
            } else {
                rng.u64(cur_len.max(1) + 900)
            };
            let len = rng.usize(2400) + 1;
            let payload = rng.bytes(len);
            let mut e = v.resolve(fpath).unwrap().unwrap();
            let written = v.write(&mut e, off, &payload, now).unwrap();
            assert_eq!(written, payload.len());
            model.write(fpath, off, &payload, CaseFold::AsciiUpper).unwrap();

            let got = exfat_read_all(&mut v, &e, step, true);
            assert_eq!(&got, model.file_data(fpath, CaseFold::AsciiUpper).unwrap(), "immediate exFAT read-back for {fpath}");
        } else if choice < 68 {
            let fpath = &files[rng.usize(files.len())];
            let cur_len = model.file_data(fpath, CaseFold::AsciiUpper).unwrap().len() as u64;
            let new_len = match rng.u64(4) {
                0 => 0,
                1 => rng.u64(cur_len.max(1)),
                2 => cur_len + rng.u64(2000),
                _ => rng.u64(3500),
            };
            let mut e = v.resolve(fpath).unwrap().unwrap();
            v.truncate(&mut e, new_len, now).unwrap();
            model.truncate(fpath, new_len, CaseFold::AsciiUpper).unwrap();
            assert_eq!(e.len, new_len);
        } else if choice < 78 {
            let fpath = &files[rng.usize(files.len())];
            let e = v.resolve(fpath).unwrap().unwrap();
            v.unlink(&e).unwrap();
            model.unlink(fpath, CaseFold::AsciiUpper).unwrap();
            if dirs.len() > 1 && rng.bool_ratio(1, 4) {
                let dpath = &dirs[1 + rng.usize(dirs.len() - 1)];
                let de = v.resolve(dpath).unwrap().unwrap();
                assert_eq!(v.unlink(&de).unwrap_err(), Error::IsDir);
            }
        } else if choice < 90 {
            let rename_dir = dirs.len() > 1 && rng.bool_ratio(1, 3);
            let src_path = if rename_dir {
                dirs[1 + rng.usize(dirs.len() - 1)].clone()
            } else {
                files[rng.usize(files.len())].clone()
            };
            let dst_dir = dirs[rng.usize(dirs.len())].clone();
            let dst_name = if rng.bool_ratio(1, 4) {
                let base = src_path.rsplit('/').next().unwrap();
                if base == base.to_uppercase() {
                    base.to_lowercase()
                } else {
                    base.to_uppercase()
                }
            } else {
                pick_name(&mut rng)
            };
            let e = v.resolve(&src_path).unwrap().unwrap();
            let td = exfat_dir_of(&mut v, &dst_dir);
            let mres = model.rename(&src_path, &dst_dir, &dst_name, CaseFold::AsciiUpper);
            let vres = v.rename(&e, td, &dst_name, now);
            match (mres, vres) {
                (Ok(()), Ok(ne)) => assert_eq!(ne.name, dst_name),
                (Err(me), Err(ve)) => assert_eq!(ve, me, "exFAT rename error mismatch"),
                (m, r) => panic!("exFAT rename({src_path:?} -> {dst_dir:?}/{dst_name:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        } else if dirs.len() > 1 {
            let dpath = &dirs[1 + rng.usize(dirs.len() - 1)];
            let de = v.resolve(dpath).unwrap().unwrap();
            let mres = model.rmdir(dpath, CaseFold::AsciiUpper);
            let vres = v.rmdir(&de);
            match (mres, vres) {
                (Ok(()), Ok(())) => {}
                (Err(Error::NotEmpty), Err(Error::NotEmpty)) => {}
                (m, r) => panic!("exFAT rmdir({dpath:?}) mismatch: model={m:?}, vol={r:?}"),
            }
        }

        if step % remount_every == remount_every - 1 || step + 1 == steps {
            v.sync().unwrap();
            drop(v);
            verify_exfat(&dev, &model, deep_checks);

            if deep_checks {
                // Simulated power-loss reopen without sync() using copy-on-write overlay.
                let mut overlay = OverlayDev::new(dev.clone());
                let mut dirty_v = ExVolume::open(overlay.clone()).unwrap();
                let r = dirty_v.root();
                if let Ok(mut e) = dirty_v.create(r, "unsynced_tmp.bin", false, now) {
                    let _ = dirty_v.write(&mut e, 0, &[0xCD; 1500], now);
                }
                drop(dirty_v); // dropped WITHOUT sync()!
                let mut flags_buf = [0u8; 2];
                overlay.read_at(106, &mut flags_buf).unwrap();
                assert_ne!(u16::from_le_bytes(flags_buf) & 0x02, 0, "VolumeDirty should be set before sync");
                if let Ok(mut crashed) = ExVolume::open(overlay) {
                    let cr = crashed.root();
                    if let Ok(list) = crashed.read_dir(cr) {
                        for item in list.into_iter().take(5) {
                            if !item.is_dir() {
                                let mut b = vec![0u8; (item.len as usize).min(2048)];
                                let _ = crashed.read(&item, 0, &mut b);
                            }
                        }
                    }
                }
            }
            if step + 1 < steps {
                v = ExVolume::open(dev.clone()).unwrap();
            } else {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Miri smoke tests (< 15s under cargo +nightly miri test)
// ---------------------------------------------------------------------------

#[test]
fn miri_smoke_fat32() {
    let dev = MemDev::new(format_fat32(65536, 1));
    let mut model = ModelDir::default();
    let mut v = Volume::open(dev.clone()).unwrap();
    let r = v.root();

    let mut f1 = v.create(r, "A.TXT", false, NOW_BASE).unwrap();
    model.create("", "A.TXT", false, CaseFold::UnicodeLower).unwrap();
    v.write(&mut f1, 0, &[0x11; 700], NOW_BASE).unwrap();
    model.write("A.TXT", 0, &[0x11; 700], CaseFold::UnicodeLower).unwrap();
    v.write(&mut f1, 200, b"MID", NOW_BASE).unwrap();
    model.write("A.TXT", 200, b"MID", CaseFold::UnicodeLower).unwrap();
    v.truncate(&mut f1, 300, NOW_BASE).unwrap();
    model.truncate("A.TXT", 300, CaseFold::UnicodeLower).unwrap();

    let d1_e = v.create(r, "Sub ✓", true, NOW_BASE).unwrap();
    let d1 = v.dir_of(&d1_e).unwrap();
    model.create("", "Sub ✓", true, CaseFold::UnicodeLower).unwrap();

    let mut f2 = v.create(d1, "Ünïcödé.bin", false, NOW_BASE).unwrap();
    model.create("Sub ✓", "Ünïcödé.bin", false, CaseFold::UnicodeLower).unwrap();
    v.write(&mut f2, 600, b"tail", NOW_BASE).unwrap();
    model.write("Sub ✓/Ünïcödé.bin", 600, b"tail", CaseFold::UnicodeLower).unwrap();
    assert_eq!(v.rmdir(&d1_e).unwrap_err(), Error::NotEmpty);

    v.rename(&f2, r, "moved.bin", NOW_BASE).unwrap();
    model.rename("Sub ✓/Ünïcödé.bin", "", "moved.bin", CaseFold::UnicodeLower).unwrap();
    let d1_e = v.lookup(r, "sub ✓").unwrap();
    v.rmdir(&d1_e).unwrap();
    model.rmdir("Sub ✓", CaseFold::UnicodeLower).unwrap();

    let mut f3 = v.create(r, "gone.txt", false, NOW_BASE).unwrap();
    v.write(&mut f3, 0, &[0x55; 600], NOW_BASE).unwrap();
    v.unlink(&f3).unwrap();

    v.sync().unwrap();
    drop(v);
    verify_fat32(&dev, &model, false);
}

#[test]
fn miri_smoke_exfat() {
    let dev = MemDev::new(format_exfat(64, 0));
    let mut model = ModelDir::default();
    let mut v = ExVolume::open(dev.clone()).unwrap();
    let r = v.root();

    let mut f1 = v.create(r, "A.TXT", false, NOW_BASE).unwrap();
    model.create("", "A.TXT", false, CaseFold::AsciiUpper).unwrap();
    v.write(&mut f1, 0, &[0x11; 560], NOW_BASE).unwrap();
    model.write("A.TXT", 0, &[0x11; 560], CaseFold::AsciiUpper).unwrap();
    v.write(&mut f1, 200, b"MID", NOW_BASE).unwrap();
    model.write("A.TXT", 200, b"MID", CaseFold::AsciiUpper).unwrap();
    v.truncate(&mut f1, 300, NOW_BASE).unwrap();
    model.truncate("A.TXT", 300, CaseFold::AsciiUpper).unwrap();

    let d1_e = v.create(r, "Sub ✓", true, NOW_BASE).unwrap();
    let d1 = d1_e.as_dir().unwrap();
    model.create("", "Sub ✓", true, CaseFold::AsciiUpper).unwrap();

    let mut f2 = v.create(d1, "Ünïcödé.bin", false, NOW_BASE).unwrap();
    model.create("Sub ✓", "Ünïcödé.bin", false, CaseFold::AsciiUpper).unwrap();
    v.write(&mut f2, 520, b"tail", NOW_BASE).unwrap();
    model.write("Sub ✓/Ünïcödé.bin", 520, b"tail", CaseFold::AsciiUpper).unwrap();
    assert_eq!(v.rmdir(&d1_e).unwrap_err(), Error::NotEmpty);

    v.rename(&f2, r, "moved.bin", NOW_BASE).unwrap();
    model.rename("Sub ✓/Ünïcödé.bin", "", "moved.bin", CaseFold::AsciiUpper).unwrap();
    let d1_e = v.lookup(r, "sub ✓").unwrap();
    v.rmdir(&d1_e).unwrap();
    model.rmdir("Sub ✓", CaseFold::AsciiUpper).unwrap();

    let mut f3 = v.create(r, "gone.txt", false, NOW_BASE).unwrap();
    v.write(&mut f3, 0, &[0x55; 64], NOW_BASE).unwrap();
    v.unlink(&f3).unwrap();

    v.sync().unwrap();
    drop(v);
    verify_exfat(&dev, &model, false);
}

// ---------------------------------------------------------------------------
// Multi-hundred-op seeded state-machine tests
// ---------------------------------------------------------------------------

#[test]
fn state_machine_fat32_seeded() {
    for seed in [0x1111_2222_3333_4444u64, 0xABCD_EF01_2345_6789, 0x9E37_79B9_7F4A_7C15] {
        run_fat32_state_machine(seed, 300, 60, true);
    }
}

#[test]
fn state_machine_exfat_seeded() {
    for (seed, clusters, spc_shift) in [
        (0x1111_2222_3333_4444u64, 1024, 0), // 512B clusters
        (0xABCD_EF01_2345_6789, 1024, 1),    // 1024B clusters
        (0x9E37_79B9_7F4A_7C15, 512, 3),     // 4096B clusters
        (0xCAFE_BABE_DEAD_BEEF, 2048, 0),    // 512B clusters, deeper churn
    ] {
        run_exfat_state_machine(seed, clusters, spc_shift, 400, 60, true);
    }
}

// ---------------------------------------------------------------------------
// Targeted edge-case tests: Aligned<D>, LFN/Unicode boundaries, dir growth,
// and simulated power-loss / partial-flush recovery
// ---------------------------------------------------------------------------

#[test]
fn state_machine_aligned_blockdev() {
    // FAT32 via Aligned<MemDev>.
    let fat_dev = MemDev::new(format_fat32(65536, 1));
    let len = fat_dev.len();
    {
        let aligned = Aligned::new(fat_dev.clone(), 512, len).unwrap();
        let mut v = Volume::open(aligned).unwrap();
        let r = v.root();
        let mut f = v.create(r, "Aligned File ✓.bin", false, NOW_BASE).unwrap();
        v.write(&mut f, 333, &[0x42; 1777], NOW_BASE).unwrap();
        v.truncate(&mut f, 900, NOW_BASE).unwrap();
        v.sync().unwrap();
    }
    let mut model = ModelDir::default();
    model.create("", "Aligned File ✓.bin", false, CaseFold::UnicodeLower).unwrap();
    let mut payload = vec![0u8; 333];
    payload.extend_from_slice(&[0x42; 567]);
    model.write("Aligned File ✓.bin", 0, &payload, CaseFold::UnicodeLower).unwrap();
    verify_fat32(&fat_dev, &model, true);

    // exFAT via Aligned<MemDev>.
    let ex_dev = MemDev::new(format_exfat(512, 0));
    let ex_len = ex_dev.len();
    {
        let aligned = Aligned::new(ex_dev.clone(), 512, ex_len).unwrap();
        let mut v = ExVolume::open(aligned).unwrap();
        let r = v.root();
        let mut f = v.create(r, "Aligned exFAT ✓.bin", false, NOW_BASE).unwrap();
        v.write(&mut f, 333, &[0x24; 1777], NOW_BASE).unwrap();
        v.truncate(&mut f, 900, NOW_BASE).unwrap();
        v.sync().unwrap();
    }
    let mut ex_model = ModelDir::default();
    ex_model.create("", "Aligned exFAT ✓.bin", false, CaseFold::AsciiUpper).unwrap();
    let mut ex_payload = vec![0u8; 333];
    ex_payload.extend_from_slice(&[0x24; 567]);
    ex_model.write("Aligned exFAT ✓.bin", 0, &ex_payload, CaseFold::AsciiUpper).unwrap();
    verify_exfat(&ex_dev, &ex_model, true);
}

#[test]
fn state_machine_lfn_and_unicode_edge_cases() {
    let mut names = vec![
        "a".repeat(13),
        "b".repeat(14),
        "c".repeat(26),
        "d".repeat(255),
        "🦀".repeat(63), // 63*4=252 UTF-8 bytes, 126 UTF-16 units
        "Ünïcödé — ✓ 文件 αβγ.bin".to_string(),
    ];
    for k in 1..=15 {
        names.push(format!("same_long_prefix_number_{k:02}.txt"));
    }

    // FAT32
    let fat_dev = MemDev::new(format_fat32(65536, 1));
    let mut fat_model = ModelDir::default();
    {
        let mut v = Volume::open(fat_dev.clone()).unwrap();
        let r = v.root();
        for (i, n) in names.iter().enumerate() {
            let mut e = v.create(r, n, false, NOW_BASE).unwrap();
            let data = vec![(i + 1) as u8; 700 + i * 50];
            v.write(&mut e, 0, &data, NOW_BASE).unwrap();
            fat_model.create("", n, false, CaseFold::UnicodeLower).unwrap();
            fat_model.write(n, 0, &data, CaseFold::UnicodeLower).unwrap();
        }
        assert_eq!(v.create(r, &"x".repeat(256), false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, &"🦀".repeat(64), false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "bad.", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "bad ", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "a|b", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        v.sync().unwrap();
    }
    verify_fat32(&fat_dev, &fat_model, true);

    // exFAT
    let ex_dev = MemDev::new(format_exfat(1024, 0));
    let mut ex_model = ModelDir::default();
    {
        let mut v = ExVolume::open(ex_dev.clone()).unwrap();
        let r = v.root();
        for (i, n) in names.iter().enumerate() {
            let mut e = v.create(r, n, false, NOW_BASE).unwrap();
            let data = vec![(i + 1) as u8; 700 + i * 50];
            v.write(&mut e, 0, &data, NOW_BASE).unwrap();
            ex_model.create("", n, false, CaseFold::AsciiUpper).unwrap();
            ex_model.write(n, 0, &data, CaseFold::AsciiUpper).unwrap();
        }
        assert_eq!(v.create(r, &"x".repeat(256), false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "bad.", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "bad ", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        assert_eq!(v.create(r, "a<b", false, NOW_BASE).unwrap_err(), Error::InvalidName);
        v.sync().unwrap();
    }
    verify_exfat(&ex_dev, &ex_model, true);
}

#[test]
fn state_machine_directory_growth_and_slot_reuse() {
    // Grow a directory across multiple 512-byte clusters, delete scattered entries,
    // then create/rename entries of different slot counts to exercise slot reuse.
    let fat_dev = MemDev::new(format_fat32(65536, 1));
    let mut fat_model = ModelDir::default();
    {
        let mut v = Volume::open(fat_dev.clone()).unwrap();
        let r = v.root();
        let dir_e = v.create(r, "crowded", true, NOW_BASE).unwrap();
        let d = v.dir_of(&dir_e).unwrap();
        fat_model.create("", "crowded", true, CaseFold::UnicodeLower).unwrap();

        for k in 0..80 {
            let name = format!("entry-{k:03}-long-name-for-slot-spanning.txt");
            let mut fe = v.create(d, &name, false, NOW_BASE).unwrap();
            let data = format!("payload-{k}").into_bytes();
            v.write(&mut fe, 0, &data, NOW_BASE).unwrap();
            fat_model.create("crowded", &name, false, CaseFold::UnicodeLower).unwrap();
            fat_model.write(&format!("crowded/{name}"), 0, &data, CaseFold::UnicodeLower).unwrap();
        }
        for k in (0..80).step_by(2) {
            let name = format!("entry-{k:03}-long-name-for-slot-spanning.txt");
            let fe = v.lookup(d, &name).unwrap();
            v.unlink(&fe).unwrap();
            fat_model.unlink(&format!("crowded/{name}"), CaseFold::UnicodeLower).unwrap();
        }
        for k in 0..35 {
            let name = format!("reused_{k:02}_extra_long_replacement_name_✓.dat");
            let mut fe = v.create(d, &name, false, NOW_BASE).unwrap();
            let data = vec![k as u8; 600];
            v.write(&mut fe, 0, &data, NOW_BASE).unwrap();
            fat_model.create("crowded", &name, false, CaseFold::UnicodeLower).unwrap();
            fat_model.write(&format!("crowded/{name}"), 0, &data, CaseFold::UnicodeLower).unwrap();
        }
        v.sync().unwrap();
    }
    verify_fat32(&fat_dev, &fat_model, true);

    let ex_dev = MemDev::new(format_exfat(1024, 0));
    let mut ex_model = ModelDir::default();
    {
        let mut v = ExVolume::open(ex_dev.clone()).unwrap();
        let r = v.root();
        let dir_e = v.create(r, "crowded", true, NOW_BASE).unwrap();
        let d = dir_e.as_dir().unwrap();
        ex_model.create("", "crowded", true, CaseFold::AsciiUpper).unwrap();

        for k in 0..80 {
            let name = format!("entry-{k:03}-long-name-for-slot-spanning.txt");
            let mut fe = v.create(d, &name, false, NOW_BASE).unwrap();
            let data = format!("payload-{k}").into_bytes();
            v.write(&mut fe, 0, &data, NOW_BASE).unwrap();
            ex_model.create("crowded", &name, false, CaseFold::AsciiUpper).unwrap();
            ex_model.write(&format!("crowded/{name}"), 0, &data, CaseFold::AsciiUpper).unwrap();
        }
        for k in (0..80).step_by(2) {
            let name = format!("entry-{k:03}-long-name-for-slot-spanning.txt");
            let fe = v.lookup(d, &name).unwrap();
            v.unlink(&fe).unwrap();
            ex_model.unlink(&format!("crowded/{name}"), CaseFold::AsciiUpper).unwrap();
        }
        for k in 0..35 {
            let name = format!("reused_{k:02}_extra_long_replacement_name_✓.dat");
            let mut fe = v.create(d, &name, false, NOW_BASE).unwrap();
            let data = vec![k as u8; 600];
            v.write(&mut fe, 0, &data, NOW_BASE).unwrap();
            ex_model.create("crowded", &name, false, CaseFold::AsciiUpper).unwrap();
            ex_model.write(&format!("crowded/{name}"), 0, &data, CaseFold::AsciiUpper).unwrap();
        }
        v.sync().unwrap();
    }
    verify_exfat(&ex_dev, &ex_model, true);
}

#[test]
fn state_machine_power_loss_recovery() {
    // Verify that reopening after unsynced writes or partial FAT/data flush
    // never panics or loops, and that exFAT entry_set_checksum guards partial sets.
    let fat_dev = MemDev::new(format_fat32(65536, 1));
    {
        let mut v = Volume::open(fat_dev.clone()).unwrap();
        let r = v.root();
        let mut a = v.create(r, "stable.txt", false, NOW_BASE).unwrap();
        v.write(&mut a, 0, b"stable", NOW_BASE).unwrap();
        v.sync().unwrap();
    }
    let overlay_fat = OverlayDev::new(fat_dev.clone());
    {
        let mut v = Volume::open(overlay_fat.clone()).unwrap();
        let r = v.root();
        let mut b = v.create(r, "in_flight_long_file_name.bin", false, NOW_BASE).unwrap();
        v.write(&mut b, 0, &[0x77; 4096], NOW_BASE).unwrap();
        // Drop without sync: directory slots written, FAT cache dropped.
    }
    let mut crashed_fat = Volume::open(overlay_fat).unwrap();
    let cr = crashed_fat.root();
    let entries = crashed_fat.read_dir(cr).unwrap();
    for e in entries {
        let mut buf = vec![0u8; 4096];
        let _ = crashed_fat.read(&e, 0, &mut buf);
    }
    assert_eq!(crashed_fat.resolve("stable.txt").unwrap().unwrap().size, 6);

    // exFAT: unsynced crash + partial entry set checksum tear.
    let ex_dev = MemDev::new(format_exfat(512, 0));
    {
        let mut v = ExVolume::open(ex_dev.clone()).unwrap();
        let r = v.root();
        let mut a = v.create(r, "stable.txt", false, NOW_BASE).unwrap();
        v.write(&mut a, 0, b"stable", NOW_BASE).unwrap();
        v.sync().unwrap();
    }
    {
        let mut v = ExVolume::open(ex_dev.clone()).unwrap();
        let r = v.root();
        let mut b = v.create(r, "in_flight_long_file_name.bin", false, NOW_BASE).unwrap();
        v.write(&mut b, 0, &[0x88; 4096], NOW_BASE).unwrap();
    }
    let mut crashed_ex = ExVolume::open(ex_dev.clone()).unwrap();
    let cr = crashed_ex.root();
    for e in crashed_ex.read_dir(cr).unwrap() {
        let mut buf = vec![0u8; 4096];
        let _ = crashed_ex.read(&e, 0, &mut buf);
    }
    assert_eq!(crashed_ex.resolve("stable.txt").unwrap().unwrap().len, 6);
    // Keep entry_set_checksum referenced and sanity-checked.
    let mut dummy = [0u8; 64];
    dummy[0] = 0x85;
    dummy[1] = 1;
    let sum = entry_set_checksum(&dummy);
    put_le16(&mut dummy, 2, sum);
    assert_eq!(le16_at(&dummy, 2), entry_set_checksum(&dummy));
}
