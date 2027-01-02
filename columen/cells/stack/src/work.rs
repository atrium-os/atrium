//! Who has which slot, whose turn it is, and what may go
//! (docs/spec/columen-stack.md §3, §4, §6).
//!
//! The apps put down what they want sent, the lane what came. [`Work::step`]
//! does one turn of one of them: of an app up to [`SHARE`] of what it costs,
//! and then it is the next one's. Between two steps the cell hears who calls.

use crate::calls::{AROUND, ECHOES, INTERNET, NAMES};
use crate::datagrams::{came, write, Came, Head, Sum, Way, HEAD, HEADERS, LONGEST};
use crate::sockets::{Socket, Sockets};
use crate::MOST_APPS;
use columen_filter::address::{Address, Prefix};
use columen_filter::calls::About;
use columen_filter::credit::Credit;
use columen_filter::judge::{Own, World};
use columen_filter::packet::{Kind, HEADS};
use columen_filter::queue::Queue;
use columen_filter::rounds::{Done as Went, BEFORE, MOST_LANE_SLOTS};
use columen_net::{Give, Wakes};

/// What one of them may cost in a turn.
pub const SHARE: usize = 8192;
/// What a datagram costs besides its bytes.
pub const EACH: usize = 256;
/// The most slots of an app.
pub const MOST_APP_SLOTS: usize = 32;
/// Which fits even the longest, or it would wait for ever.
const _: () = assert!(SHARE >= HEAD + LONGEST + EACH);

/// The lane, among those that have turns. The apps come before it.
const LANE: usize = MOST_APPS;

/// A slot: whose memory it is in, and which.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// What we share with the filter.
    Lane(u8),
    /// What we share with this app.
    App(u8, u8),
}

/// The memory of all the slots, which the filter and the apps may write to
/// at any time.
pub trait Slots {
    /// Read from so many bytes after the slot's start.
    fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()>;
    /// Write there.
    fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()>;
}

/// Why something was not sent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Not {
    /// The head says nothing that can be.
    Broken,
    /// The app has no such socket.
    Socket,
    /// The network is another one since the socket was opened.
    Elsewhere,
    /// Nobody can be sent anything there, or not by this socket.
    Place,
    /// The app may not.
    Right,
}

impl Not {
    /// All of them, in the order of their numbers.
    pub const ALL: [Not; 5] = [
        Not::Broken,
        Not::Socket,
        Not::Elsewhere,
        Not::Place,
        Not::Right,
    ];

    /// Its number, by which it is told.
    #[must_use]
    pub fn number(self) -> u8 {
        let mut all = (0u8..).zip(Not::ALL);
        all.find(|(_, not)| *not == self).map_or(0, |(n, _)| n)
    }
}

/// How a slot comes back to an app.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Done {
    /// The datagram is on its way.
    Sent,
    /// It did not go.
    Refused(Not),
    /// One of so many bytes came, its head among them.
    Filled(u16),
    /// Of a slot that was to be sent: it didn't go, as no more than so many
    /// bytes can. Of an empty one: one that was sent to whom its head says
    /// was too long for the way there.
    TooLong(u16),
    /// An empty one, and its head says who can't be reached, as somebody
    /// says.
    Unreachable,
}

/// What there is of an app.
#[derive(Clone, Copy, Debug)]
pub struct App {
    /// How many slots it has.
    slots: u8,
    /// What it may: of the badge.
    rights: u32,
    /// A bit for each slot that is ours: in one of the three below.
    ours: u32,
    /// To be sent, with their lengths.
    sends: Queue<(u8, u16), MOST_APP_SLOTS>,
    /// Empty.
    empty: Queue<u8, MOST_APP_SLOTS>,
    /// To be told.
    done: Queue<(u8, Done), MOST_APP_SLOTS>,
    /// It has called, and waits for the answer.
    calls: bool,
    /// What it wants to be woken for.
    wakes: Wakes,
    /// What it may still cost.
    credit: Credit,
}

