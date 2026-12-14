//! The allocation table: entry access through a bounded sector cache,
//! chains, free-space search. Writes go to every copy (or, on FAT32 with
//! mirroring off, the active one) when flushed.

use std::collections::BTreeMap;

use crate::bpb::{FatType, Geometry};
use crate::{BlockDev, Error, Result};

/// Cached FAT sectors before clean ones are dropped.
const CACHE_SECTORS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Free,
    Cluster(u32),
    End,
    Bad,
    /// Reserved values, or a cluster number outside the volume.
    Invalid,
}

#[derive(Debug, Default)]
pub struct Table {
    cache: BTreeMap<u64, (Vec<u8>, bool)>,
    /// Where the next free-cluster search starts.
    pub hint: u32,
    /// exFAT: entries are full 32-bit (end 0xFFFFFFFF, bad 0xFFFFFFF7) and
    /// the allocation bitmap, not the FAT, says what is free.
    pub exfat: bool,
}

pub(crate) fn classify_next(g: &Geometry, exfat: bool, n: u32, v: u32) -> Next {
    if !g.valid_cluster(n) {
        return Next::Invalid;
    }
    let (bad, eoc) = match g.fat_type {
        _ if exfat => (0xFFFF_FFF7, 0xFFFF_FFF8),
        FatType::Fat12 => (0xFF7, 0xFF8),
        FatType::Fat16 => (0xFFF7, 0xFFF8),
        FatType::Fat32 => (0x0FFF_FFF7, 0x0FFF_FFF8),
    };
    match v {
        0 => Next::Free,
        v if v >= eoc => Next::End,
        v if v == bad => Next::Bad,
        v if g.valid_cluster(v) => Next::Cluster(v),
        _ => Next::Invalid,
    }
}

pub(crate) fn raw_with<F: FnMut(u64) -> Result<u8>>(g: &Geometry, exfat: bool, n: u32, mut get: F) -> Result<u32> {
    let n64 = u64::from(n);
    Ok(match g.fat_type {
        FatType::Fat12 => {
            let o = n64 + n64 / 2;
            let v = u32::from(get(o)?) | u32::from(get(o + 1)?) << 8;
            if n & 1 == 1 { v >> 4 } else { v & 0xFFF }
        }
        FatType::Fat16 => u32::from(get(n64 * 2)?) | u32::from(get(n64 * 2 + 1)?) << 8,
        FatType::Fat32 => {
            let mask = if exfat { u32::MAX } else { 0x0FFF_FFFF };
            let mut v = 0u32;
            for k in 0..4 {
                v |= u32::from(get(n64 * 4 + k)?) << (8 * k);
            }
            v & mask
        }
    })
}

pub(crate) fn set_with<C, R, W>(g: &Geometry, exfat: bool, n: u32, to: Next, ctx: &mut C, mut get: R, mut put: W) -> Result<()>
where
    R: FnMut(&mut C, u64) -> Result<u8>,
    W: FnMut(&mut C, u64, u8) -> Result<()>,
{
    if !g.valid_cluster(n) {
        return Err(Error::Corrupt("set of an invalid cluster"));
    }
    let v = match (to, g.fat_type) {
        (Next::Free, _) => 0,
        (Next::End, _) if exfat => u32::MAX,
        (Next::End, FatType::Fat12) => 0xFFF,
        (Next::End, FatType::Fat16) => 0xFFFF,
        (Next::End, FatType::Fat32) => 0x0FFF_FFFF,
        (Next::Cluster(c), _) if g.valid_cluster(c) => c,
        _ => return Err(Error::Corrupt("bad FAT value")),
    };
    let n64 = u64::from(n);
    match g.fat_type {
        FatType::Fat12 => {
            let o = n64 + n64 / 2;
            let lo = u32::from(get(ctx, o)?);
            let hi = u32::from(get(ctx, o + 1)?);
            let old = lo | hi << 8;
            let new = if n & 1 == 1 { (old & 0x000F) | (v << 4) } else { (old & 0xF000) | v };
            put(ctx, o, new as u8)?;
            put(ctx, o + 1, (new >> 8) as u8)?;
        }
        FatType::Fat16 => {
            put(ctx, n64 * 2, v as u8)?;
            put(ctx, n64 * 2 + 1, (v >> 8) as u8)?;
        }
        FatType::Fat32 if exfat => {
            for (k, b) in v.to_le_bytes().into_iter().enumerate() {
                put(ctx, n64 * 4 + k as u64, b)?;
            }
        }
        FatType::Fat32 => {
            let top = get(ctx, n64 * 4 + 3)? & 0xF0;
            let b = v.to_le_bytes();
            for (k, &byte) in b.iter().enumerate().take(3) {
                put(ctx, n64 * 4 + k as u64, byte)?;
            }
            put(ctx, n64 * 4 + 3, top | (b[3] & 0x0F))?;
        }
    }
    Ok(())
}

