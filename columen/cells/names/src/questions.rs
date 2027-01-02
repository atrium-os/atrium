//! What is asked, by which socket, and until when.

use crate::message::{Addresses, Answer, Came, Kind, Less, Question, Says, Theirs, MOST_QUESTION};
use crate::name::Name;
use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_rt::secret::Secret;

/// How many questions an app has open at most, those among them that it has
/// not heard the end of.
pub const MOST_OPEN: usize = 8;
/// The servers that a network names.
pub const SERVERS: usize = 3;
/// How many sockets there are at most, and how many questions go by one
/// before it is closed (docs/spec/columen-names.md §4).
pub const SOCKETS: usize = 32;
/// See [`SOCKETS`].
const USES: u8 = 8;
/// A server has more sockets opened until so many are free.
const FREE: usize = 4;
/// After so many that can't be to a question it is given up.
const MOST_STRANGE: u8 = 4;
/// Whom a question goes to, one after the other, and how many seconds each of
/// them has.
const TRIES: [(usize, u64); 5] = [(0, 1), (0, 2), (1, 2), (2, 2), (0, 1)];
/// How long a question has in all.
const SECONDS: u64 = 8;
/// As a part of a second: when to look again for a socket if there is none.
const AGAIN: u64 = 4;

/// How a question ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Told {
    /// The name has these.
    Addresses(Addresses),
    /// It isn't there, or has none of that kind, for so many seconds.
    Nothing(u32),
    /// No server answered, or none that could help.
    Nobody,
    /// Somebody answers who doesn't know the question.
    Strange,
    /// The answer doesn't fit.
    Longer,
}

/// Where a question stands.
#[derive(Clone, Copy, Debug)]
enum Stands {
    /// It is to go to a server, but not before this time.
    Waits(u64),
    /// It went by this socket, and is given this long.
    Went(usize, u64),
    /// It is to go by this socket once more as it is.
    Again(usize),
    /// It is over, and the app hasn't heard of it.
    Over(Told),
}

/// One question of an app.
#[derive(Clone, Copy, Debug)]
pub struct Open {
    /// The app's own count.
    number: u64,
    asks: Question,
    stands: Stands,
    /// Which of [`TRIES`] it is at.
    at: usize,
    /// When it is given up.
    ends: u64,
    strange: u8,
    /// An answer had something missing, and it was asked again for that.
    less: bool,
    /// And because the server wanted its own word.
    again: bool,
}

/// A socket of ours: for one server alone.
#[derive(Clone, Copy, Debug)]
struct Socket {
    /// By which the stack knows it.
    number: u64,
    server: usize,
    /// How many questions may still go by it.
    uses: u8,
    /// Whose question is on it: the app, and which of its own.
    holds: Option<(usize, usize)>,
    /// The number of the question before, whose answer may be late.
    last: Option<u16>,
}

/// What is known of a server, as long as the network is the same.
#[derive(Clone, Copy, Debug)]
struct Server {
    address: Address,
    ours: [u8; 8],
    theirs: Option<Theirs>,
    /// It says our word again each time.
    knows_cookies: bool,
    /// It was seen without that twice, and is not believed to.
    forgets: bool,
    /// It doesn't repeat which letters are large.
    small: bool,
}

/// Who opens sockets, and closes them.
pub trait Sockets {
    /// One for this server's port of names alone: its number. Nothing if there
    /// is none now.
    fn open(&mut self, server: Address) -> Option<u64>;
    /// It is not needed any more.
    fn close(&mut self, number: u64);
}

/// A question that is to be sent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Send {
    /// By this socket.
    pub socket: u64,
    /// To this server.
    pub server: Address,
    /// How many bytes it has.
    pub length: usize,
}

/// The large table: each is nothing at first.
pub type Table = [[Option<Open>; MOST_OPEN]; MOST_APPS];