const QUIET: Wakes = Wakes {
    filled: false,
    sent: false,
};

impl App {
    /// Nobody has it.
    pub const NONE: App = App {
        slots: 0,
        rights: 0,
        ours: 0,
        sends: Queue::NONE,
        empty: Queue::NONE,
        done: Queue::NONE,
        calls: false,
        wakes: QUIET,
        credit: Credit::NONE,
    };
}

/// What the filter is to wake the stack for: whatever comes back. Also what
/// was sent, as the filter may hold it until somebody is found, and by then
/// an app may wait for such a slot and nothing else happens.
pub const HEARS: Wakes = Wakes {
    filled: true,
    sent: true,
};

/// For whom a slot of the lane is being sent.
#[derive(Clone, Copy, Debug)]
struct For {
    app: u8,
    socket: u64,
    other: Address,
    port: u16,
}

/// What there is of the lane's slots. The first half is filled, and the
/// other one sent.
#[derive(Clone, Copy, Debug)]
struct Lane {
    /// How many are to be filled.
    fills: u8,
    /// A bit for each that the filter has.
    given: u64,
    /// Empty ones that it is to have.
    empty: Queue<u8, MOST_LANE_SLOTS>,
    /// Those that came, to be read.
    came: Queue<(u8, u16), MOST_LANE_SLOTS>,
    /// Those in which something can be sent.
    free: Queue<u8, MOST_LANE_SLOTS>,
    /// Those that are to be sent.
    sends: Queue<(u8, u16), MOST_LANE_SLOTS>,
    /// Whose each is that isn't free.
    whose: [Option<For>; MOST_LANE_SLOTS],
}

impl Lane {
    const NONE: Lane = Lane {
        fills: 0,
        given: 0,
        empty: Queue::NONE,
        came: Queue::NONE,
        free: Queue::NONE,
        sends: Queue::NONE,
        whose: [None; MOST_LANE_SLOTS],
    };
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// A turn of somebody.
    Did,
    /// The same, and with it everybody has had theirs: now the filter is to
    /// hear of it.
    Round,
    /// There is nothing to do until the filter, or an app, gives something.
    Nothing,
}

/// Whether the turn of an app is over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Turn {
    /// It is.
    Over,
    /// It goes on as soon as there are slots to send in.
    Stays,
}

/// Memory, or the filter, is not as it can be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Broken;

/// The network as it is now.
#[derive(Clone, Copy, Debug)]
pub struct Network {
    /// Who is around here, as the filter has it.
    world: World,
    ours: Option<[u8; 4]>,
    /// The longest datagram.
    longest: usize,
    /// Who is asked for names, by the network's own account.
    names: [[u8; 4]; 3],
}

impl Network {
    /// There is none.
    pub const NONE: Network = Network {
        world: World::NONE,
        ours: None,
        longest: 0,
        names: [[0; 4]; 3],
    };
}

/// The large tables, which are in no frame of a stack.
pub struct Tables {
    /// Each [`App::NONE`].
    pub apps: &'static mut [App; MOST_APPS],
    /// What is new and empty.
    pub sockets: Sockets,
    /// [`Network::NONE`].
    pub network: &'static mut Network,
}

/// All of it.
pub struct Work {
    apps: &'static mut [App; MOST_APPS],
    sockets: Sockets,
    network: &'static mut Network,
    lane: Lane,
    /// Whose turn it is.
    turn: usize,
    /// Who has it was interrupted for want of a slot to send in, and gets no
    /// new share when it goes on.
    goes_on: bool,
    /// A bit for each app that is to be answered.
    answers: u32,
    /// And for each that is to be woken.
    woken: u32,
    /// Packets that were for nobody here, or damaged.
    strange: u64,
}

fn bit(slot: u8) -> u64 {
    1u64.checked_shl(slot.into()).unwrap_or(0)
}

fn app_bit(n: u8) -> u32 {
    1u32.checked_shl(n.into()).unwrap_or(0)
}

