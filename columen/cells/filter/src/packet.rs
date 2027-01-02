//! What a packet says of itself, read from its first bytes: a fixed shape
//! and nothing that has to be followed
//! (docs/spec/columen-network-filter.md §4).

use crate::address::Address;

/// The bytes of a packet, or a frame, that are copied and judged.
pub const HEADS: usize = 128;

/// Why something does not pass. The first that is found is told.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Why {
    /// It is no packet, is shorter than it says, or is damaged.
    Broken,
    /// It has options, or a header between that and what it carries.
    Options,
    /// It is a part of one.
    Fragment,
    /// It carries nothing that a stack may send or get.
    Kind,
    /// It is the uplink's to send and to get.
    Uplinks,
    /// It is from where it can't be: for a lane, not its own.
    Source,
    /// It is from a port that is not the lane's.
    Port,
    /// It is to where nobody may send.
    Place,
    /// No rule allows it.
    NoRule,
    /// Nobody asked for it.
    Unasked,
    /// Nobody knows who is next on the way there.
    NoWay,
}

impl Why {
    /// All of them, in the order of their numbers.
    pub const ALL: [Why; 11] = [
        Why::Broken,
        Why::Options,
        Why::Fragment,
        Why::Kind,
        Why::Uplinks,
        Why::Source,
        Why::Port,
        Why::Place,
        Why::NoRule,
        Why::Unasked,
        Why::NoWay,
    ];

    /// Its number, by which it is counted and told.
    #[must_use]
    pub fn number(self) -> u8 {
        let mut all = (0u8..).zip(Why::ALL);
        all.find(|(_, why)| *why == self).map_or(0, |(n, _)| n)
    }
}

/// What can be allowed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
#[repr(u8)]
pub enum Kind {
    /// TCP.
    Tcp = 1,
    /// UDP.
    Udp = 2,
    /// The question whether somebody is there, and the answer. What it has
    /// as its number stands for its own port; the other is nought.
    Echo = 3,
}

/// Both ends of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ends {
    /// What it is.
    pub kind: Kind,
    /// Who sent it.
    pub from: Address,
    /// To whom.
    pub to: Address,
    /// From which port.
    pub from_port: u16,
    /// To which.
    pub to_port: u16,
}

/// What TCP says of the connection.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Turn {
    /// It is the first of all: one begins, and answers nothing.
    pub begins: bool,
    /// The sender has nothing more to say, or wants no more of it.
    pub ends: bool,
}

/// What a packet is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Packet {
    /// From one to another.
    Plain(Ends, Turn),
    /// The answer to an echo.
    Answer(Ends),
    /// Somebody on the way tells `to` what became of a packet that is
    /// quoted: those are that one's ends.
    Error {
        /// Who tells it.
        from: Address,
        /// Who is told.
        to: Address,
        /// Of which.
        of: Ends,
    },
}

const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMP: u8 = 1;
const ICMP_SIX: u8 = 58;
const FRAGMENT: u8 = 44;
/// The headers that may stand between, of which one is never taken: for
/// each hop, a route, what the other end is to do, and two for secrets.
const BETWEEN: [u8; 5] = [0, 43, 60, 51, 50];

/// So many bytes at this place.
pub(crate) fn bytes<const N: usize>(head: &[u8], at: usize) -> Result<[u8; N], Why> {
    let some = head.get(at..).and_then(|rest| rest.first_chunk::<N>());
    some.copied().ok_or(Why::Broken)
}

pub(crate) fn short(head: &[u8], at: usize) -> Result<u16, Why> {
    bytes(head, at).map(u16::from_be_bytes)
}

/// What the network layer says: the two addresses, what comes next, where,
/// and how many bytes that has.
struct Carries {
    from: Address,
    to: Address,
    next: u8,
    at: usize,
    bytes: usize,
}

/// The sum that a header of IPv4 has to come to.
pub(crate) fn sum(head: &[u8]) -> bool {
    let words = head.as_chunks::<2>().0.iter();
    let all: u32 = words.map(|w| u32::from(u16::from_be_bytes(*w))).sum();
    let once = (all & 0xffff).saturating_add(all >> 16);
    // Ten words can't carry more than once over the top again.
    (once & 0xffff).saturating_add(once >> 16) == 0xffff
}

/// Read the header of the network layer, of a packet that has `length`
/// bytes. Whether it is a quotation, of which the end is missing.
fn carries(head: &[u8], length: usize, quoted: bool) -> Result<Carries, Why> {
    let [first] = bytes::<1>(head, 0)?;
    let fits = |says: usize| says <= length || quoted;
    if first >> 4 == 4 {
        let all: [u8; 20] = bytes(head, 0)?;
        if first != 0x45 {
            return Err(if first & 15 < 5 {
                Why::Broken
            } else {
                Why::Options
            });
        }
        let says = usize::from(short(head, 2)?);
        // Who passes a packet on changes the sum with the hops, and some
        // quote it half changed.
        if says < 20 || !fits(says) || !quoted && !sum(&all) {
            return Err(Why::Broken);
        }
        // The highest bit means nothing and is nought; the next one says
        // not to make fragments of it.
        if short(head, 6)? & 0xbfff != 0 {
            return Err(Why::Fragment);
        }
        let [next] = bytes::<1>(head, 9)?;
        return Ok(Carries {
            from: Address::four(bytes(head, 12)?),
            to: Address::four(bytes(head, 16)?),
            next,
            at: 20,
            bytes: says.saturating_sub(20),
        });
    }
    if first >> 4 != 6 {
        return Err(Why::Broken);
    }
    let says = usize::from(short(head, 4)?);
    let (from, to) = (bytes(head, 8)?, bytes(head, 24)?);
    if !fits(says.saturating_add(40)) {
        return Err(Why::Broken);
    }
    let [next] = bytes::<1>(head, 6)?;
    let (from, to) = (Address::six(from), Address::six(to));
    // That is how IPv4 addresses are kept here.
    if from.is_four() {
        return Err(Why::Source);
    }
    if to.is_four() {
        return Err(Why::Place);
    }
    Ok(Carries {
        from,
        to,
        next,
        at: 40,
        bytes: says,
    })
}