/// All questions.
pub struct Questions {
    open: &'static mut Table,
    sockets: [Option<Socket>; SOCKETS],
    servers: [Option<Server>; SERVERS],
    /// How often each app has asked.
    asked: [u64; MOST_APPS],
    /// Whose turn it is to have a question sent.
    turn: usize,
    /// Chance: how many numbers were drawn of it.
    secret: Secret,
    drawn: u64,
    /// The counts in a second.
    hz: u64,
    /// How many ended as [`Told::Nobody`].
    pub nobody: u64,
    /// How many were given up as [`Told::Strange`].
    pub strange: u64,
    /// How often a server was found to do with less.
    pub less: u64,
}

impl Questions {
    /// None yet, and no network.
    #[must_use]
    pub fn new(open: &'static mut Table, secret: Secret, drawn: u64, hz: u64) -> Questions {
        Questions {
            open,
            sockets: [None; SOCKETS],
            servers: [None; SERVERS],
            asked: [0; MOST_APPS],
            turn: 0,
            secret,
            drawn,
            hz,
            nobody: 0,
            strange: 0,
            less: 0,
        }
    }

    fn draw(&mut self) -> u64 {
        self.drawn = self.drawn.wrapping_add(1);
        self.secret.of(&[self.drawn])
    }

    fn after(&self, now: u64, seconds: u64) -> u64 {
        now.saturating_add(self.hz.saturating_mul(seconds))
    }

    // --- What an app says. ---

    /// An app asks: the number of its question. Nothing if it has as many open
    /// as it may.
    pub fn look(&mut self, app: usize, name: Name, kind: Kind, now: u64) -> Option<u64> {
        let ends = self.after(now, SECONDS);
        let free = self.open.get_mut(app)?.iter_mut().find(|o| o.is_none())?;
        let number = self.asked.get_mut(app)?;
        *number = number.saturating_add(1);
        *free = Some(Open {
            number: *number,
            asks: Question {
                number: 0,
                name,
                kind,
                large: [0; 4],
                ours: [0; 8],
                theirs: None,
                knows_cookies: false,
            },
            stands: Stands::Waits(now),
            at: 0,
            ends,
            strange: 0,
            less: false,
            again: false,
        });
        Some(*number)
    }

    /// One of its questions that is over, and how it ended.
    #[must_use]
    pub fn is_over(&self, app: usize) -> Option<(u64, Told)> {
        let mut all = self.open.get(app)?.iter().flatten();
        all.find_map(|open| match open.stands {
            Stands::Over(told) => Some((open.number, told)),
            _ => None,
        })
    }

    /// It has heard of this one, which was over, and has room for another.
    pub fn heard(&mut self, app: usize, number: u64) {
        let is = |open: &Open| open.number == number && matches!(open.stands, Stands::Over(_));
        for one in self.open.get_mut(app).into_iter().flatten() {
            if one.as_ref().is_some_and(is) {
                *one = None;
            }
        }
    }

    /// Another instance of this app begins: what the one before asked is
    /// nobody's.
    pub fn forget(&mut self, app: usize) {
        for which in 0..MOST_OPEN {
            self.leaves(app, which);
            if let Some(one) = self.one(app, which) {
                *one = None;
            }
        }
    }

    fn one(&mut self, app: usize, which: usize) -> Option<&mut Option<Open>> {
        self.open.get_mut(app)?.get_mut(which)
    }

    fn open(&mut self, app: usize, which: usize) -> Option<&mut Open> {
        self.one(app, which)?.as_mut()
    }

    /// Its socket is free for another.
    fn leaves(&mut self, app: usize, which: usize) {
        let Some(open) = self.open(app, which) else {
            return;
        };
        let (stands, number) = (open.stands, open.asks.number);
        if let Stands::Went(socket, _) | Stands::Again(socket) = stands {
            if let Some(Some(socket)) = self.sockets.get_mut(socket) {
                (socket.holds, socket.last) = (None, Some(number));
            }
        }
    }

    /// It stands so from now on, and not where it was.
    fn becomes(&mut self, app: usize, which: usize, stands: Stands) {
        self.leaves(app, which);
        if matches!(stands, Stands::Over(Told::Nobody)) {
            self.nobody = self.nobody.saturating_add(1);
        }
        if let Some(open) = self.open(app, which) {
            open.stands = stands;
        }
    }

