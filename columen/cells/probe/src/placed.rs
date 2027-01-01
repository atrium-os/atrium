//! Whoever has places on the disk with partitions in the boot test
//! (`columen_supervisor::trial::parted`): it finds its own partitions,
//! whichever of the driver and of whoever reads the table ended since, and
//! nothing else. In two more there are volumes, on which it changes files.

use crate::changes::Changes;
use columen_disk::client::{No, Sectors, Wide};
use columen_disk::{SECTOR, SECTOR_WORDS};
use columen_rt::arch::own::counter;
use columen_rt::cap::Kernel;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_supervisor::trial::parted::{PARTS, ROUNDS, SHARES, WRITTEN};
use columen_supervisor::trial::sector_word;

/// Its ways to the disk.
pub struct Placed<'a, G: Gate> {
    k: Kernel<'a, G>,
    /// Each to the partition of the same place in [`PARTS`].
    there: [Sectors; 2],
    /// To one that the disk doesn't have, and to a place of which nobody
    /// says anything.
    absent: Sectors,
    unsaid: Sectors,
    /// What it shares with the driver, for the first.
    shared: Mapped,
    /// The files on the two volumes, how many rounds there are done on each,
    /// and with which epoch of the driver the last ones were.
    volumes: [Changes<'a, G>; 2],
    done: [u64; 2],
    epoch: u64,
}

/// How many rounds more there are with each start of the driver.
const MORE: u64 = 3;

/// The words of a sector, or every bit of them the other way.
fn words(sector: u64, turned: bool) -> [u64; SECTOR_WORDS] {
    let mut n = 0u64;
    [(); SECTOR_WORDS].map(|()| {
        let word = sector_word(sector, n);
        n = n.saturating_add(1);
        if turned {
            !word
        } else {
            word
        }
    })
}

/// What went wrong: nought if somebody ended under way, or began again.
fn gone(no: No) -> u64 {
    if matches!(no, No::Call(_) | No::Waits) {
        0
    } else {
        30
    }
}

fn is(good: bool, n: u64) -> Result<(), u64> {
    good.then_some(()).ok_or(n)
}

impl<'a, G: Gate> Placed<'a, G> {
    /// By these ways, with this memory that is shared for the first.
    pub fn new(
        k: Kernel<'a, G>,
        ways: [Service; 4],
        shared: Mapped,
        volumes: [Changes<'a, G>; 2],
    ) -> Placed<'a, G> {
        let [one, two, absent, unsaid] = ways.map(Sectors);
        Placed {
            k,
            there: [one, two],
            absent,
            unsaid,
            shared,
            volumes,
            done: [0; 2],
            epoch: 0,
        }
    }

    /// How many rounds are done on the volume that has fewer.
    pub fn rounds(&self) -> u64 {
        let [one, two] = self.done;
        one.min(two)
    }

    /// Some rounds on each volume, if the driver has begun anew since the
    /// last. That there were some says who made the volumes.
    fn changes(&mut self, epoch: u64) -> Result<(), u64> {
        if self.epoch == epoch {
            return Ok(());
        }
        let all = self.volumes.iter_mut().zip(&mut self.done);
        for ((volume, rounds), n) in all.zip([100u64, 200]) {
            for _ in 0..MORE {
                let now = volume
                    .round()
                    .map_err(|is| if is == 0 { 0 } else { is.saturating_add(n) })?;
                is(now > ROUNDS && now > *rounds, n)?;
                *rounds = now;
            }
            // What nobody needs any more is free again.
            let mut left = 10_000u32;
            while volume.tidies()? {
                left = left.checked_sub(1).ok_or(n.saturating_add(99))?;
            }
        }
        self.epoch = epoch;
        Ok(())
    }

    /// Look at both, write a sector in each, and be refused the rest. The
    /// epoch; or nought if the driver was another one in between, or else
    /// what was not so.
    pub fn round(&mut self) -> Result<u64, u64> {
        let k = &self.k;
        let [one, _] = self.there;
        let epoch = one.size(k, counter()).map_err(gone)?.epoch;
        if epoch == 0 || epoch > 5 {
            return Err(31);
        }
        for (disk, (first, count)) in self.there.into_iter().zip(PARTS) {
            let size = disk.size(k, counter()).map_err(gone)?;
            is((size.sectors, size.read_only) == (count, false), 32)?;
            let read = |sector: u64| {
                let mut into = [0; SECTOR_WORDS];
                let done = disk.read(k, sector, &mut into, counter());
                done.map(|_| into).map_err(gone)
            };
            // Its first and its last, which lie beside somebody else's.
            let last = count.saturating_sub(1);
            for sector in [0, last] {
                let there = first.saturating_add(sector);
                is(read(sector)? == words(there, false), 33)?;
            }
            let mut two = [0; 2 * SECTOR_WORDS];
            for sector in [last, count, 0u64.wrapping_sub(first), u64::MAX] {
                let read = disk.read(k, sector, &mut two, counter());
                let write = disk.write(k, sector, &two, counter());
                for no in [read.err(), write.err()] {
                    let no = no.ok_or(34u64)?;
                    is(no == No::Refused, if gone(no) == 0 { 0 } else { 35 })?;
                }
            }
            let mine = WRITTEN.saturating_add(epoch);
            let new = words(first.saturating_add(mine), true);
            let wrote = disk.write(k, mine, &new, counter()).map_err(gone)?;
            let flushed = disk.flush(k, counter()).map_err(gone)?;
            is((wrote, flushed) == (epoch, epoch), 0)?;
            for before in 1..=epoch {
                let mine = WRITTEN.saturating_add(before);
                is(read(mine)? == words(first.saturating_add(mine), true), 36)?;
            }
        }
        self.wide()?;
        let absent = self.absent.size(k, counter()).err().ok_or(37u64)?;
        is(
            absent == No::Refused,
            if gone(absent) == 0 { 0 } else { 37 },
        )?;
        let unsaid = self.unsaid.size(k, counter()).err().ok_or(38u64)?;
        let no = if matches!(unsaid, No::Call(_)) { 0 } else { 38 };
        is(unsaid == No::Waits, no)?;
        self.changes(epoch)?;
        Ok(epoch)
    }

    /// The last sectors of the first one, by the memory that is shared,
    /// and by the way to the second one none.
    fn wide(&self) -> Result<(), u64> {
        const COUNT: u64 = 8;
        let k = &self.k;
        let ([one, _], [(first, count), _]) = (self.there, PARTS);
        let from = count.saturating_sub(COUNT);
        let (_, wide) = Wide::over(k, one, self.shared, counter()).map_err(gone)?;
        let read = wide.read(k, (from, COUNT), 0, counter());
        read.map_err(gone)?;
        let mut at = 0usize;
        for sector in (first.saturating_add(from)..).take(8) {
            for word in words(sector, false) {
                let [a, b, c, d, e, f, g, h] = word.to_le_bytes();
                for half in [[a, b, c, d], [e, f, g, h]] {
                    let half = u32::from_ne_bytes(half);
                    is(self.shared.read32(at) == Some(half), 39)?;
                    at = at.saturating_add(4);
                }
            }
        }
        // Over its end, and over that of the memory.
        let beyond = (1u64 << SHARES).saturating_sub(u64::try_from(SECTOR).unwrap_or(0));
        for (sectors, at) in [((from, COUNT + 1), 0), ((from, 2), beyond)] {
            let no = wide.read(k, sectors, at, counter()).err().ok_or(40u64)?;
            is(no == No::Refused, if gone(no) == 0 { 0 } else { 40 })?;
        }
        Ok(())
    }
}
