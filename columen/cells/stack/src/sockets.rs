//! Which app has which port (docs/spec/columen-stack.md §3, §5).

use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_filter::packet::Kind;
use columen_filter::ports::BLOCK_BITS;
use columen_rt::secret::Secret;

/// The most sockets of an app.
pub const MOST_SOCKETS: usize = 64;
/// The bits of a socket's number that say its place.
const PLACE_BITS: u32 = MOST_SOCKETS.ilog2();
/// The most ports of an app, those of its sockets and those that wait.
pub const MOST_PORTS: usize = 320;
/// How long a closed port is nobody's, in seconds.
pub const WAITS: u32 = 120;
/// How often a port is drawn until it is a free one. Half of all are free at
/// least.
const DRAWS: u32 = 64;

/// How many ports there are.
pub const ALL_PORTS: usize = 1 << 16;
/// How many places for sockets.
pub const ALL_SOCKETS: usize = MOST_APPS * MOST_SOCKETS;
/// How many ports can wait.
pub const ALL_CLOSED: usize = MOST_APPS * MOST_PORTS;

/// Of a port: nobody has it, it waits, or else one more than the place of its
/// socket.
const FREE: u16 = 0;
const CLOSED: u16 = u16::MAX;
const _: () = assert!(ALL_SOCKETS < 0xfffe);

/// What an app can send from, and get answers to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Socket {
    /// By this the app knows it.
    pub number: u64,
    /// UDP, or echoes, of which the port is the number.
    pub kind: Kind,
    /// Its port. None, if the network became another one since.
    pub port: Option<u16>,
    /// It is for this one alone.
    pub only: Option<(Address, u16)>,
    /// How many that were for it were lost since the app had one.
    pub lost: u32,
}

impl Socket {
    /// Whether this one at the other end is anything to it. For an echo the
    /// port says which one it is, and nothing of who.
    #[must_use]
    pub fn is_for(&self, address: Address, port: u16) -> bool {
        self.only
            .is_none_or(|(only, its)| only == address && (self.kind == Kind::Echo || its == port))
    }
}

/// A port that waits, and for whom it counts.
#[derive(Clone, Copy, Debug)]
pub struct Closed {
    port: u16,
    app: u8,
    until: u32,
}

impl Closed {
    /// None.
    pub const NONE: Closed = Closed {
        port: 0,
        app: 0,
        until: 0,
    };
}

/// Why there is no new socket.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The app has as many as it may.
    Full,
    /// Too many of its ports wait, or there is no free one now.
    Later,
}

#[derive(Clone, Copy, Debug, Default)]
struct App {
    /// How many sockets it had.
    drawn: u64,
    open: usize,
    closed: usize,
}

/// The large tables, which are in no frame of a stack.
pub struct Tables {
    /// All noughts at first.
    pub ports: &'static mut [u16; ALL_PORTS],
    /// All none.
    pub sockets: &'static mut [Option<Socket>; ALL_SOCKETS],
    /// [`Closed::NONE`].
    pub closed: &'static mut [Closed; ALL_CLOSED],
}

/// All sockets and ports of a stack.
pub struct Sockets {
    tables: Tables,
    apps: [App; MOST_APPS],
    /// Those that wait, the oldest first.
    first: usize,
    count: usize,
    /// A bit for each block of ports that is ours.
    blocks: u64,
    secret: Secret,
    /// When this instance began, and how many ports it drew.
    drawn: [u64; 2],
}

/// The places of an app's sockets.
fn places(app: usize) -> core::ops::Range<usize> {
    let first = app.saturating_mul(MOST_SOCKETS);
    first..first.saturating_add(MOST_SOCKETS)
}

impl Sockets {
    /// No ports yet. `began` is no other instance's: one that came after
    /// another is not to draw the same ports again.
    #[must_use]
    pub const fn new(tables: Tables, secret: Secret, began: u64) -> Sockets {
        const NONE: App = App {
            drawn: 0,
            open: 0,
            closed: 0,
        };
        Sockets {
            tables,
            apps: [NONE; MOST_APPS],
            first: 0,
            count: 0,
            blocks: 0,
            secret,
            drawn: [began, 0],
        }
    }

    /// It is another network, or another address, with these blocks. No
    /// socket has a port any more.
    pub fn moves(&mut self, blocks: u64) {
        self.tables.ports.fill(FREE);
        for socket in self.tables.sockets.iter_mut().flatten() {
            socket.port = None;
        }
        for app in &mut self.apps {
            app.closed = 0;
        }
        (self.first, self.count, self.blocks) = (0, 0, blocks);
    }

    /// The blocks that are ours.
    #[must_use]
    pub const fn blocks(&self) -> u64 {
        self.blocks
    }

    /// How many ports an app may have: so many that never more than half of
    /// all are taken.
    fn most(&self) -> usize {
        let blocks = usize::try_from(self.blocks.count_ones()).unwrap_or(0);
        let all = blocks << BLOCK_BITS;
        let each = all.checked_div(MOST_APPS.saturating_mul(2)).unwrap_or(0);
        each.min(MOST_PORTS)
    }