    // --- What the network says. ---

    /// There is another network with these servers in their order: no socket is
    /// of use any more, and who is asked already is asked anew, in the time
    /// that it has left. The sockets are closed when others are opened, but
    /// not if the stack has ended and took them with it.
    pub fn network(&mut self, servers: [Option<Address>; SERVERS], ended: bool, now: u64) {
        if ended {
            self.sockets = [None; SOCKETS];
        }
        for socket in self.sockets.iter_mut().flatten() {
            (socket.uses, socket.holds) = (0, None);
        }
        self.servers = [None; SERVERS];
        let mut free = 0usize;
        for address in servers.into_iter().flatten() {
            let ours = self.draw().to_le_bytes();
            if let Some(to) = self.servers.get_mut(free) {
                *to = Some(Server {
                    address,
                    ours,
                    theirs: None,
                    knows_cookies: false,
                    forgets: false,
                    small: false,
                });
                free = free.saturating_add(1);
            }
        }
        for open in self.open.iter_mut().flatten().flatten() {
            // One that is over and that the app hasn't heard of is as the
            // network before had it, whose names may have been others.
            open.stands = match open.stands {
                Stands::Over(_) if now >= open.ends => Stands::Over(Told::Nobody),
                _ => Stands::Waits(now),
            };
            (open.at, open.less, open.again) = (0, false, false);
            // It gets another number and another port: who guessed those
            // before has nothing of it.
            open.strange = 0;
        }
    }

    /// The server that this try goes to, of those that there are.
    fn server(&self, at: usize) -> Option<usize> {
        let many = self.servers.iter().flatten().count();
        let (nth, _) = TRIES.get(at)?;
        nth.checked_rem(many)
    }

    /// This came by this socket, from its server.
    pub fn came(&mut self, socket: u64, message: &[u8], now: u64) {
        let Some((n, app, which)) = self.holds(socket) else {
            return;
        };
        let mut sockets = self.sockets.iter().flatten();
        let last = sockets.find(|s| s.number == socket).and_then(|s| s.last);
        let Some(open) = self.open(app, which) else {
            return;
        };
        let (at, has_less) = (open.at, open.less);
        let (less, answer) = match open.asks.read(message) {
            Came::Strange => {
                let number = message.first_chunk().copied().map(u16::from_be_bytes);
                if number.is_some() && number == last {
                    return;
                }
                open.strange = open.strange.saturating_add(1);
                if open.strange >= MOST_STRANGE {
                    self.strange = self.strange.saturating_add(1);
                    self.becomes(app, which, Stands::Over(Told::Strange));
                }
                return;
            }
            Came::Less(less, answer) => (Some(less), answer),
            Came::Is(answer) => (None, answer),
        };
        let Some(Some(server)) = self.servers.get_mut(n) else {
            return;
        };
        if let Some(Less { letters, cookie }) = less {
            let known = !letters || server.small;
            // A cookie isn't asked for of whom is known to forget.
            if !(known && !cookie) {
                if !has_less {
                    // Once more, by another socket and with another number: who
                    // only guessed has to do so again.
                    if let Some(open) = self.open(app, which) {
                        open.less = true;
                    }
                    self.becomes(app, which, Stands::Waits(now));
                    return;
                }
                server.small |= letters;
                if cookie {
                    (server.knows_cookies, server.forgets) = (false, true);
                }
                self.less = self.less.saturating_add(1);
            }
        }
        self.says(app, which, (n, at), answer, now);
    }

