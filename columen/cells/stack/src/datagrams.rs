//! From what an app has in its slot to a packet, and back
//! (docs/spec/columen-stack.md §3, §4). Only headers are read here. The
//! bytes that they carry are never looked at but for their sum.

use columen_filter::address::Address;
use columen_filter::packet::{read, Kind, Packet};

/// The bytes of IPv4's header, and of those of UDP and of an echo.
const IP: usize = 20;
/// See [`IP`].
const NEXT: usize = 8;
/// What stands before the bytes in a packet.
pub const HEADERS: usize = IP + NEXT;
/// The longest datagram of a packet of 1500 bytes, which is the longest.
pub const LONGEST: usize = 1472;
/// What stands before them in an app's slot: see [`Head`].
pub const HEAD: usize = 32;

const UDP: u8 = 17;
const ICMP: u8 = 1;
/// How many others may pass it on.
const HOPS: u8 = 64;
/// Every network takes packets of that length, in practice. Who says less
/// makes a mistake, or wants us slow.
const SHORTEST: u16 = 1280;

/// What stands in an app's slot before the bytes: by the app if it is to be
/// sent, and by the stack if it came.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Head {
    /// The socket's number.
    pub socket: u64,
    /// The other end.
    pub other: Address,
    /// Its port, or which of its echoes it is.
    pub port: u16,
    /// Of what came: how many for this socket were lost before it.
    pub lost: u32,
}

impl Head {
    /// Its bytes.
    #[must_use]
    pub fn bytes(&self) -> [u8; HEAD] {
        let Address(other) = self.other;
        let all = self.socket.to_le_bytes().into_iter();
        let all = all
            .chain(other.to_be_bytes())
            .chain(self.port.to_le_bytes());
        let all = all.chain([0; 2]).chain(self.lost.to_le_bytes());
        let mut bytes = [0; HEAD];
        for (to, from) in bytes.iter_mut().zip(all) {
            *to = from;
        }
        bytes
    }

    /// What they say.
    #[must_use]
    pub fn of(bytes: &[u8; HEAD]) -> Option<Head> {
        let (socket, rest) = bytes.split_first_chunk::<8>()?;
        let (other, rest) = rest.split_first_chunk::<16>()?;
        let (port, rest) = rest.split_first_chunk::<2>()?;
        let (zero, rest) = rest.split_first_chunk::<2>()?;
        (*zero == [0; 2]).then_some(Head {
            socket: u64::from_le_bytes(*socket),
            other: Address(u128::from_be_bytes(*other)),
            port: u16::from_le_bytes(*port),
            lost: u32::from_le_bytes(*rest.first_chunk()?),
        })
    }
}

/// The sum by which the internet's protocols are checked, over pieces that
/// have an even number of bytes, but for the last one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sum(u64);

impl Sum {
    /// Of nothing.
    pub const NONE: Sum = Sum(0);

    /// With these after what there was.
    #[must_use]
    pub fn with(self, bytes: &[u8]) -> Sum {
        let (words, rest) = bytes.as_chunks::<2>();
        let words = words
            .iter()
            .map(|word| u64::from(u16::from_be_bytes(*word)));
        // No packet has so many that this could be too much.
        let all = words.fold(self.0, u64::saturating_add);
        let last = rest.first().map_or(0, |byte| u64::from(*byte) << 8);
        Sum(all.saturating_add(last))
    }

    /// With what another piece comes to.
    #[must_use]
    pub const fn and(self, Sum(other): Sum) -> Sum {
        Sum(self.0.saturating_add(other))
    }

    /// As it stands in a header: the one that makes the whole come to
    /// nothing.
    #[must_use]
    pub fn ends(self) -> u16 {
        let mut all = self.0;
        while let Ok(rest @ 1..) = u32::try_from(all >> 16) {
            all = (all & 0xffff).saturating_add(rest.into());
        }
        !u16::try_from(all).unwrap_or(0)
    }
}

/// Who a packet is from, and to whom.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Way {
    /// UDP, or an echo.
    pub kind: Kind,
    /// Our address.
    pub ours: [u8; 4],
    /// Our port, or the echo's number.
    pub port: u16,
    /// The other one.
    pub other: [u8; 4],
    /// Its port, or which echo it is.
    pub at: u16,
}

/// The header that UDP is summed with, in the way from `from`.
fn with_ends(from: [u8; 4], to: [u8; 4], long: u16) -> Sum {
    let sum = Sum::NONE.with(&from).with(&to);
    sum.with(&[0, UDP]).with(&long.to_be_bytes())
}