pub(crate) fn chain_with<F: FnMut(u32) -> Result<Next>>(g: &Geometry, first: u32, mut next_fn: F) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    let mut c = first;
    loop {
        if !g.valid_cluster(c) {
            return Err(Error::Corrupt("chain leaves the volume"));
        }
        if out.len() as u64 > u64::from(g.clusters) {
            return Err(Error::Corrupt("chain loops"));
        }
        out.push(c);
        match next_fn(c)? {
            Next::End => return Ok(out),
            Next::Cluster(n) => c = n,
            Next::Free => return Err(Error::Corrupt("chain runs into a free cluster")),
            Next::Bad => return Err(Error::Corrupt("chain runs into a bad cluster")),
            Next::Invalid => return Err(Error::Corrupt("chain link out of range")),
        }
    }
}

impl Table {
    fn copy_offset(g: &Geometry) -> u64 {
        g.fat_offset + u64::from(g.active_fat.unwrap_or(0)) * g.fat_bytes
    }

    fn sector<'a, D: BlockDev>(&'a mut self, dev: &mut D, g: &Geometry, idx: u64) -> Result<&'a mut (Vec<u8>, bool)> {
        if !self.cache.contains_key(&idx) {
            if self.cache.len() >= CACHE_SECTORS {
                self.flush(dev, g)?;
                self.cache.clear();
            }
            let bps = u64::from(g.bytes_per_sector);
            let mut b = vec![0u8; g.bytes_per_sector as usize];
            dev.read_at(Self::copy_offset(g) + idx * bps, &mut b)?;
            self.cache.insert(idx, (b, false));
        }
        self.cache.get_mut(&idx).ok_or(Error::Corrupt("FAT cache"))
    }

    fn byte<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, off: u64) -> Result<u8> {
        if off >= g.fat_bytes {
            return Err(Error::Corrupt("FAT entry beyond the FAT"));
        }
        let bps = u64::from(g.bytes_per_sector);
        let (s, i) = (off / bps, (off % bps) as usize);
        Ok(self.sector(dev, g, s)?.0[i])
    }

    fn set_byte<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, off: u64, v: u8) -> Result<()> {
        if off >= g.fat_bytes {
            return Err(Error::Corrupt("FAT entry beyond the FAT"));
        }
        let bps = u64::from(g.bytes_per_sector);
        let (s, i) = (off / bps, (off % bps) as usize);
        let e = self.sector(dev, g, s)?;
        e.0[i] = v;
        e.1 = true;
        Ok(())
    }

    /// The raw entry for cluster `n` (any n the FAT has room for).
    pub fn raw<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, n: u32) -> Result<u32> {
        let n64 = u64::from(n);
        // FAT16 and FAT32 entries never straddle a sector: one lookup.
        let w: u64 = match g.fat_type {
            FatType::Fat16 => 2,
            FatType::Fat32 => 4,
            FatType::Fat12 => 0,
        };
        if w != 0 {
            let off = n64 * w;
            if off + w > g.fat_bytes {
                return Err(Error::Corrupt("FAT entry beyond the FAT"));
            }
            let bps = u64::from(g.bytes_per_sector);
            let i = (off % bps) as usize;
            let mask = if self.exfat { u32::MAX } else { 0x0FFF_FFFF };
            let b = &self.sector(dev, g, off / bps)?.0;
            return Ok(if w == 2 {
                u32::from(u16::from_le_bytes([b[i], b[i + 1]]))
            } else {
                u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) & mask
            });
        }
        let exfat = self.exfat;
        raw_with(g, exfat, n, |o| self.byte(dev, g, o))
    }

    pub fn next<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, n: u32) -> Result<Next> {
        if !g.valid_cluster(n) {
            return Ok(Next::Invalid);
        }
        let v = self.raw(dev, g, n)?;
        Ok(classify_next(g, self.exfat, n, v))
    }

    /// Set cluster `n`'s entry (`Next::Free`, `End` or `Cluster`).
    pub fn set<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, n: u32, to: Next) -> Result<()> {
        let exfat = self.exfat;
        let mut ctx = (self, dev);
        set_with(
            g,
            exfat,
            n,
            to,
            &mut ctx,
            |(t, d), o| t.byte(*d, g, o),
            |(t, d), o, v| t.set_byte(*d, g, o, v),
        )
    }

    /// The clusters of the chain starting at `first`, in order. A loop,
    /// a free or bad entry, or an out-of-range link is `Corrupt`.
    pub fn chain<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry, first: u32) -> Result<Vec<u32>> {
        chain_with(g, first, |c| self.next(dev, g, c))
    }

    /// One free cluster, marked end-of-chain.
    pub fn alloc<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry) -> Result<u32> {
        let start = if g.valid_cluster(self.hint) { self.hint } else { 2 };
        let mut c = start;
        for _ in 0..g.clusters {
            if self.next(dev, g, c)? == Next::Free {
                self.set(dev, g, c, Next::End)?;
                self.hint = if c + 1 < g.clusters + 2 { c + 1 } else { 2 };
                return Ok(c);
            }
            c = if c + 1 < g.clusters + 2 { c + 1 } else { 2 };
        }
        Err(Error::NoSpace)
    }

    pub fn count_free<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry) -> Result<u32> {
        let mut n = 0;
        for c in 2..g.clusters + 2 {
            if self.next(dev, g, c)? == Next::Free {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Write dirty sectors to every FAT copy in use.
    pub fn flush<D: BlockDev>(&mut self, dev: &mut D, g: &Geometry) -> Result<()> {
        let bps = u64::from(g.bytes_per_sector);
        let copies: Vec<u8> = match g.active_fat {
            Some(a) => vec![a],
            None => (0..g.num_fats).collect(),
        };
        for (idx, (b, dirty)) in self.cache.iter_mut() {
            if *dirty {
                for &k in &copies {
                    dev.write_at(g.fat_offset + u64::from(k) * g.fat_bytes + idx * bps, b)?;
                }
                *dirty = false;
            }
        }
        Ok(())
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn test_geometry(fat_type: FatType, clusters: u32, fat_bytes: u64) -> Geometry {
        Geometry {
            fat_type,
            bytes_per_sector: 512,
            cluster_size: 512,
            clusters,
            fat_offset: 0,
            fat_bytes,
            num_fats: 1,
            active_fat: Some(0),
            root_offset: 512,
            root_entries: if fat_type == FatType::Fat32 { 0 } else { 16 },
            root_cluster: if fat_type == FatType::Fat32 { 2 } else { 0 },
            data_offset: 1024,
            fsinfo_offset: None,
            volume_bytes: 1024 + u64::from(clusters) * 512,
            label: None,
        }
    }

    fn slice_get(buf: &[u8], fat_bytes: u64, off: u64) -> Result<u8> {
        if off >= fat_bytes || off as usize >= buf.len() {
            return Err(Error::Corrupt("FAT entry beyond the FAT"));
        }
        Ok(buf[off as usize])
    }

    fn slice_put(buf: &mut [u8], fat_bytes: u64, off: u64, v: u8) -> Result<()> {
        if off >= fat_bytes || off as usize >= buf.len() {
            return Err(Error::Corrupt("FAT entry beyond the FAT"));
        }
        buf[off as usize] = v;
        Ok(())
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_fat_raw_and_next_bounds() {
        let buf: [u8; 64] = kani::any();
        let fat_type = match kani::any::<u8>() % 3 {
            0 => FatType::Fat12,
            1 => FatType::Fat16,
            _ => FatType::Fat32,
        };
        let clusters: u32 = kani::any();
        kani::assume((1..=8).contains(&clusters));
        let fat_bytes: u64 = kani::any();
        kani::assume(fat_bytes <= buf.len() as u64);
        let g = test_geometry(fat_type, clusters, fat_bytes);
        let exfat = fat_type == FatType::Fat32 && kani::any();
        let n: u32 = kani::any();

        if let Ok(raw) = raw_with(&g, exfat, n, |o| slice_get(&buf, fat_bytes, o)) {
            let next = classify_next(&g, exfat, n, raw);
            if !g.valid_cluster(n) {
                assert_eq!(next, Next::Invalid);
            }
            if let Next::Cluster(c) = next {
                assert!(g.valid_cluster(c));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_fat_set_next_roundtrip() {
        let mut buf = [0u8; 64];
        let fat_type = match kani::any::<u8>() % 3 {
            0 => FatType::Fat12,
            1 => FatType::Fat16,
            _ => FatType::Fat32,
        };
        let g = test_geometry(fat_type, 8, buf.len() as u64);
        let exfat = fat_type == FatType::Fat32 && kani::any();

        let n: u32 = kani::any();
        let target_c: u32 = kani::any();
        let to = match kani::any::<u8>() % 5 {
            0 => Next::Free,
            1 => Next::End,
            2 => Next::Cluster(target_c),
            3 => Next::Bad,
            _ => Next::Invalid,
        };

        let mut ctx = (&mut buf[..], g.fat_bytes);
        let res = set_with(
            &g,
            exfat,
            n,
            to,
            &mut ctx,
            |(b, fb), o| slice_get(b, *fb, o),
            |(b, fb), o, v| slice_put(b, *fb, o, v),
        );
        if res.is_ok() {
            assert!(g.valid_cluster(n));
            if let Next::Cluster(c) = to {
                assert!(g.valid_cluster(c));
            }
            let raw = raw_with(&g, exfat, n, |o| slice_get(&buf, g.fat_bytes, o))
                .expect("valid set entry must read back");
            let got = classify_next(&g, exfat, n, raw);
            assert_eq!(got, to);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_fat_chain_terminates_and_bounded() {
        let buf: [u8; 32] = kani::any();
        let fat_type = match kani::any::<u8>() % 3 {
            0 => FatType::Fat12,
            1 => FatType::Fat16,
            _ => FatType::Fat32,
        };
        let g = test_geometry(fat_type, 3, buf.len() as u64);
        let exfat = fat_type == FatType::Fat32 && kani::any();
        let first: u32 = kani::any();

        let res = chain_with(&g, first, |c| {
            let raw = raw_with(&g, exfat, c, |o| slice_get(&buf, g.fat_bytes, o))?;
            Ok(classify_next(&g, exfat, c, raw))
        });
        if let Ok(chain) = res {
            assert!(!chain.is_empty());
            assert!(chain.len() <= g.clusters as usize);
            for c in chain {
                assert!(g.valid_cluster(c));
            }
        }
    }
}
