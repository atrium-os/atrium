//! How a network gives an address (RFC 2131 and 2132), as a client sees it.
//! What is believed of an answer, and what not, is §4 of the note.

use crate::{are_near, ends, is_cards, is_hosts, put, some, Four, Hardware};
use crate::{ALL, ALL_CARDS, NOBODY};

/// The longest frame that this writes.
pub const MOST: usize = 342;
/// Where the message begins: behind the headers of Ethernet, IPv4 and UDP.
const INSIDE: usize = 42;
/// And its options, in that.
const OPTIONS: usize = 240;
/// Some servers throw away what is shorter.
const LEAST: usize = 300;
const _: () = assert!(MOST == INSIDE + LEAST);

const IP: [u8; 2] = [0x08, 0x00];
const UDP: u8 = 17;
const SERVER: [u8; 2] = 67u16.to_be_bytes();
const CLIENT: [u8; 2] = 68u16.to_be_bytes();
/// What every message with options has before them.
const MAGIC: [u8; 4] = [99, 130, 83, 99];
/// The longest packet that we take, which also a server is told.
const LONGEST: u16 = 1500;
/// Every network with IPv6 in it takes that much.
const SHORTEST: u16 = 1280;

/// An address is ours for no less and no more than that, in seconds.
pub const LASTS: core::ops::RangeInclusive<u32> = 60..=604_800;

mod option {
    pub const MASK: u8 = 1;
    pub const ROUTER: u8 = 3;
    pub const NAMES: u8 = 6;
    pub const LONGEST: u8 = 26;
    pub const ASKED: u8 = 50;
    pub const LASTS: u8 = 51;
    pub const KIND: u8 = 53;
    pub const SERVER: u8 = 54;
    pub const WANTS: u8 = 55;
    pub const ROOM: u8 = 57;
    pub const RENEW: u8 = 58;
    pub const REBIND: u8 = 59;
    pub const WHO: u8 = 61;
}

/// Those that are believed, which a server is asked for. Each client that
/// says this little says it alike.
const WANTS: [u8; 8] = [
    option::MASK,
    option::ROUTER,
    option::NAMES,
    option::LONGEST,
    option::LASTS,
    option::SERVER,
    option::RENEW,
    option::REBIND,
];

/// What a client says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Says {
    /// Is there a server?
    Discover,
    /// This one's offer is taken.
    Takes {
        /// Whose it is.
        server: Four,
        /// What it offered.
        address: Four,
    },
    /// It had this address, and would have it again.
    Again(Four),
    /// It has this address, and wants it for longer: of the server that it is
    /// from, by this card, or of any.
    Longer(Four, Option<(Four, Hardware)>),
    /// Somebody has the address that this server gave.
    Declines {
        /// Whose it is.
        server: Four,
        /// What it gave.
        address: Four,
    },
}

/// What a server gives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Grant {
    /// Who gives it, by its own word.
    pub server: Four,
    /// Our address.
    pub address: Four,
    /// How many bits of it are the network's.
    pub bits: u8,
    /// Who passes on what is for elsewhere.
    pub router: Option<Four>,
    /// Who knows names, the first first.
    pub names: [Option<Four>; 3],
    /// The longest packet here.
    pub longest: u16,
    /// How many seconds it is ours.
    pub lasts: u32,
    /// After how many its server is asked for more, and after how many any.
    pub asks: (u32, u32),
}

impl Grant {
    /// What is left of one that another instance had: nobody knows any more
    /// who gave it. Nothing if it can't be one.
    #[must_use]
    pub fn had(address: Four, bits: u8, router: Option<Four>, lasts: u32) -> Option<Grant> {
        let near = router.is_none_or(|router| are_near(address, router, bits));
        let good = near && (8..=30).contains(&bits) && are_near(address, address, bits);
        (good && lasts != 0).then_some(Grant {
            server: NOBODY,
            address,
            bits,
            router,
            names: [None; 3],
            longest: LONGEST,
            lasts,
            asks: (lasts / 2, lasts.saturating_sub(lasts / 8)),
        })
    }
}

/// What a server says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Heard {
    /// We could have that.
    Offers(Grant),
    /// It is ours.
    Grants(Grant),
    /// It is not, says this server.
    Refuses(Four),
}

/// What came from a server, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// What it says.
    pub says: Heard,
    /// The card that it came from.
    pub card: Hardware,
    /// It came to this card, and not to all.
    pub is_direct: bool,
}

/// The sum that the internet's protocols are checked by: it is 0xffff if
/// the bytes have their own in them.
fn sum(before: u32, bytes: &[u8]) -> u32 {
    let mut all = before;
    for two in bytes.chunks(2) {
        let word = match two {
            [a, b] => u16::from_be_bytes([*a, *b]),
            [a] => u16::from_be_bytes([*a, 0]),
            _ => 0,
        };
        all = all.saturating_add(word.into());
    }
    while all > 0xffff {
        all = (all & 0xffff).saturating_add(all >> 16);
    }
    all
}

fn check(all: u32) -> [u8; 2] {
    u16::try_from(all ^ 0xffff).unwrap_or(0).to_be_bytes()
}