    /// Those that waited long enough are free.
    fn frees(&mut self, second: u32) {
        while self.count != 0 {
            let Some(closed) = self.tables.closed.get(self.first) else {
                return;
            };
            if second < closed.until {
                return;
            }
            if let Some(port) = self.tables.ports.get_mut(usize::from(closed.port)) {
                *port = FREE;
            }
            if let Some(app) = self.apps.get_mut(usize::from(closed.app)) {
                app.closed = app.closed.saturating_sub(1);
            }
            self.first = self.first.saturating_add(1);
            if self.first == ALL_CLOSED {
                self.first = 0;
            }
            self.count = self.count.saturating_sub(1);
        }
    }

    /// The port of our blocks that has this number among them all.
    fn nth(&self, n: u64) -> Option<u16> {
        let within = n & ((1 << BLOCK_BITS) - 1);
        let mut block = n >> BLOCK_BITS;
        for bit in 0..u64::BITS {
            if self.blocks >> bit & 1 != 0 {
                if block == 0 {
                    let first = u64::from(bit) << BLOCK_BITS;
                    return u16::try_from(first | within).ok();
                }
                block = block.saturating_sub(1);
            }
        }
        None
    }

    fn draws(&mut self) -> Option<u16> {
        let all = u64::from(self.blocks.count_ones()) << BLOCK_BITS;
        for _ in 0..DRAWS {
            let [_, count] = &mut self.drawn;
            *count = count.wrapping_add(1);
            let port = self.nth(self.secret.of(&self.drawn).checked_rem(all)?)?;
            if self.tables.ports.get(usize::from(port)) == Some(&FREE) {
                return Some(port);
            }
        }
        None
    }

    /// The app gets one more: its number, and its port.
    ///
    /// # Errors
    /// [`No`]. Nothing is changed then.
    pub fn open(
        &mut self,
        app: usize,
        kind: Kind,
        only: Option<(Address, u16)>,
        second: u32,
    ) -> Result<(u64, u16), No> {
        self.frees(second);
        let most = self.most();
        let has = self.apps.get(app).copied().ok_or(No::Full)?;
        let mut places = places(app).zip(0u64..);
        let sockets = &self.tables.sockets;
        let empty = places.find(|(at, _)| sockets.get(*at) == Some(&None));
        let (at, place) = empty.ok_or(No::Full)?;
        if has.open.saturating_add(has.closed) >= most {
            return Err(No::Later);
        }
        let port = self.draws().ok_or(No::Later)?;
        let whose = u16::try_from(at.saturating_add(1)).map_err(|_| No::Full)?;
        let drawn = has.drawn.saturating_add(1);
        let number = drawn << PLACE_BITS | place;
        if let (Some(known), Some(socket), Some(app)) = (
            self.tables.ports.get_mut(usize::from(port)),
            self.tables.sockets.get_mut(at),
            self.apps.get_mut(app),
        ) {
            *known = whose;
            *socket = Some(Socket {
                number,
                kind,
                port: Some(port),
                only,
                lost: 0,
            });
            (app.drawn, app.open) = (drawn, has.open.saturating_add(1));
        }
        Ok((number, port))
    }

    fn place(app: usize, number: u64) -> Option<usize> {
        let place = number & ((1 << PLACE_BITS) - 1);
        places(app).nth(usize::try_from(place).ok()?)
    }

    /// The app's socket of this number, if it is open.
    #[must_use]
    pub fn of(&self, app: usize, number: u64) -> Option<&Socket> {
        let socket = self.tables.sockets.get(Self::place(app, number)?)?;
        socket.as_ref().filter(|socket| socket.number == number)
    }

    /// Who has this port, and its socket.
    pub fn at(&mut self, port: u16) -> Option<(usize, &mut Socket)> {
        let whose = *self.tables.ports.get(usize::from(port))?;
        // There is no place for one that is free, or that waits.
        let at = usize::from(whose).checked_sub(1)?;
        let socket = self.tables.sockets.get_mut(at)?.as_mut()?;
        Some((at.checked_div(MOST_SOCKETS)?, socket))
    }

    /// The app closes it: whether it was there.
    pub fn close(&mut self, app: usize, number: u64, second: u32) -> bool {
        self.frees(second);
        if self.of(app, number).is_none() {
            return false;
        }
        let at = Self::place(app, number).unwrap_or(ALL_SOCKETS);
        self.closes(app, at, second);
        true
    }

    fn closes(&mut self, app: usize, at: usize, second: u32) {
        let Some(socket) = self.tables.sockets.get_mut(at).and_then(Option::take) else {
            return;
        };
        let Some(has) = self.apps.get_mut(app) else {
            return;
        };
        has.open = has.open.saturating_sub(1);
        // One without a port has nothing that could come too late.
        let Some(port) = socket.port else {
            return;
        };
        let last = self.first.saturating_add(self.count);
        let last = last.checked_rem(ALL_CLOSED).unwrap_or(0);
        // There is room, as no app has more than its part of it.
        if let (Some(closed), Some(whose), Ok(app)) = (
            self.tables.closed.get_mut(last),
            self.tables.ports.get_mut(usize::from(port)),
            u8::try_from(app),
        ) {
            let until = second.saturating_add(WAITS);
            *closed = Closed { port, app, until };
            *whose = CLOSED;
            self.count = self.count.saturating_add(1);
            has.closed = has.closed.saturating_add(1);
        }
    }

    /// The app has ended. Its ports wait, and count for the one that has its
    /// place next.
    pub fn ends(&mut self, app: usize, second: u32) {
        self.frees(second);
        for at in places(app) {
            self.closes(app, at, second);
        }
    }
}