/// One of them.
fn next_of(bits: &mut u32) -> Option<u8> {
    let n = u8::try_from(bits.trailing_zeros()).ok()?;
    *bits &= bits.checked_sub(1)?;
    Some(n)
}

fn cost(length: u16) -> usize {
    usize::from(length).saturating_add(EACH)
}

/// The bytes of a datagram, from one slot to the other: the sum of those that
/// were written. Nobody can change them in between. What is in an app's slot
/// by then is nothing yet: only [`Done::Filled`] makes it the app's datagram.
fn carry<S: Slots>(
    slots: &mut S,
    (from, first): (Place, usize),
    (to, start): (Place, usize),
    long: usize,
) -> Result<Sum, Broken> {
    let mut sum = Sum::NONE;
    let mut piece = [0u8; 256];
    for at in (0..long).step_by(piece.len()) {
        let many = long.saturating_sub(at).min(piece.len());
        let piece = piece.get_mut(..many).ok_or(Broken)?;
        let first = first.checked_add(at).ok_or(Broken)?;
        slots.read(from, first, piece).ok_or(Broken)?;
        let start = start.checked_add(at).ok_or(Broken)?;
        slots.write(to, start, piece).ok_or(Broken)?;
        sum = sum.with(piece);
    }
    Ok(sum)
}

/// Where servers are asked for names.
const NAMES_PORT: u16 = 53;

/// Where a datagram begins in a slot of the lane.
const LANE_HEAD: usize = BEFORE + HEADERS;

impl Work {
    /// Nobody is there yet, and no network.
    #[must_use]
    pub fn new(tables: Tables) -> Work {
        Work {
            apps: tables.apps,
            sockets: tables.sockets,
            network: tables.network,
            lane: Lane::NONE,
            turn: 0,
            goes_on: false,
            answers: 0,
            woken: 0,
            strange: 0,
        }
    }

    // --- What the filter says. ---

    /// The filter begins anew, and all slots are ours, of which there are so
    /// many.
    ///
    /// # Errors
    /// There aren't enough.
    pub fn lane_begins(&mut self, slots: u8) -> Result<(), Broken> {
        let fills = slots.checked_div(2).unwrap_or(0);
        if fills == 0 || usize::from(slots) > MOST_LANE_SLOTS {
            return Err(Broken);
        }
        self.lane = Lane {
            fills,
            ..Lane::NONE
        };
        for slot in 0..slots {
            self.lane_has(slot)?;
        }
        Ok(())
    }

    /// This one is ours again, with nothing in it.
    fn lane_has(&mut self, slot: u8) -> Result<(), Broken> {
        let to = if slot < self.lane.fills {
            &mut self.lane.empty
        } else {
            &mut self.lane.free
        };
        to.put(slot).ok_or(Broken)
    }

    /// The network is this. With another address, or other ports, no socket
    /// has its port any more: whether that is so.
    pub fn network(&mut self, about: &About) -> bool {
        let network = &mut *self.network;
        let near = about.four.and_then(|four| {
            let near = Prefix::of(four, about.bits.into())?;
            Some((four, near, four.as_four()?))
        });
        let (own, ours) = match near {
            Some((address, near, ours)) => {
                let lane = None;
                let own = Own {
                    address,
                    near,
                    lane,
                };
                (Some(own), Some(ours))
            }
            None => (None, None),
        };
        network.longest = usize::from(about.longest).saturating_sub(HEADERS);
        network.longest = network.longest.min(LONGEST);
        network.names = about.names;
        let blocks = if ours.is_some() { about.blocks } else { 0 };
        let Some(first) = network.world.own.first_mut() else {
            return false;
        };
        if *first == own && self.sockets.blocks() == blocks {
            return false;
        }
        (*first, network.ours) = (own, ours);
        self.sockets.moves(blocks);
        true
    }