/// The addresses, the protocol and the length, which the sum of UDP is over
/// as well.
fn around(from: Four, to: Four, length: u16) -> u32 {
    sum(sum(sum(u32::from(UDP), &from), &to), &length.to_be_bytes())
}

/// Options, one after the other.
struct Writes<'a> {
    room: &'a mut [u8],
    at: usize,
}

impl Writes<'_> {
    fn option(&mut self, kind: u8, bytes: &[u8]) -> Option<()> {
        let length = u8::try_from(bytes.len()).ok()?;
        put(self.room, self.at, &[kind, length])?;
        self.at = self.at.checked_add(2)?;
        put(self.room, self.at, bytes)?;
        self.at = self.at.checked_add(bytes.len())?;
        Some(())
    }
}

/// The frame in which the card `us` says it, in the transaction of this
/// number, so many seconds after it began. Nothing if it has no room, which
/// can't be.
#[must_use]
pub fn write(says: Says, us: Hardware, number: u32, seconds: u16) -> Option<[u8; MOST]> {
    let mut frame = [0; MOST];
    let (ours, server) = match says {
        Says::Longer(ours, server) => (ours, server),
        _ => (NOBODY, None),
    };
    let (to, card) = server.unwrap_or((ALL, ALL_CARDS));

    let (heads, inside) = frame.split_at_mut_checked(INSIDE)?;
    // A question, by Ethernet, with six bytes of address, and nobody passed
    // it on.
    put(inside, 0, &[1, 1, 6, 0])?;
    put(inside, 4, &number.to_be_bytes())?;
    put(inside, 8, &seconds.to_be_bytes())?;
    put(inside, 12, &ours)?;
    put(inside, 28, &us)?;
    put(inside, OPTIONS.checked_sub(4)?, &MAGIC)?;
    let mut writes = Writes {
        room: inside,
        at: OPTIONS,
    };
    let kind = match says {
        Says::Discover => 1,
        Says::Takes { .. } | Says::Again(_) | Says::Longer(..) => 3,
        Says::Declines { .. } => 4,
    };
    writes.option(option::KIND, &[kind])?;
    let [a, b, c, d, e, f] = us;
    writes.option(option::WHO, &[1, a, b, c, d, e, f])?;
    match says {
        Says::Takes { server, address } | Says::Declines { server, address } => {
            writes.option(option::ASKED, &address)?;
            writes.option(option::SERVER, &server)?;
        }
        Says::Again(address) => writes.option(option::ASKED, &address)?,
        Says::Discover | Says::Longer(..) => {}
    }
    if kind != 4 {
        writes.option(option::WANTS, &WANTS)?;
        writes.option(option::ROOM, &LONGEST.to_be_bytes())?;
    }
    let at = writes.at;
    put(inside, at, &[0xff])?;

    let length = u16::try_from(inside.len()).ok()?.checked_add(8)?;
    let all = sum(around(ours, to, length), inside);
    let (ethernet, rest) = heads.split_at_mut_checked(14)?;
    let (ip, udp) = rest.split_at_mut_checked(20)?;
    put(ethernet, 0, &card)?;
    put(ethernet, 6, &us)?;
    put(ethernet, 12, &IP)?;
    put(udp, 0, &CLIENT)?;
    put(udp, 2, &SERVER)?;
    put(udp, 4, &length.to_be_bytes())?;
    let checked = check(sum(all, udp));
    // Nought would say that there is none.
    let checked = if checked == [0; 2] {
        [0xff; 2]
    } else {
        checked
    };
    put(udp, 6, &checked)?;
    put(ip, 0, &[0x45, 0])?;
    put(ip, 2, &length.checked_add(20)?.to_be_bytes())?;
    put(ip, 8, &[64, UDP])?;
    put(ip, 12, &ours)?;
    put(ip, 16, &to)?;
    let checked = check(sum(0, ip));
    put(ip, 10, &checked)?;
    Some(frame)
}

/// What is in the frame for a client's port, if it is a whole packet of UDP
/// for this card from a server's port.
fn inside(frame: &[u8], us: Hardware) -> Option<&[u8]> {
    let to: Hardware = some(frame, 0)?;
    let from: Hardware = some(frame, 6)?;
    if to != us && to != ALL_CARDS || from == us || !is_cards(from) {
        return None;
    }
    let packet = frame.get(14..).filter(|_| some(frame, 12) == Some(IP))?;
    let (ip, _) = packet.split_at_checked(20)?;
    let whole = usize::from(u16::from_be_bytes(some(ip, 2)?));
    let udp = packet.get(20..whole)?;
    // No options, and no part of a larger one.
    let [a, b] = some(ip, 6)?;
    let plain =
        some(ip, 0) == Some([0x45]) && (a & 0x3f, b) == (0, 0) && some(ip, 9) == Some([UDP]);
    let length: [u8; 2] = some(udp, 4)?;
    let long = usize::from(u16::from_be_bytes(length)) == udp.len();
    let ports = (some(udp, 0), some(udp, 2)) == (Some(SERVER), Some(CLIENT));
    if !plain || sum(0, ip) != 0xffff || !long || !ports {
        return None;
    }
    let all = around(some(ip, 12)?, some(ip, 16)?, u16::from_be_bytes(length));
    let unchecked = some(udp, 6) == Some([0; 2]);
    (unchecked || sum(all, udp) == 0xffff).then_some(udp.get(8..)?)
}

