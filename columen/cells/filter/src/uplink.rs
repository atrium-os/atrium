//! What the uplink tells of the network, and how much of it is believed
//! (docs/spec/columen-network-filter.md §6).

use crate::address::{Address, Prefix};
use crate::judge::{Own, MOST_OWN};
use crate::rounds::LONGEST;

/// How many routers it can tell of.
pub const MOST_ROUTERS: usize = 2;
/// How many neighbours.
pub const MOST_NEIGHBOURS: usize = 64;

/// Every network with IPv6 in it takes packets of that length.
const SHORTEST: u16 = 1280;

/// What it says of a network that is as it should be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Told {
    own: [Option<Own>; MOST_OWN],
    routers: [Option<Address>; MOST_ROUTERS],
    neighbours: [Option<(Address, [u8; 6])>; MOST_NEIGHBOURS],
    /// Who knows names, which is not looked at here: a lane is told.
    names: [[u8; 4]; 3],
    longest: u16,
}

/// Why it is not believed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Not {
    /// An address that can't be a machine's, or is there already.
    Address,
    /// A network so large that it takes in who isn't in it, or too small.
    Size,
    /// It is not in any network of ours.
    Elsewhere,
    /// Of a hardware address: a group, or nought.
    Hardware,
    /// There is no room.
    Full,
}

/// Put it in the first empty place.
fn put<T>(places: &mut [Option<T>], what: T) -> Result<(), Not> {
    let place = places.iter_mut().find(|place| place.is_none());
    *place.ok_or(Not::Full)? = Some(what);
    Ok(())
}

impl Told {
    /// Nothing yet.
    pub const NOTHING: Told = Told {
        own: [None; MOST_OWN],
        routers: [None; MOST_ROUTERS],
        neighbours: [None; MOST_NEIGHBOURS],
        names: [[0; 4]; 3],
        longest: LONGEST,
    };

    /// Our addresses.
    #[must_use]
    pub const fn own(&self) -> &[Option<Own>; MOST_OWN] {
        &self.own
    }

    fn is_own(&self, address: Address) -> bool {
        let mut own = self.own.iter().flatten();
        own.any(|own| own.address == address)
    }

    /// Whether we can reach a machine there without a router.
    fn is_near(&self, address: Address) -> bool {
        let mut own = self.own.iter().flatten();
        own.any(|own| own.near.has(address) && !own.near.is_all(address))
    }

    /// This address is ours, in a network of so many bits, and of IPv6 the
    /// lane's alone.
    ///
    /// # Errors
    /// Why not. Nothing is changed then.
    pub fn address(&mut self, address: Address, bits: u32, lane: Option<u8>) -> Result<(), Not> {
        let four = address.is_four();
        if address.is_nobody() || address.inner().is_some() || self.is_own(address) {
            return Err(Not::Address);
        }
        // Of IPv4 there is one, and of IPv6 each lane has its own.
        let mut own = self.own.iter().flatten();
        if four != lane.is_none() || four && own.any(|own| own.address.is_four()) {
            return Err(Not::Address);
        }
        let sizes = if four { 8..=30 } else { 32..=64 };
        let near = Prefix::of(address, bits).filter(|_| sizes.contains(&bits));
        let near = near.ok_or(Not::Size)?;
        if near.is_all(address) {
            return Err(Not::Address);
        }
        let own = Own {
            address,
            near,
            lane,
        };
        put(&mut self.own, own)
    }

    /// Somebody that we may reach directly.
    fn machine(&self, address: Address) -> Result<(), Not> {
        if address.is_nobody() || self.is_own(address) {
            return Err(Not::Address);
        }
        if self.is_near(address) {
            Ok(())
        } else {
            Err(Not::Elsewhere)
        }
    }

    /// This one passes on what is for elsewhere. The first of each kind of
    /// address is asked.
    ///
    /// # Errors
    /// Why not. Nothing is changed then.
    pub fn router(&mut self, address: Address) -> Result<(), Not> {
        self.machine(address)?;
        put(&mut self.routers, address)
    }

