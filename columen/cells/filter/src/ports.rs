//! Whose each port is. The lanes have one IPv4 address together, and each
//! has ports of its own (docs/spec/columen-network-filter.md §2).

use crate::MOST_LANES;
use columen_rt::secret::Secret;

/// The bits of a port within its block.
pub const BLOCK_BITS: u8 = 10;
/// How many blocks there are. The first has the ports below 1024, which are
/// nobody's unless they are given one by one.
pub const BLOCKS: usize = 64;
/// How many ports can be given one by one.
pub const MOST_SINGLE: usize = 16;

/// Nobody's.
const NOBODY: u8 = u8::MAX;

/// Whose each is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ports {
    blocks: [u8; BLOCKS],
    single: [Option<(u16, u8)>; MOST_SINGLE],
}

impl Ports {
    /// Nobody has any.
    pub const NONE: Ports = Ports {
        blocks: [NOBODY; BLOCKS],
        single: [None; MOST_SINGLE],
    };

    /// Draw which blocks each lane has: as many of the 63 as its part of
    /// the sum of `parts`. The same secret and the same `network` give the
    /// same ones again.
    #[must_use]
    pub fn drawn(
        secret: &Secret,
        network: [u64; 4],
        parts: [u8; MOST_LANES],
        single: [Option<(u16, u8)>; MOST_SINGLE],
    ) -> Ports {
        let mut ports = Ports {
            blocks: [NOBODY; BLOCKS],
            single,
        };
        let sum: usize = parts.iter().map(|p| usize::from(*p)).sum();
        let Some((_, blocks)) = ports.blocks.split_first_mut() else {
            return ports;
        };
        // In turn first: the block at n is of whoever has that part of all.
        // So each has as many as its part, or one more or less.
        let many = blocks.len();
        for (n, block) in blocks.iter_mut().enumerate() {
            let Some(at) = n.saturating_mul(sum).checked_div(many) else {
                break;
            };
            let mut before = 0usize;
            for (lane, part) in (0u8..).zip(&parts) {
                before = before.saturating_add(usize::from(*part));
                if at < before {
                    *block = lane;
                    break;
                }
            }
        }
        // And then each is exchanged with one that is drawn of those not
        // yet done.
        let [a, b, c, d] = network;
        for n in (1..many).rev() {
            let n_ = u64::try_from(n).unwrap_or(0);
            let drawn = secret.of(&[a, b, c, d, n_]);
            let other = drawn.checked_rem(n_.saturating_add(1)).unwrap_or(0);
            blocks.swap(n, usize::try_from(other).unwrap_or(0));
        }
        ports
    }

    /// Whose this one is.
    #[must_use]
    pub fn owner(&self, port: u16) -> Option<u8> {
        let mut single = self.single.iter().flatten();
        if let Some((_, lane)) = single.find(|(is, _)| *is == port) {
            return Some(*lane);
        }
        let lane = self.blocks.get(usize::from(port >> BLOCK_BITS)).copied();
        lane.filter(|lane| *lane != NOBODY)
    }

    /// A bit for each block that a lane has.
    #[must_use]
    pub fn blocks_of(&self, lane: u8) -> u64 {
        let bits = (0u32..).zip(&self.blocks);
        bits.filter(|(_, whose)| **whose == lane)
            .fold(0, |bits, (n, _)| bits | 1u64.checked_shl(n).unwrap_or(0))
    }

    /// Those that a lane was given one by one.
    pub fn single_of(&self, lane: u8) -> impl Iterator<Item = u16> + '_ {
        let single = self.single.iter().flatten();
        single.filter_map(move |(port, whose)| (*whose == lane).then_some(*port))
    }
}