/// Both ends of what TCP or UDP carries, or of an echo that asks.
fn ends(head: &[u8], it: &Carries, kind: Kind) -> Result<Ends, Why> {
    let (from, to) = match kind {
        Kind::Tcp | Kind::Udp => (short(head, it.at)?, short(head, it.at.saturating_add(2))?),
        Kind::Echo => (short(head, it.at.saturating_add(4))?, 0),
    };
    Ok(Ends {
        kind,
        from: it.from,
        to: it.to,
        from_port: from,
        to_port: to,
    })
}

/// The packet that an error quotes. Of it there are at least the eight bytes
/// after its header.
fn quoted(head: &[u8], at: usize, six: bool) -> Result<Ends, Why> {
    let head = head.get(at..).ok_or(Why::Broken)?;
    let it = carries(head, head.len(), true)?;
    let _: [u8; 8] = bytes(head, it.at)?;
    let [asks] = bytes::<1>(head, it.at)?;
    let kind = match (it.next, six, asks) {
        (TCP, ..) => Kind::Tcp,
        (UDP, ..) => Kind::Udp,
        (ICMP, false, 8) | (ICMP_SIX, true, 128) => Kind::Echo,
        _ => return Err(Why::Kind),
    };
    ends(head, &it, kind)
}

/// Read a packet of `length` bytes, of which `head` has the first ones: what
/// it is, and how many bytes it says it has, which are no more.
///
/// # Errors
/// Why it can't be one that passes, whoever sends it.
pub fn read(head: &[u8], length: usize) -> Result<(Packet, usize), Why> {
    if head.len() < length.min(HEADS) {
        return Err(Why::Broken);
    }
    let it = carries(head, length, false)?;
    let says = it.at.saturating_add(it.bytes);
    // What is behind its end is not of it.
    let head = head.get(..says).unwrap_or(head);
    Ok((packet(head, &it)?, says))
}

/// Read what it carries.
fn packet(head: &[u8], it: &Carries) -> Result<Packet, Why> {
    let six = !it.from.is_four();
    let at = |n: usize| it.at.saturating_add(n);
    match it.next {
        TCP => {
            let [offset, flags] = bytes(head, at(12))?;
            let header = usize::from(offset >> 4).saturating_mul(4);
            if header < 20 || header > it.bytes {
                return Err(Why::Broken);
            }
            let (fin, syn, reset, ack) = (1, 2, 4, 16);
            let turn = Turn {
                begins: flags & (syn | ack) == syn,
                ends: flags & (fin | reset) != 0,
            };
            Ok(Packet::Plain(ends(head, it, Kind::Tcp)?, turn))
        }
        UDP => {
            if it.bytes < 8 || usize::from(short(head, at(4))?) != it.bytes {
                return Err(Why::Broken);
            }
            let ends = ends(head, it, Kind::Udp)?;
            // Who gives out addresses looks at the port that is asked only.
            let asks = if six { [546, 547] } else { [67, 68] };
            if asks.contains(&ends.from_port) || asks.contains(&ends.to_port) {
                return Err(Why::Uplinks);
            }
            Ok(Packet::Plain(ends, Turn::default()))
        }
        ICMP | ICMP_SIX if (it.next == ICMP_SIX) == six => {
            if it.bytes < 8 {
                return Err(Why::Broken);
            }
            let [what, code] = bytes(head, it.at)?;
            match (six, what, code) {
                (false, 8, 0) | (true, 128, 0) => {
                    Ok(Packet::Plain(ends(head, it, Kind::Echo)?, Turn::default()))
                }
                // In an answer the number is that of who asked.
                (false, 0, 0) | (true, 129, 0) => {
                    let asked = ends(head, it, Kind::Echo)?;
                    let ends = Ends {
                        from_port: 0,
                        to_port: asked.from_port,
                        ..asked
                    };
                    Ok(Packet::Answer(ends))
                }
                // Nobody is there, it was under way for too long; and for
                // IPv6 that it was too long.
                (false, 3 | 11, _) | (true, 1..=3, _) => Ok(Packet::Error {
                    from: it.from,
                    to: it.to,
                    of: quoted(head, at(8), six)?,
                }),
                // Who is in which group, and who has which address.
                (true, 130..=137 | 143, _) => Err(Why::Uplinks),
                _ => Err(Why::Kind),
            }
        }
        FRAGMENT if six => Err(Why::Fragment),
        next if six && BETWEEN.contains(&next) => Err(Why::Options),
        _ => Err(Why::Kind),
    }
}