    /// The longest datagram that can be sent.
    #[must_use]
    pub fn longest(&self) -> u16 {
        let network = &*self.network;
        u16::try_from(network.longest).unwrap_or(0)
    }

    /// Whether there is anything to give to the filter.
    #[must_use]
    pub const fn gives(&self) -> bool {
        !self.lane.empty.is_empty() || !self.lane.sends.is_empty()
    }

    /// The next slot that the filter is to have. It has it from now on.
    pub fn give(&mut self) -> Option<(u8, Give)> {
        let (slot, give) = match self.lane.sends.take() {
            Some((slot, length)) => (slot, Give::Send(length)),
            None => (self.lane.empty.take()?, Give::Fill),
        };
        self.lane.given |= bit(slot);
        Some((slot, give))
    }

    /// The filter gives this one back.
    ///
    /// # Errors
    /// It hadn't it, or not for that.
    pub fn back<S: Slots>(&mut self, slot: u8, how: Went, slots: &mut S) -> Result<(), Broken> {
        let is = bit(slot);
        if self.lane.given & is == 0 {
            return Err(Broken);
        }
        self.lane.given &= !is;
        let filled = slot < self.lane.fills;
        match how {
            Went::Filled(length) if filled => self.lane.came.put((slot, length)).ok_or(Broken),
            Went::Sent | Went::Refused(_) => {
                // One that is to be filled is nobody's.
                let whose = self.lane.whose.get_mut(usize::from(slot));
                let whose = whose.ok_or(Broken)?.take().ok_or(Broken)?;
                if how != Went::Sent {
                    // It may have been the stack's own fault, or that nobody
                    // is there. To the app it is the same.
                    self.tells(whose, Done::Unreachable, slots)?;
                }
                self.lane_has(slot)
            }
            _ => Err(Broken),
        }
    }

    // --- What an app says. ---

    fn app(&mut self, n: u8) -> Option<&mut App> {
        self.apps.get_mut(usize::from(n))
    }

    /// An app begins with these rights, and has all of its slots, of which
    /// there are so many. Nothing of the one before is ours any more.
    pub fn begin(&mut self, n: u8, slots: u8, rights: u32, second: u32) -> Option<()> {
        let most = u8::try_from(MOST_APP_SLOTS).ok()?;
        *self.app(n)? = App {
            slots: slots.min(most),
            rights,
            ..App::NONE
        };
        self.sockets.ends(n.into(), second);
        self.answers &= !app_bit(n);
        self.woken &= !app_bit(n);
        Some(())
    }

    /// The sockets of all.
    pub fn sockets(&mut self) -> &mut Sockets {
        &mut self.sockets
    }

    /// An app gives these slots, and waits for its turn. All or none: none
    /// if one isn't its own, is there twice, or has no room for a head.
    pub fn exchange(
        &mut self,
        n: u8,
        wakes: Wakes,
        gives: impl Iterator<Item = Option<(u8, Give)>> + Clone,
    ) -> Option<()> {
        let to = self.app(n)?;
        let mut ours = to.ours;
        for give in gives.clone() {
            let (slot, what) = give?;
            if slot >= to.slots || ours & app_bit(slot) != 0 {
                return None;
            }
            if matches!(what, Give::Send(length) if usize::from(length) < HEAD) {
                return None;
            }
            ours |= app_bit(slot);
        }
        for (slot, what) in gives.flatten() {
            // There is a place for each slot in each of them.
            match what {
                Give::Send(length) => to.sends.put((slot, length))?,
                Give::Fill => to.empty.put(slot)?,
            }
        }
        (to.ours, to.wakes, to.calls) = (ours, wakes, true);
        Some(())
    }

    /// The next slot that comes back to this app. Once it was answered with
    /// all there are, it is woken for the next.
    pub fn done(&mut self, n: u8) -> Option<(u8, Done)> {
        let to = self.app(n)?;
        let (slot, how) = to.done.take()?;
        to.ours &= !app_bit(slot);
        Some((slot, how))
    }