    /// The server of this try has answered so.
    fn says(
        &mut self,
        app: usize,
        which: usize,
        (n, at): (usize, usize),
        answer: Answer,
        now: u64,
    ) {
        if let (Some(theirs), Some(Some(server))) = (answer.theirs, self.servers.get_mut(n)) {
            server.theirs = Some(theirs);
            server.knows_cookies = !server.forgets;
        }
        let told = match answer.says {
            Says::Addresses(all) => Told::Addresses(all),
            Says::Nothing(seconds) => Told::Nothing(seconds),
            Says::Cut => Told::Longer,
            Says::Again if self.open(app, which).is_some_and(|open| !open.again) => {
                if let Some(open) = self.open(app, which) {
                    open.again = true;
                }
                return self.becomes(app, which, Stands::Waits(now));
            }
            Says::No | Says::Again => return self.goes_on(app, which, (n, at), now),
        };
        self.becomes(app, which, Stands::Over(told));
    }

    /// The server of this try can't help: on to one that wasn't asked yet.
    fn goes_on(&mut self, app: usize, which: usize, (n, at): (usize, usize), now: u64) {
        let mut later = at.saturating_add(1)..TRIES.len();
        let stands = match later.find(|at| self.server(*at).is_some_and(|other| other > n)) {
            Some(next) => {
                if let Some(open) = self.open(app, which) {
                    open.at = next;
                }
                Stands::Waits(now)
            }
            None => Stands::Over(Told::Nobody),
        };
        self.becomes(app, which, stands);
    }

    /// Somebody says that the server of this socket can't be reached.
    pub fn unreachable(&mut self, socket: u64, now: u64) {
        if let Some((n, app, which)) = self.holds(socket) {
            let at = self.open(app, which).map_or(0, |open| open.at);
            self.goes_on(app, which, (n, at), now);
        }
    }

    /// Whose question is on this socket, and to which server it is.
    fn holds(&self, socket: u64) -> Option<(usize, usize, usize)> {
        let mut all = self.sockets.iter().flatten();
        let socket = all.find(|s| s.number == socket)?;
        let (app, which) = socket.holds?;
        Some((socket.server, app, which))
    }

    // --- What is to be done. ---

    /// What is over by now, or to be asked again.
    pub fn is_late(&mut self, now: u64) {
        for (app, which) in all() {
            let Some(open) = self.open(app, which) else {
                continue;
            };
            if matches!(open.stands, Stands::Over(_)) {
                continue;
            }
            if now >= open.ends {
                self.becomes(app, which, Stands::Over(Told::Nobody));
                continue;
            }
            let Stands::Went(socket, until) = open.stands else {
                continue;
            };
            if now >= until {
                open.at = open.at.saturating_add(1);
                let (was, is) = (open.at.saturating_sub(1), open.at);
                if is >= TRIES.len() {
                    self.becomes(app, which, Stands::Over(Told::Nobody));
                    continue;
                }
                if self.server(was) == self.server(is) {
                    // The same question, as who repeats it with another number
                    // gives somebody who guesses two to hit.
                    if let Some(open) = self.open(app, which) {
                        open.stands = Stands::Again(socket);
                    }
                    continue;
                }
                self.becomes(app, which, Stands::Waits(now));
            }
        }
    }

    /// The next that is to be sent, written there. Nothing if there is none
    /// now.
    pub fn send<S: Sockets>(
        &mut self,
        to: &mut [u8; MOST_QUESTION],
        sockets: &mut S,
        now: u64,
    ) -> Option<Send> {
        for turn in 0..MOST_APPS {
            let app = self.turn.saturating_add(turn).checked_rem(MOST_APPS)?;
            for which in 0..MOST_OPEN {
                let sent = self.sends(app, which, sockets, now, to);
                if sent.is_some() {
                    self.turn = app.saturating_add(1);
                    return sent;
                }
            }
        }
        None
    }

