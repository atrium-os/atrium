//! Where everything is on a volume, by its first sector.

use crate::{byte, long, short, word};

/// The bytes of a sector. A volume that counts in larger ones is not one
/// for this.
pub const SECTOR: u64 = 512;
/// The most bytes of a cluster in FAT and in exFAT.
const MOST_CLUSTER: u64 = 256 << 10;
const MOST_EX_CLUSTER: u64 = 32 << 20;
/// The first cluster that there is.
pub const FIRST: u32 = 2;

/// Which of the formats it is, by how long an entry of the table is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    /// FAT with twelve bits.
    Twelve,
    /// With sixteen.
    Sixteen,
    /// With thirty-two, of which it uses twenty-eight.
    ThirtyTwo,
    /// exFAT.
    Ex,
}

/// Where the names of the first directory are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Root {
    /// At this byte of the volume, so many.
    Fixed(u64, u32),
    /// In the chain that begins with this cluster.
    Chain(u32),
}

/// The layout of a volume. Everything of it lies within the volume, and
/// that within the disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    /// The format.
    pub format: Format,
    /// The bytes of a cluster, a power of two.
    pub cluster: u64,
    /// How many clusters there are. The first is number [`FIRST`].
    pub clusters: u32,
    /// The byte at which the table begins that is in use.
    pub table: u64,
    /// How many tables are written, from that one on, and how far each is
    /// behind the one before. None if this volume isn't written here.
    pub copies: u64,
    /// See [`Self::copies`].
    pub apart: u64,
    /// The byte at which the clusters begin.
    pub data: u64,
    /// The first directory.
    pub root: Root,
    /// The number that whoever made the volume gave it.
    pub serial: u32,
}

impl Layout {
    /// Whether there is such a cluster.
    #[must_use]
    pub fn has(&self, cluster: u32) -> bool {
        cluster
            .checked_sub(FIRST)
            .is_some_and(|n| n < self.clusters)
    }

    /// The byte at which it begins, if there is such a one.
    #[must_use]
    pub fn at(&self, cluster: u32) -> Option<u64> {
        let n = u64::from(cluster.checked_sub(FIRST)?);
        let fits = n < u64::from(self.clusters);
        fits.then(|| self.data.checked_add(n.checked_mul(self.cluster)?))?
    }