    /// Whoever has this address has this hardware address, from now on.
    ///
    /// # Errors
    /// Why not. Nothing is changed then.
    pub fn neighbour(&mut self, address: Address, hardware: [u8; 6]) -> Result<(), Not> {
        self.machine(address)?;
        let [first, ..] = hardware;
        if first & 1 != 0 || hardware == [0; 6] {
            return Err(Not::Hardware);
        }
        let mut known = self.neighbours.iter_mut().flatten();
        if let Some((_, old)) = known.find(|(is, _)| *is == address) {
            *old = hardware;
            return Ok(());
        }
        put(&mut self.neighbours, (address, hardware))
    }

    /// These know names, by IPv4. One that is nought is none.
    ///
    /// # Errors
    /// Why not. Nothing is changed then.
    pub fn names(&mut self, names: [[u8; 4]; 3]) -> Result<(), Not> {
        let bad = |name: &[u8; 4]| {
            let address = Address::four(*name);
            *name != [0; 4] && (address.is_nobody() || self.is_own(address))
        };
        if names.iter().any(bad) {
            return Err(Not::Address);
        }
        self.names = names;
        Ok(())
    }

    /// No packet here may be longer than that.
    ///
    /// # Errors
    /// Why not. Nothing is changed then.
    pub fn longest(&mut self, longest: u16) -> Result<(), Not> {
        if !(SHORTEST..=LONGEST).contains(&longest) {
            return Err(Not::Size);
        }
        self.longest = longest;
        Ok(())
    }

    /// Who knows names, and the longest packet: for the lanes.
    #[must_use]
    pub const fn for_lanes(&self) -> ([[u8; 4]; 3], u16) {
        (self.names, self.longest)
    }

    /// Nobody has this address any more, if it was a neighbour's.
    pub fn gone(&mut self, address: Address) {
        for known in &mut self.neighbours {
            *known = known.filter(|(is, _)| *is != address);
        }
    }

    /// Who is next on the way there: itself, or the router.
    #[must_use]
    pub fn hop(&self, to: Address) -> Option<Address> {
        if self.is_near(to) {
            return Some(to);
        }
        let mut routers = self.routers.iter().flatten();
        let router = routers.find(|router| router.is_four() == to.is_four());
        router.copied()
    }

    /// The hardware address of this neighbour if it is known, and in which
    /// place.
    #[must_use]
    pub fn card(&self, address: Address) -> Option<(usize, [u8; 6])> {
        let mut known = self.neighbours.iter().enumerate();
        known.find_map(|(place, known)| {
            let (is, hardware) = (*known)?;
            (is == address).then_some((place, hardware))
        })
    }

    /// The neighbour in this place.
    #[must_use]
    pub fn neighbour_at(&self, place: usize) -> Option<Address> {
        let known = (*self.neighbours.get(place)?)?;
        Some(known.0)
    }

    /// Our address of IPv4, and how many bits of it are the network's.
    #[must_use]
    pub fn four(&self) -> Option<(Address, u32)> {
        let mut own = self.own.iter().flatten();
        let own = own.find(|own| own.address.is_four())?;
        Some((own.address, own.near.bits()))
    }

    /// The router for IPv4.
    #[must_use]
    pub fn four_router(&self) -> Option<Address> {
        let mut routers = self.routers.iter().flatten();
        routers.find(|router| router.is_four()).copied()
    }

    /// Words by which to know the network that we are in by IPv4: its
    /// prefix, and its router.
    #[must_use]
    pub fn network(&self) -> [u64; 4] {
        let low = |Address(a): Address| u64::try_from(a & 0xffff_ffff).unwrap_or(0);
        let mut own = self.own.iter().flatten();
        let own = own.find(|own| own.address.is_four());
        let router = self.four_router();
        [
            own.map_or(0, |own| low(own.near.first())),
            own.map_or(0, |own| own.near.bits().into()),
            router.map_or(0, low),
            0,
        ]
    }
}