    /// An app that is to be answered now.
    pub fn answers(&mut self) -> Option<u8> {
        next_of(&mut self.answers)
    }

    /// An app that is to be woken now.
    pub fn wakes(&mut self) -> Option<u8> {
        next_of(&mut self.woken)
    }

    /// How many packets were for nobody here, or damaged.
    #[must_use]
    pub const fn strange(&self) -> u64 {
        self.strange
    }

    /// How many empty slots we have of an app.
    #[must_use]
    pub fn empty(&self, n: u8) -> usize {
        let app = self.apps.get(usize::from(n));
        app.map_or(0, |app| app.empty.len())
    }

    /// A slot goes back to its app, which may have to be woken for it.
    fn tell(&mut self, n: u8, slot: u8, how: Done, sent: bool) -> Result<(), Broken> {
        let to = self.app(n).ok_or(Broken)?;
        // There is a place for each slot.
        to.done.put((slot, how)).ok_or(Broken)?;
        let wants = if sent { to.wakes.sent } else { to.wakes.filled };
        if wants && !to.calls {
            to.wakes = QUIET;
            self.woken |= app_bit(n);
        }
        Ok(())
    }

    /// Who sent something hears what somebody said of it, if its socket is
    /// still there and it has an empty slot.
    fn tells<S: Slots>(&mut self, whose: For, how: Done, slots: &mut S) -> Result<(), Broken> {
        let socket = self.sockets.of(whose.app.into(), whose.socket);
        let to = self.apps.get_mut(usize::from(whose.app)).ok_or(Broken)?;
        let Some(slot) = socket.and_then(|_| to.empty.take()) else {
            return Ok(());
        };
        let head = Head {
            socket: whose.socket,
            other: whose.other,
            port: whose.port,
            lost: 0,
        };
        let place = Place::App(whose.app, slot);
        slots.write(place, 0, &head.bytes()).ok_or(Broken)?;
        self.tell(whose.app, slot, how, false)
    }

    // --- Whose turn it is. ---

    /// Do one turn.
    ///
    /// # Errors
    /// [`Broken`]: nothing that is known of the slots can be relied on.
    pub fn step<S: Slots>(&mut self, slots: &mut S) -> Result<Step, Broken> {
        let mut round = false;
        for _ in 0..=LANE {
            if self.turn == LANE {
                let did = self.lane_turn(slots)?;
                self.turn = 0;
                round = true;
                if did {
                    return Ok(Step::Round);
                }
                continue;
            }
            let n = u8::try_from(self.turn).map_err(|_| Broken)?;
            let (turn, did) = self.app_turn(n, slots)?;
            if turn == Turn::Stays {
                // Who has called needn't wait for that.
                for (n, _) in (0u8..).zip(0..MOST_APPS) {
                    self.answer(n);
                }
                let did = self.lane_turn(slots)? || did || self.answers != 0;
                return Ok(if did { Step::Round } else { Step::Nothing });
            }
            self.turn = self.turn.saturating_add(1);
            if self.answer(n) || did {
                return Ok(if round { Step::Round } else { Step::Did });
            }
        }
        Ok(Step::Nothing)
    }

    /// If it has called it is to be answered: whether it has.
    fn answer(&mut self, n: u8) -> bool {
        let to = self.app(n);
        let called = to.is_some_and(|to| core::mem::take(&mut to.calls));
        if called {
            self.answers |= app_bit(n);
        }
        called
    }

    /// Whether an app may have another slot of the lane, and if not whose
    /// fault that is.
    ///
    /// It may as long as it has fewer than are free: alone it gets half of
    /// them, and with a few that send to where nobody is there is one left
    /// for the next. What it has is either not given to the filter yet, which
    /// is soon, or waits there for somebody to be found, which takes seconds.
    fn may_have(&self, n: u8) -> Result<(), Turn> {
        let whose = (0u8..).zip(&self.lane.whose);
        let its = whose.filter(|(_, whose)| whose.is_some_and(|whose| whose.app == n));
        let its = its.fold(0, |its, (slot, _)| its | bit(slot));
        let count = usize::try_from(its.count_ones()).unwrap_or(usize::MAX);
        if count < self.lane.free.len() {
            Ok(())
        } else if count != 0 && its & !self.lane.given == 0 {
            Err(Turn::Over)
        } else {
            Err(Turn::Stays)
        }
    }

