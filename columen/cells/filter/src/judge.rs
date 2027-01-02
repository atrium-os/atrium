//! Whether a packet passes: what no rule can allow, and then the rules,
//! which only ever allow (docs/spec/columen-network-filter.md §4, §5).
//! Nothing here changes anything.

use crate::address::{Address, Prefix};
use crate::flows::Key;
use crate::packet::{read, Ends, Kind, Packet, Turn, Why};
use crate::ports::Ports;
use crate::{MOST_LANES, MOST_RULES};

/// An address that the machine has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Own {
    /// It.
    pub address: Address,
    /// Who else is reached without the router.
    pub near: Prefix,
    /// Whose it is. One of IPv4 is everybody's.
    pub lane: Option<u8>,
}

/// How many the machine can have.
pub const MOST_OWN: usize = 16;

/// Which way a rule is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Way {
    /// The lane begins. Answers come back.
    Out,
    /// Somebody else begins, and the lane answers from these ports.
    In {
        /// The first and the last.
        own: (u16, u16),
    },
}

/// Who is at the other end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Remote {
    /// Everybody but those around here.
    Internet,
    /// The network that the machine is in, and what is private by nature.
    Around,
    /// These.
    Within(Prefix),
}

/// What is allowed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rule {
    /// Who begins.
    pub way: Way,
    /// What.
    pub kind: Kind,
    /// Who is there.
    pub remote: Remote,
    /// At which ports: the first and the last. An echo has none.
    pub ports: (u16, u16),
}

/// Everything that a judgement rests on, besides the flows.
#[derive(Clone, Copy, Debug)]
pub struct World {
    /// The machine's addresses.
    pub own: [Option<Own>; MOST_OWN],
    /// Whose each port is.
    pub ports: Ports,
    /// What each lane may.
    pub rules: [[Option<Rule>; MOST_RULES]; MOST_LANES],
}

/// How a packet may go out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Goes {
    /// The lane may begin that: it is to be remembered.
    Asks(Key, Turn),
    /// It is an answer of a server, and nothing is remembered.
    Serves,
}

/// Why a packet may come in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Comes {
    /// If this flow is known.
    If(Key, Turn),
    /// Who sends it may begin.
    Served,
    /// If this flow is known, and it changes nothing of that.
    Tells(Key),
}

const fn within(port: u16, (first, last): (u16, u16)) -> bool {
    first <= port && port <= last
}

/// Whether nobody else can be there for a machine that has these addresses:
/// it is one of them, all, or nobody's.
pub fn is_nobody<'o, I: Iterator<Item = &'o Own>>(own: impl Fn() -> I, address: Address) -> bool {
    let is = |a: Address| own().any(|own| own.address == a || own.near.is_all(a));
    address.is_nobody() || is(address) || address.inner().is_some_and(is)
}

/// Whether a machine that has these addresses reaches it without the router,
/// or it is private.
pub fn is_around<'o, I: Iterator<Item = &'o Own>>(own: impl Fn() -> I, address: Address) -> bool {
    let near = |a: Address| own().any(|own| own.near.has(a));
    address.is_private() || near(address) || address.inner().is_some_and(near)
}

impl World {
    /// Nothing is known, and nothing allowed.
    pub const NONE: World = World {
        own: [None; MOST_OWN],
        ports: Ports::NONE,
        rules: [[None; MOST_RULES]; MOST_LANES],
    };

    fn own(&self, address: Address) -> Option<&Own> {
        self.own.iter().flatten().find(|own| own.address == address)
    }

    /// Whose a port of this address is, or the address itself.
    fn lane(&self, own: &Own, port: u16) -> Option<u8> {
        match own.lane {
            None => self.ports.owner(port),
            lane => lane,
        }
    }

    /// Whether nobody else can be there: it is ours, all, or nobody's.
    #[must_use]
    pub fn is_nobody(&self, address: Address) -> bool {
        is_nobody(|| self.own.iter().flatten(), address)
    }

    /// Whether it is reached without the router, or private.
    #[must_use]
    pub fn is_around(&self, address: Address) -> bool {
        is_around(|| self.own.iter().flatten(), address)
    }

    fn is(&self, remote: Remote, address: Address) -> bool {
        match remote {
            Remote::Internet => !self.is_around(address),
            Remote::Around => self.is_around(address),
            Remote::Within(prefix) => prefix.has(address),
        }
    }

