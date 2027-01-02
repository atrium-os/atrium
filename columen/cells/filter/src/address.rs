//! Addresses, and what kind of place each is
//! (docs/spec/columen-network-filter.md §4).

/// An address of either kind. One of IPv4 is kept as `::ffff:a.b.c.d`, which
/// no packet of IPv6 may have in it, so the two are never mixed up.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Address(pub u128);

/// What an IPv4 address has before it.
const FOUR: u128 = 0xffff << 32;

/// A part of all addresses: those that agree with one in so many bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Prefix {
    first: u128,
    bits: u32,
}

/// The bits that a prefix of this length looks at.
const fn mask(bits: u32) -> u128 {
    match u128::MAX.checked_shr(bits) {
        Some(rest) => !rest,
        None => u128::MAX,
    }
}

impl Address {
    /// One of IPv4.
    #[must_use]
    pub fn four(bytes: [u8; 4]) -> Address {
        Address(FOUR | u128::from(u32::from_be_bytes(bytes)))
    }

    /// The bytes of one of IPv4.
    #[must_use]
    pub fn as_four(self) -> Option<[u8; 4]> {
        let Address(all) = self;
        let low = u32::try_from(all & u128::from(u32::MAX)).ok()?;
        self.is_four().then_some(low.to_be_bytes())
    }

    /// Of a packet of IPv6.
    #[must_use]
    pub const fn six(bytes: [u8; 16]) -> Address {
        Address(u128::from_be_bytes(bytes))
    }

    /// Whether it is one of IPv4.
    #[must_use]
    pub const fn is_four(self) -> bool {
        self.0 >> 32 == FOUR >> 32
    }

    /// The IPv4 address that one of IPv6 has in it, which somebody on the
    /// way takes out and sends the packet to.
    #[must_use]
    pub const fn inner(self) -> Option<Address> {
        let low = if NAT64.has(self) {
            self.0
        } else if SIX_TO_FOUR.has(self) {
            self.0 >> 80
        } else {
            return None;
        };
        Some(Address(FOUR | (low & 0xffff_ffff)))
    }

    /// Whether nobody may be there for a stack: nobody, this machine, a
    /// group, or all.
    #[must_use]
    pub fn is_nobody(self) -> bool {
        let is = |a: Address| NOBODY.iter().any(|p| p.has(a));
        is(self) || self.inner().is_some_and(is)
    }

    /// Whether it is private by its nature, in whatever network we are.
    #[must_use]
    pub fn is_private(self) -> bool {
        let is = |a: Address| PRIVATE.iter().any(|p| p.has(a));
        is(self) || self.inner().is_some_and(is)
    }
}

impl Prefix {
    /// The prefix of so many bits that this address is in. An IPv4 one is
    /// counted in the 32 bits that it has.
    #[must_use]
    pub const fn of(address: Address, bits: u32) -> Option<Prefix> {
        let bits = if address.is_four() {
            if bits > 32 {
                return None;
            }
            bits.saturating_add(96)
        } else {
            bits
        };
        if bits > 128 {
            return None;
        }
        Some(Prefix {
            first: address.0 & mask(bits),
            bits,
        })
    }

    const fn six(first: u128, bits: u32) -> Prefix {
        Prefix { first, bits }
    }

    const fn four(a: u128, b: u128, bits: u32) -> Prefix {
        let first = FOUR | a << 24 | b << 16;
        Prefix {
            first,
            bits: bits.saturating_add(96),
        }
    }

    /// Whether this address is in it.
    #[must_use]
    pub const fn has(self, address: Address) -> bool {
        address.0 & mask(self.bits) == self.first
    }

    /// How many bits it has of the 32 or 128.
    #[must_use]
    pub const fn bits(self) -> u32 {
        if self.is_four() {
            self.bits.saturating_sub(96)
        } else {
            self.bits
        }
    }

    /// Its first address.
    #[must_use]
    pub const fn first(self) -> Address {
        Address(self.first)
    }

    /// Whether it is one of IPv4.
    #[must_use]
    pub const fn is_four(self) -> bool {
        self.bits >= 96 && Address(self.first).is_four()
    }

    /// Whether the address means all of this IPv4 network at once: its last,
    /// and its first, which was that once.
    #[must_use]
    pub const fn is_all(self, address: Address) -> bool {
        let rest = !mask(self.bits);
        let host = address.0 & rest;
        // Two addresses or one leave no room for such a one.
        self.is_four() && self.bits < 127 && self.has(address) && (host == rest || host == 0)
    }
}

/// Translated to IPv4 on the way, by what it ends with.
const NAT64: Prefix = Prefix::six(0x0064_ff9b << 96, 96);
/// An IPv4 address, and then whatever its owner likes.
const SIX_TO_FOUR: Prefix = Prefix::six(0x2002 << 112, 16);

/// See [`Address::is_nobody`].
const NOBODY: [Prefix; 6] = [
    Prefix::four(0, 0, 8),
    Prefix::four(127, 0, 8),
    // Groups, and with the next one 255.255.255.255.
    Prefix::four(224, 0, 4),
    Prefix::four(240, 0, 4),
    // Nought, this host, and IPv4 addresses written an old way.
    Prefix::six(0, 96),
    Prefix::six(0xff << 120, 8),
];

/// See [`Address::is_private`].
const PRIVATE: [Prefix; 8] = [
    Prefix::four(10, 0, 8),
    Prefix::four(172, 16, 12),
    Prefix::four(192, 168, 16),
    Prefix::four(169, 254, 16),
    Prefix::four(100, 64, 10),
    Prefix::six(0xfc << 120, 7),
    Prefix::six(0xfe80 << 112, 10),
    // Translated to IPv4 in a way that only that network knows.
    Prefix::six(0x0064_ff9b_0001 << 80, 48),
];