    /// Send what this app has, up to its share: whether its turn is over, and
    /// whether anything was done.
    fn app_turn<S: Slots>(&mut self, n: u8, slots: &mut S) -> Result<(Turn, bool), Broken> {
        let mut did = false;
        if !core::mem::take(&mut self.goes_on) {
            // What is left is less than a datagram costs, or nothing.
            self.app(n).ok_or(Broken)?.credit.gets(SHARE);
        }
        loop {
            let to = self.app(n).ok_or(Broken)?;
            let Some((slot, length)) = to.sends.first() else {
                to.credit = Credit::NONE;
                return Ok((Turn::Over, did));
            };
            let Some(left) = to.credit.after(cost(length)) else {
                return Ok((Turn::Over, did));
            };
            if let Err(turn) = self.may_have(n) {
                self.goes_on = turn == Turn::Stays;
                if turn == Turn::Over {
                    self.app(n).ok_or(Broken)?.credit = Credit::NONE;
                }
                return Ok((turn, did));
            }
            let to = self.app(n).ok_or(Broken)?;
            to.credit = left;
            let _ = to.sends.take();
            let how = self.send(n, (slot, length), slots)?;
            self.tell(n, slot, how, true)?;
            did = true;
        }
    }

    /// Judge a datagram of an app, and if it may go make a packet of it.
    fn send<S: Slots>(
        &mut self,
        n: u8,
        (slot, length): (u8, u16),
        slots: &mut S,
    ) -> Result<Done, Broken> {
        let from = Place::App(n, slot);
        let long = usize::from(length).checked_sub(HEAD).ok_or(Broken)?;
        let mut head = [0u8; HEAD];
        slots.read(from, 0, &mut head).ok_or(Broken)?;
        // From here on only the copy counts.
        let rights = self.app(n).ok_or(Broken)?.rights;
        let Some(head) = Head::of(&head) else {
            return Ok(Done::Refused(Not::Broken));
        };
        let socket = self.sockets.of(n.into(), head.socket);
        let way = match self.may(rights, socket, &head) {
            Ok(way) => way,
            Err(not) => return Ok(Done::Refused(not)),
        };
        if long > usize::from(self.longest()) {
            return Ok(Done::TooLong(self.longest()));
        }
        let free = self.lane.free.first().ok_or(Broken)?;
        let to = Place::Lane(free);
        let sum = carry(slots, (from, HEAD), (to, LANE_HEAD), long)?;
        let headers = write(&way, long, sum).ok_or(Broken)?;
        slots.write(to, BEFORE, &headers).ok_or(Broken)?;
        let _ = self.lane.free.take();
        let all = long.saturating_add(HEADERS);
        let all = u16::try_from(all).map_err(|_| Broken)?;
        self.lane.sends.put((free, all)).ok_or(Broken)?;
        let whose = self.lane.whose.get_mut(usize::from(free));
        *whose.ok_or(Broken)? = Some(For {
            app: n,
            socket: head.socket,
            other: head.other,
            port: head.port,
        });
        Ok(Done::Sent)
    }