/// The headers of a packet to there that carries `long` bytes of this sum.
/// Nothing if it can't be one.
#[must_use]
pub fn write(way: &Way, long: usize, sum: Sum) -> Option<[u8; HEADERS]> {
    let next = u16::try_from(long.checked_add(NEXT)?).ok()?;
    let all = next.checked_add(u16::try_from(IP).ok()?)?;
    let [a, b] = all.to_be_bytes();
    let protocol = match way.kind {
        Kind::Udp => UDP,
        Kind::Echo => ICMP,
        Kind::Tcp => return None,
    };
    // In one piece, so it needs no number.
    let first = [0x45, 0, a, b, 0, 0, 0x40, 0, HOPS, protocol];
    let ends = Sum::NONE.with(&first).with(&way.ours).with(&way.other);
    let first = first.into_iter().chain(ends.ends().to_be_bytes());
    let first = first.chain(way.ours).chain(way.other);

    let (ours, at) = (way.port.to_be_bytes(), way.at.to_be_bytes());
    let long = next.to_be_bytes();
    let carried = |start: [[u8; 2]; 3]| start.iter().fold(sum, |sum, two| sum.with(two));
    let second: [[u8; 2]; 4] = match way.kind {
        Kind::Udp => {
            let ends = with_ends(way.ours, way.other, next);
            let sum = match carried([ours, at, long]).and(ends).ends() {
                // Nought says that there is none.
                0 => u16::MAX,
                sum => sum,
            };
            [ours, at, long, sum.to_be_bytes()]
        }
        _ => {
            let asks = [8, 0];
            let sum = carried([asks, ours, at]).ends();
            [asks, sum.to_be_bytes(), ours, at]
        }
    };
    let mut bytes = [0; HEADERS];
    for (to, from) in bytes
        .iter_mut()
        .zip(first.chain(second.into_iter().flatten()))
    {
        *to = from;
    }
    Some(bytes)
}

/// What came.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Came {
    /// So many bytes for a port of ours, which begin after [`HEADERS`].
    /// Whether that is so is known when they are summed with this.
    Bytes(Way, usize, Option<Sum>),
    /// It was not reached, as somebody says.
    Unreachable(Way),
    /// A packet was too long for the way there. So long may they be.
    TooLong(Way, u16),
}

/// Read what came: `head` has the first bytes of a packet of `length`, for
/// this address of ours. Nothing if it is none that anybody waits for.
#[must_use]
pub fn came(head: &[u8], length: usize, ours: [u8; 4]) -> Option<Came> {
    let (packet, says) = read(head, length).ok()?;
    let second = head.get(IP..HEADERS)?;
    let way = |kind, port, other: Address, at| {
        Some(Way {
            kind,
            ours,
            port,
            other: other.as_four()?,
            at,
        })
    };
    let to_us = |address: Address| address == Address::four(ours);
    match packet {
        Packet::Plain(ends, _) if ends.kind == Kind::Udp && to_us(ends.to) => {
            let way = way(Kind::Udp, ends.to_port, ends.from, ends.from_port)?;
            let long = says.checked_sub(HEADERS)?;
            let next = u16::try_from(says.checked_sub(IP)?).ok()?;
            // Who sent it may leave the sum out.
            let none = second.get(6..8) == Some(&[0, 0]);
            let sum = with_ends(way.other, ours, next).with(second);
            Some(Came::Bytes(way, long, (!none).then_some(sum)))
        }
        Packet::Answer(ends) if to_us(ends.to) => {
            let at = u16::from_be_bytes(*second.get(6..)?.first_chunk()?);
            let way = way(Kind::Echo, ends.to_port, ends.from, at)?;
            let long = says.checked_sub(HEADERS)?;
            Some(Came::Bytes(way, long, Some(Sum::NONE.with(second))))
        }
        Packet::Error { to, of, .. } if to_us(to) && to_us(of.from) => {
            // Which echo it was isn't in what was read, and no app needs it.
            let way = way(of.kind, of.from_port, of.to, of.to_port)?;
            let narrow = second.first_chunk() == Some(&[3, 4]);
            if !narrow {
                return Some(Came::Unreachable(way));
            }
            let says = u16::from_be_bytes(*second.get(6..)?.first_chunk()?);
            Some(Came::TooLong(way, says.max(SHORTEST)))
        }
        _ => None,
    }
}
