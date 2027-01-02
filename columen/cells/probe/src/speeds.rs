//! How many datagrams go and come in a second through stack, filter and
//! driver (docs/spec/columen-tcp.md §9), in place of the app `plain` if the
//! boot test is built with `COLUMEN_SPEEDS`.

use columen_filter::address::Address;
use columen_filter::packet::Kind as What;
use columen_net::{Give, Wakes, SLOT};
use columen_rt::arch::own::counter;
use columen_rt::cap::{CNode, Cap, Kernel, Notification};
use columen_rt::ipc;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_stack::client::{Backs, Stack};
use columen_stack::datagrams::{Head, HEAD, LONGEST};
use columen_stack::work::Done;
use columen_supervisor::trial::packets::{ASK, DISCARD, FAR, STREAM};

/// How many slots are for what comes, and as many after them for what goes.
const WAYS: u8 = 8;
/// Where the notification comes.
const INSIDE: u32 = 1;
/// How many it has asked for at most and not got, and by how many at a time.
const AHEAD: u64 = 32;
const MORE: u8 = 16;

/// What goes on for a second.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// As many of the longest as go.
    Out,
    /// As many of the longest as come, if each sixteen ask for more.
    In,
    /// One after the other, there and back.
    Turns,
}

/// An app.
pub struct Speeds<'a, G: Gate> {
    k: Kernel<'a, G>,
    stack: Stack,
    shared: Mapped,
    bell: Cap<Notification>,
    /// See [`columen_stack::client::Begun`].
    pub epoch: u64,
    socket: u64,
    given: u32,
    /// How many calls it took.
    pub calls: u64,
}

impl<'a, G: Gate> Speeds<'a, G> {
    /// By this way, if there is a stack and a network by now.
    pub fn new(
        k: Kernel<'a, G>,
        way: Service,
        shared: Mapped,
        cnode: Cap<CNode>,
    ) -> Option<Speeds<'a, G>> {
        let stack = Stack(way);
        let _ = cnode.delete(&k, INSIDE);
        let into = columen_abi::SlotAddr::within(cnode.slot().index(), INSIDE)?;
        let (begun, bell) = stack.begin(&k, into, counter()).ok()?;
        stack.about(&k, counter()).ok()?.four?;
        let opened = stack.open(&k, begun.epoch, (What::Udp, None), counter());
        let (socket, _) = opened.ok()?;
        Some(Speeds {
            k,
            stack,
            shared,
            bell,
            epoch: begun.epoch,
            socket,
            given: 0,
            calls: 0,
        })
    }

    /// Do that until then: how many went or came. Nothing if the stack ended,
    /// or said what it should not.
    pub fn goes(&mut self, way: Way, until: u64, pause: u64) -> Option<u64> {
        let (port, long) = match way {
            Way::Out => (DISCARD, u16::try_from(LONGEST).ok()?),
            _ => (STREAM, 20),
        };
        let asks = if way == Way::In { MORE } else { 1 };
        let length = long.checked_add(u16::try_from(HEAD).ok()?)?;
        for slot in WAYS..WAYS.saturating_mul(2) {
            self.write(slot, port, asks)?;
        }
        let (mut count, mut asked, mut heard) = (0u64, 0u64, counter());
        loop {
            let now = counter();
            if now >= until {
                return Some(count);
            }
            if now.saturating_sub(heard) >= pause {
                // Some were lost.
                (asked, heard) = (count, now);
            }
            let mut gives = [(0, Give::Fill); 16];
            let mut many = 0usize;
            for slot in 0..WAYS.saturating_mul(2) {
                if self.given & bit(slot) != 0 {
                    continue;
                }
                let what = if slot < WAYS {
                    Give::Fill
                } else {
                    let ahead = asked.saturating_sub(count);
                    let wants = match way {
                        Way::Out => true,
                        Way::In => ahead.saturating_add(MORE.into()) <= AHEAD,
                        Way::Turns => ahead == 0,
                    };
                    if !wants {
                        continue;
                    }
                    asked = asked.saturating_add(asks.into());
                    Give::Send(length)
                };
                *gives.get_mut(many)? = (slot, what);
                many = many.saturating_add(1);
            }
            let gives = gives.get(..many)?;
            let wakes = Wakes {
                filled: true,
                sent: way == Way::Out,
            };
            let what = (self.epoch, wakes);
            let backs = self.stack.exchange(&self.k, what, gives, counter());
            let backs: Backs = backs.ok()?;
            self.calls = self.calls.saturating_add(1);
            for (slot, _) in gives {
                self.given |= bit(*slot);
            }
            let before = count;
            for (slot, how) in backs.iter() {
                self.given &= !bit(slot);
                let counts = match how {
                    Done::Sent => way == Way::Out,
                    Done::Filled(_) => way != Way::Out,
                    _ => return None,
                };
                count = count.saturating_add(counts.into());
            }
            if count != before {
                heard = counter();
            } else if many == 0 || way != Way::Out {
                let _ = ipc::wait(&self.k, self.bell, until.min(now.saturating_add(pause)));
            }
        }
    }

    fn write(&self, slot: u8, port: u16, asks: u8) -> Option<()> {
        let [a, b, c, d] = FAR;
        let head = Head {
            socket: self.socket,
            other: Address::four([a, b, c, d]),
            port,
            lost: 0,
        };
        let mut all = [0u8; HEAD + 20];
        let (before, inside) = all.split_at_mut_checked(HEAD)?;
        before.copy_from_slice(&head.bytes());
        *inside.first_mut()? = ASK;
        *inside.get_mut(1)? = asks;
        let at = usize::from(slot).saturating_mul(usize::try_from(SLOT).ok()?);
        self.shared.write_bytes(at, &all)
    }
}

fn bit(slot: u8) -> u32 {
    1u32.checked_shl(slot.into()).unwrap_or(0)
}