    /// Whether an app with these rights may send there by this socket.
    fn may(&self, rights: u32, socket: Option<&Socket>, head: &Head) -> Result<Way, Not> {
        let Network {
            world, ours, names, ..
        } = &*self.network;
        let socket = socket.ok_or(Not::Socket)?;
        let port = socket.port.ok_or(Not::Elsewhere)?;
        let ours = ours.ok_or(Not::Elsewhere)?;
        let other = head.other.as_four().ok_or(Not::Place)?;
        let no_port = socket.kind == Kind::Udp && head.port == 0;
        if no_port || world.is_nobody(head.other) || !socket.is_for(head.other, head.port) {
            return Err(Not::Place);
        }
        let around = world.is_around(head.other);
        let needs = if around { AROUND } else { INTERNET };
        let echoes = socket.kind != Kind::Echo || rights & ECHOES != 0;
        let asks = socket.kind == Kind::Udp && head.port == NAMES_PORT && names.contains(&other);
        let asks = asks && rights & NAMES != 0;
        if !asks && (rights & needs == 0 || !echoes) {
            return Err(Not::Right);
        }
        Ok(Way {
            kind: socket.kind,
            ours,
            port,
            other,
            at: head.port,
        })
    }

    /// Hand out all that came: whether there was anything. It has no share,
    /// as it is never more than the lane has slots, and what waits here keeps
    /// the filter from bringing more.
    fn lane_turn<S: Slots>(&mut self, slots: &mut S) -> Result<bool, Broken> {
        let mut did = false;
        while let Some((slot, length)) = self.lane.came.take() {
            if self.bring((slot, length), slots)?.is_none() {
                self.strange = self.strange.wrapping_add(1);
            }
            self.lane_has(slot)?;
            did = true;
        }
        Ok(did)
    }

    /// Put what came in a slot of whose it is. Nothing if it is nobody's.
    fn bring<S: Slots>(
        &mut self,
        (slot, length): (u8, u16),
        slots: &mut S,
    ) -> Result<Option<()>, Broken> {
        let (from, length) = (Place::Lane(slot), usize::from(length));
        let mut head = [0u8; HEADS];
        let head = head.get_mut(..length.min(HEADS)).ok_or(Broken)?;
        slots.read(from, BEFORE, head).ok_or(Broken)?;
        let what = self.network.ours.and_then(|ours| came(head, length, ours));
        let (way, error) = match what {
            Some(Came::Bytes(way, ..)) => (way, None),
            Some(Came::Unreachable(way)) => (way, Some(Done::Unreachable)),
            Some(Came::TooLong(way, longest)) => {
                let longest = usize::from(longest).saturating_sub(HEADERS).min(LONGEST);
                let longest = u16::try_from(longest).unwrap_or(0);
                (way, Some(Done::TooLong(longest)))
            }
            None => return Ok(None),
        };
        let other = Address::four(way.other);
        let Some((app, socket)) = self.sockets.at(way.port) else {
            return Ok(None);
        };
        if socket.kind != way.kind || !socket.is_for(other, way.at) {
            return Ok(None);
        }
        let n = u8::try_from(app).map_err(|_| Broken)?;
        if let Some(error) = error {
            let whose = For {
                app: n,
                socket: socket.number,
                other,
                port: way.at,
            };
            self.tells(whose, error, slots)?;
            return Ok(Some(()));
        }
        let Some(Came::Bytes(_, long, sum)) = what else {
            return Ok(None);
        };
        let (to, lost) = (self.apps.get_mut(app).ok_or(Broken)?, &mut socket.lost);
        let Some(empty) = to.empty.first() else {
            *lost = lost.saturating_add(1);
            return Ok(Some(()));
        };
        let place = Place::App(n, empty);
        let bytes = carry(slots, (from, LANE_HEAD), (place, HEAD), long)?;
        if sum.is_some_and(|sum| sum.and(bytes).ends() != 0) {
            return Ok(None);
        }
        let _ = to.empty.take();
        let head = Head {
            socket: socket.number,
            other,
            port: way.at,
            lost: core::mem::take(lost),
        };
        slots.write(place, 0, &head.bytes()).ok_or(Broken)?;
        let all = long.saturating_add(HEAD);
        let all = u16::try_from(all).map_err(|_| Broken)?;
        self.tell(n, empty, Done::Filled(all), false)?;
        Ok(Some(()))
    }
}