    /// The layout of a FAT volume that begins with this sector, on a disk
    /// of so many bytes.
    ///
    /// # Errors
    /// Why it is none.
    pub fn of_fat(block: &[u8; 512], disk: u64) -> Result<Layout, &'static str> {
        if short(block, 510) != 0xaa55 || !matches!(byte(block, 0), 0xeb | 0xe9) {
            return Err("this is no FAT volume");
        }
        if short(block, 11) != 512 {
            return Err("a FAT volume with sectors of another size");
        }
        let odd = "a FAT volume whose layout can't be";
        let each = u64::from(byte(block, 13));
        let reserved = u64::from(short(block, 14));
        let tables = u64::from(byte(block, 16));
        let names = u32::from(short(block, 17));
        let long = |short: u16, long: u32| match short {
            0 => u64::from(long),
            short => u64::from(short),
        };
        let total = long(short(block, 19), word(block, 32));
        let table = long(short(block, 22), word(block, 36));
        let cluster = each.checked_mul(SECTOR).ok_or(odd)?;
        let good = each.is_power_of_two()
            && cluster <= MOST_CLUSTER
            && reserved != 0
            && (1..=4).contains(&tables)
            && table != 0;
        // None of these is more than a few times 2^32.
        let sum = |parts: [u64; 2]| parts[0].checked_add(parts[1]).ok_or(odd);
        let root = u64::from(names).checked_mul(32).ok_or(odd)?;
        let root = root.div_ceil(SECTOR);
        let all_tables = tables.checked_mul(table).ok_or(odd)?;
        let names_at = sum([reserved, all_tables])?;
        let data = sum([names_at, root])?;
        let count = total.checked_sub(data).ok_or(odd)?;
        let count = count.checked_div(each).ok_or(odd)?;
        let bytes = |sectors: u64| sectors.checked_mul(SECTOR).ok_or(odd);
        if !good || count == 0 || bytes(total)? > disk {
            return Err(odd);
        }
        // By the count and nothing else, whatever the sector says in words.
        let (format, bits) = match count {
            ..4085 => (Format::Twelve, 12),
            4085..65_525 => (Format::Sixteen, 16),
            65_525..=0x0fff_fff5 => (Format::ThirtyTwo, 32),
            _ => return Err(odd),
        };
        // Some makers leave the table shorter than there are clusters: those
        // behind it are never used.
        let entries = bytes(table)?.checked_mul(8).ok_or(odd)?;
        let entries = entries.checked_div(bits).ok_or(odd)?;
        let count = count.min(entries.saturating_sub(2));
        let clusters = u32::try_from(count).map_err(|_| odd)?;
        let mut layout = Layout {
            format,
            cluster,
            clusters,
            table: bytes(reserved)?,
            copies: tables,
            apart: bytes(table)?,
            data: bytes(data)?,
            root: Root::Fixed(bytes(names_at)?, names),
            serial: word(block, 39),
        };
        if format == Format::ThirtyTwo {
            let first = word(block, 44) & 0x0fff_ffff;
            let old = (names, short(block, 22), short(block, 42)) != (0, 0, 0);
            if old || !layout.has(first) {
                return Err(odd);
            }
            // Which table is in use, if only one is.
            let flags = short(block, 40);
            if flags & 0x80 != 0 {
                layout.copies = 0;
                let which = u64::from(flags & 15);
                if which >= tables {
                    return Err(odd);
                }
                let before = which.checked_mul(table).ok_or(odd)?;
                layout.table = bytes(sum([reserved, before])?)?;
            }
            layout.root = Root::Chain(first);
            layout.serial = word(block, 67);
        }
        let fine = layout.clusters != 0 && layout.root != Root::Fixed(bytes(names_at)?, 0);
        fine.then_some(layout).ok_or(odd)
    }

    /// Whether this is the first sector of an exFAT volume, by its name.
    #[must_use]
    pub fn is_ex(block: &[u8; 512]) -> bool {
        block.get(3..11) == Some(b"EXFAT   ")
    }

    /// The layout of an exFAT volume that begins with this sector, whose
    /// sum has been found to be right.
    ///
    /// # Errors
    /// Why it is none.
    pub fn of_ex(block: &[u8; 512], disk: u64) -> Result<Layout, &'static str> {
        let odd = "an exFAT volume whose layout can't be";
        let nought = block.get(11..64).is_some_and(|b| b.iter().all(|b| *b == 0));
        if !Layout::is_ex(block) || short(block, 510) != 0xaa55 || !nought {
            return Err("this is no exFAT volume");
        }
        if byte(block, 108) != 9 {
            return Err("an exFAT volume with sectors of another size");
        }
        let each = 1u64.checked_shl(byte(block, 109).into()).ok_or(odd)?;
        let cluster = each.checked_mul(SECTOR).ok_or(odd)?;
        let total = long(block, 72);
        let (table, length) = (word(block, 80), word(block, 84));
        let (data, clusters) = (word(block, 88), word(block, 92));
        let [table, length, data] = [table, length, data].map(u64::from);
        let tables = u64::from(byte(block, 110));
        let root = word(block, 96);
        let bytes = |sectors: u64| sectors.checked_mul(SECTOR).ok_or(odd);
        let needs = u64::from(clusters).checked_add(2).ok_or(odd)?;
        let needs = needs.checked_mul(4).ok_or(odd)?;
        let all_tables = length.checked_mul(tables).ok_or(odd)?;
        let end = table.checked_add(all_tables).ok_or(odd)?;
        let size = u64::from(clusters).checked_mul(each).ok_or(odd)?;
        let last = data.checked_add(size).ok_or(odd)?;
        // The second table is in use if this says so.
        let second = short(block, 106) & 1 != 0;
        let fine = cluster <= MOST_EX_CLUSTER
            && short(block, 104) >> 8 == 1
            && (1..=2).contains(&tables)
            && (tables == 2 || !second)
            && table >= 24
            && (1..=0xffff_fff5).contains(&clusters)
            && bytes(length)? >= needs
            && end <= data
            && last <= total
            && bytes(total)? <= disk;
        let layout = Layout {
            format: Format::Ex,
            cluster,
            clusters,
            table: bytes(if second {
                table.checked_add(length).ok_or(odd)?
            } else {
                table
            })?,
            copies: if tables == 1 { 1 } else { 0 },
            apart: 0,
            data: bytes(data)?,
            root: Root::Chain(root),
            serial: word(block, 100),
        };
        (fine && layout.has(root)).then_some(layout).ok_or(odd)
    }
}