/// The options that are believed, each as it is there.
#[derive(Default)]
struct Options<'a> {
    kind: Option<&'a [u8]>,
    mask: Option<&'a [u8]>,
    router: Option<&'a [u8]>,
    names: Option<&'a [u8]>,
    longest: Option<&'a [u8]>,
    lasts: Option<&'a [u8]>,
    renew: Option<&'a [u8]>,
    rebind: Option<&'a [u8]>,
    server: Option<&'a [u8]>,
}

/// Nothing if one is there twice, goes beyond the end, or if there is none.
fn options(mut rest: &[u8]) -> Option<Options<'_>> {
    let mut all = Options::default();
    // Each turn takes a byte at least.
    loop {
        match rest {
            [0, more @ ..] => rest = more,
            [0xff, ..] => return Some(all),
            [kind, length, more @ ..] => {
                let (bytes, more) = more.split_at_checked(usize::from(*length))?;
                rest = more;
                let to = match *kind {
                    option::KIND => &mut all.kind,
                    option::MASK => &mut all.mask,
                    option::ROUTER => &mut all.router,
                    option::NAMES => &mut all.names,
                    option::LONGEST => &mut all.longest,
                    option::LASTS => &mut all.lasts,
                    option::RENEW => &mut all.renew,
                    option::REBIND => &mut all.rebind,
                    option::SERVER => &mut all.server,
                    _ => continue,
                };
                if to.replace(bytes).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

/// A number of four bytes, and nothing else.
fn word(bytes: Option<&[u8]>) -> Option<u32> {
    Some(u32::from_be_bytes(bytes?.try_into().ok()?))
}

/// What a server says to this card in the transaction of this number.
/// Nothing if anything in it is not as it should be: also an address that
/// nobody can have, or a router that can't be reached with it.
#[must_use]
pub fn read(frame: &[u8], us: Hardware, number: u32) -> Option<Answer> {
    let all = inside(frame, us)?;
    let ours = some(all, 0) == Some([2, 1, 6])
        && some(all, 4) == Some(number.to_be_bytes())
        && some(all, 28) == Some(us)
        && some(all, OPTIONS.checked_sub(4)?) == Some(MAGIC);
    let options = options(all.get(OPTIONS..).filter(|_| ours)?)?;
    let server: Four = options.server?.try_into().ok()?;
    if !is_hosts(server) {
        return None;
    }
    let answer = |says| {
        Some(Answer {
            says,
            card: some(frame, 6)?,
            is_direct: some(frame, 0) == Some(us),
        })
    };
    let offers = match options.kind? {
        [2] => true,
        [5] => false,
        [6] => return answer(Heard::Refuses(server)),
        _ => return None,
    };
    let grant = grant(&options, some(all, 16)?, server)?;
    answer(match offers {
        true => Heard::Offers(grant),
        false => Heard::Grants(grant),
    })
}

fn grant(options: &Options<'_>, address: Four, server: Four) -> Option<Grant> {
    let mask = word(options.mask)?;
    let bits = u8::try_from(mask.leading_ones()).ok()?;
    if mask.count_ones() != bits.into() || !(8..=30).contains(&bits) {
        return None;
    }
    if !are_near(address, address, bits) {
        return None;
    }
    // Of several the first.
    let router = match options.router {
        None => None,
        Some(all) => Some(all.first_chunk::<4>().copied()?),
    };
    if router.is_some_and(|router| router == address || !are_near(address, router, bits)) {
        return None;
    }
    let (first, last) = ends(address, bits);
    let mut names = [None; 3];
    let known = options.names.unwrap_or(&[]).as_chunks::<4>().0.iter();
    let good = |name: &&Four| is_hosts(**name) && ![address, first, last].contains(*name);
    for (to, name) in names.iter_mut().zip(known.filter(good)) {
        *to = Some(*name);
    }
    let longest = options.longest.and_then(|two| two.try_into().ok());
    let longest = longest.map_or(LONGEST, u16::from_be_bytes);
    // For less than that no packet of IPv6 would get through, so it is a
    // mistake, or meant to slow us down.
    let longest = if longest < SHORTEST {
        LONGEST
    } else {
        longest.min(LONGEST)
    };
    let lasts = word(options.lasts)?.clamp(*LASTS.start(), *LASTS.end());
    let half = lasts / 2;
    let usual = (half, lasts.saturating_sub(lasts / 8));
    let said = word(options.renew).zip(word(options.rebind));
    // Not at once, and time enough for each.
    let asks = said.filter(|(renew, rebind)| {
        let (least, apart) = (lasts / 8, lasts / 16);
        *renew >= least
            && renew.saturating_add(apart) <= *rebind
            && rebind.saturating_add(apart) <= lasts
    });
    Some(Grant {
        server,
        address,
        bits,
        router,
        names,
        longest,
        lasts,
        asks: asks.unwrap_or(usual),
    })
}