    fn sends<S: Sockets>(
        &mut self,
        app: usize,
        which: usize,
        sockets: &mut S,
        now: u64,
        to: &mut [u8; MOST_QUESTION],
    ) -> Option<Send> {
        let open = *self.open(app, which)?;
        let (_, seconds) = TRIES.get(open.at)?;
        let until = self.after(now, *seconds);
        let n = self.server(open.at);
        let (socket, asks) = match open.stands {
            Stands::Again(socket) => (socket, open.asks),
            Stands::Waits(from) if now >= from => {
                let n = n.filter(|n| self.servers.get(*n).is_some());
                let Some(socket) = n.and_then(|n| self.socket(n, sockets)) else {
                    let later = self.hz.checked_div(AGAIN).unwrap_or(0);
                    let stands = Stands::Waits(now.saturating_add(later.max(1)));
                    self.becomes(app, which, stands);
                    return None;
                };
                let [number, _, _, _, _, _, _, _] = self.draw().to_le_bytes();
                let [low, ..] = self.draw().to_le_bytes();
                let server = (*self.servers.get(n?)?)?;
                let asks = Question {
                    number: u16::from_le_bytes([number, low]),
                    large: [(); 4].map(|()| self.draw()),
                    ours: server.ours,
                    theirs: server.theirs,
                    knows_cookies: server.knows_cookies,
                    ..open.asks
                };
                (socket, asks)
            }
            _ => return None,
        };
        let length = asks.write(to)?;
        let (server, number) = {
            let its = self.sockets.get_mut(socket)?.as_mut()?;
            its.holds = Some((app, which));
            (its.server, its.number)
        };
        let open = self.open(app, which)?;
        (open.asks, open.stands) = (asks, Stands::Went(socket, until));
        let server = (*self.servers.get(server)?)?.address;
        Some(Send {
            socket: number,
            server,
            length,
        })
    }

    /// A socket for this server that has no question, drawn by chance.
    fn socket<S: Sockets>(&mut self, server: usize, sockets: &mut S) -> Option<usize> {
        // Those that are used up go first.
        for place in &mut self.sockets {
            if let Some(old) = place.filter(|s| s.uses == 0 && s.holds.is_none()) {
                sockets.close(old.number);
                *place = None;
            }
        }
        let address = (*self.servers.get(server)?)?.address;
        let is = |s: &Option<Socket>| s.is_some_and(|s| s.server == server && s.holds.is_none());
        while self.sockets.iter().filter(|s| is(s)).count() < FREE {
            let place = match self.sockets.iter().position(Option::is_none) {
                Some(place) => place,
                // One that waits for another server's questions.
                None => {
                    let other = |s: &Option<Socket>| s.is_some_and(|s| s.holds.is_none());
                    let other = |s| other(s) && !is(s);
                    let Some(other) = self.sockets.iter().position(other) else {
                        break;
                    };
                    let old = self.sockets.get_mut(other)?.take()?;
                    sockets.close(old.number);
                    other
                }
            };
            let Some(number) = sockets.open(address) else {
                break;
            };
            *self.sockets.get_mut(place)? = Some(Socket {
                number,
                server,
                uses: USES,
                holds: None,
                last: None,
            });
        }
        let many = self.sockets.iter().filter(|s| is(s)).count();
        let nth = self.draw().checked_rem(u64::try_from(many).ok()?)?;
        let mut free = self.sockets.iter().enumerate().filter(|(_, s)| is(s));
        let (place, _) = free.nth(usize::try_from(nth).ok()?)?;
        let socket = self.sockets.get_mut(place)?.as_mut()?;
        socket.uses = socket.uses.saturating_sub(1);
        Some(place)
    }

    /// When there is something to do next if nothing comes. While nothing can
    /// be sent, that is only when one has had its time.
    #[must_use]
    pub fn next(&self, can_send: bool) -> u64 {
        let all = self.open.iter().flatten().flatten();
        let when = all.filter_map(|open| match open.stands {
            Stands::Waits(at) | Stands::Went(_, at) if can_send => Some(at.min(open.ends)),
            Stands::Again(_) if can_send => Some(0),
            Stands::Waits(_) | Stands::Went(..) | Stands::Again(_) => Some(open.ends),
            Stands::Over(_) => None,
        });
        when.min().unwrap_or(u64::MAX)
    }
}

/// Every place of the table.
fn all() -> impl Iterator<Item = (usize, usize)> {
    (0..MOST_APPS).flat_map(|app| (0..MOST_OPEN).map(move |which| (app, which)))
}