    fn rules(&self, lane: u8) -> impl Iterator<Item = &Rule> {
        let rules = self.rules.get(usize::from(lane));
        rules.into_iter().flatten().flatten()
    }

    /// Whether the lane may begin that.
    fn may_ask(&self, lane: u8, ends: &Ends) -> bool {
        self.rules(lane).any(|rule| {
            rule.way == Way::Out
                && rule.kind == ends.kind
                && (rule.kind == Kind::Echo || within(ends.to_port, rule.ports))
                && self.is(rule.remote, ends.to)
        })
    }

    /// Whether somebody there may begin it with the lane's port.
    fn may_serve(&self, lane: u8, key: &Key) -> bool {
        self.rules(lane).any(|rule| {
            let Way::In { own } = rule.way else {
                return false;
            };
            rule.kind == key.kind
                && rule.kind != Kind::Echo
                && within(key.own_port, own)
                && within(key.remote_port, rule.ports)
                && self.is(rule.remote, key.remote)
        })
    }

    /// Whether this packet of a lane may go out. It has `length` bytes, of
    /// which `head` is a copy of the first.
    ///
    /// # Errors
    /// Why it may not.
    pub fn out(&self, lane: u8, head: &[u8], length: usize) -> Result<Goes, Why> {
        let (ends, turn) = match read(head, length)? {
            // What is behind its end would go out unread.
            (_, says) if says != length => return Err(Why::Broken),
            (Packet::Plain(ends, turn), _) => (ends, turn),
            // A stack tells nobody of errors, and nobody asks it.
            (Packet::Answer(_) | Packet::Error { .. }, _) => return Err(Why::Kind),
        };
        let own = self.own(ends.from).ok_or(Why::Source)?;
        if own.lane.is_some_and(|whose| whose != lane) {
            return Err(Why::Source);
        }
        if self.lane(own, ends.from_port) != Some(lane) {
            return Err(Why::Port);
        }
        if self.is_nobody(ends.to) {
            return Err(Why::Place);
        }
        let key = Key::out(&ends);
        // A server answers and doesn't begin. This comes first, or a flood of
        // questions would fill the flows with the answers.
        if !turn.begins && self.may_serve(lane, &key) {
            return Ok(Goes::Serves);
        }
        if self.may_ask(lane, &ends) {
            return Ok(Goes::Asks(key, turn));
        }
        Err(Why::NoRule)
    }

    /// For which lane a packet is that came in, whether it may reach it, and
    /// how many of its bytes are the packet: short frames are filled up.
    ///
    /// # Errors
    /// Why it may not, whatever anybody asked for.
    pub fn back(&self, head: &[u8], length: usize) -> Result<(u8, Comes, usize), Why> {
        let whose = |to: Address, port: u16| {
            let own = self.own(to).ok_or(Why::Place)?;
            self.lane(own, port).ok_or(Why::Unasked)
        };
        let (packet, says) = read(head, length)?;
        match packet {
            // Nobody here answers an echo.
            Packet::Plain(
                Ends {
                    kind: Kind::Echo, ..
                },
                _,
            ) => Err(Why::Kind),
            Packet::Plain(ends, _) | Packet::Answer(ends) => {
                if self.is_nobody(ends.from) {
                    return Err(Why::Source);
                }
                let lane = whose(ends.to, ends.to_port)?;
                let key = Key::back(&ends);
                let turn = match packet {
                    Packet::Plain(_, turn) => turn,
                    _ => Turn::default(),
                };
                let served = self.may_serve(lane, &key);
                let how = if served {
                    Comes::Served
                } else {
                    Comes::If(key, turn)
                };
                Ok((lane, how, says))
            }
            Packet::Error { from, to, of } => {
                if self.is_nobody(from) {
                    return Err(Why::Source);
                }
                // What is quoted was sent by who is told.
                if of.from != to {
                    return Err(Why::Unasked);
                }
                let lane = whose(to, of.from_port)?;
                let key = Key::out(&of);
                let served = self.may_serve(lane, &key);
                let how = if served {
                    Comes::Served
                } else {
                    Comes::Tells(key)
                };
                Ok((lane, how, says))
            }
        }
    }
}
