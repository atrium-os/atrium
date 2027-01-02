//! The program that finds out who the machine is in a network
//! (docs/spec/columen-uplink.md): it has the filter's lane for frames, and
//! tells the filter what it found.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::{Access, SlotAddr, FOREVER};
    use columen_filter::address::Address;
    use columen_filter::calls::Fact;
    use columen_filter::client::{Filter, No, Seen};
    use columen_filter::rounds::{Done, BEFORE, LONGEST};
    use columen_log::calls::Severity;
    use columen_log::client::Says;
    use columen_log::owes::Owes;
    use columen_net::{Give, Wakes, SLOT};
    use columen_rt::arch::own::{counter, stop, TrapPage};
    use columen_rt::cap::{CNode, Cap, Endpoint, Kernel, Notification};
    use columen_rt::cell_entry;
    use columen_rt::ipc::{self, Message};
    use columen_rt::memory::Untypeds;
    use columen_rt::record::Given;
    use columen_rt::secret::Secret;
    use columen_rt::slots::Slots;
    use columen_rt::start::{Mapped, Service, Shared, Started, With};
    use columen_supervisor::calls::{HEARD, READY};
    use columen_uplink::calls::{TO_FILTER, TO_LOG};
    use columen_uplink::dhcp::Grant;
    use columen_uplink::uplink::{Say, Uplink};
    use columen_uplink::{Four, Hardware, NOBODY, SECOND};

    cell_entry!(main);

    /// A panic is a fault of this program's, which the supervisor hears of.
    /// The filter goes on with what it was told, and tells it to the next.
    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    type Own<'a> = Kernel<'a, TrapPage>;

    /// How many slots are for frames that come, and as many after them for
    /// those that go.
    const WAYS: u8 = 8;
    const MANY: usize = 8;
    /// Where the filter's notification comes, in a CNode for it alone: the
    /// first slot is the kernel's.
    const INSIDE: u32 = 1;
    const INSIDE_BITS: u8 = 2;
    /// The longest that came in, whole.
    const FRAME: usize = 1514;
    /// How long until the filter is asked again if nothing happens, as the
    /// driver doesn't ring for a cable, in milliseconds.
    const LOOKS: u64 = 5_000;
    /// How long until a filter is looked for again.
    const AGAIN: u64 = 200;
    /// The filter believes a network for a day at most, so it is told more
    /// often that it lasts.
    const TELLS: u64 = 3_600 * SECOND;
    /// How long the log may take, as a part of a second.
    const LOGS: u64 = 10;
    /// How long after one that didn't arrive it is said again: later than the
    /// log is left alone for.
    const LATER: u64 = 6 * SECOND;
    /// How many texts there are for it.
    const TEXTS: usize = 6;

    fn main(started: Started) -> ! {
        let _ = serve(&started);
        stop()
    }

    /// The time in milliseconds since this instance began.
    #[derive(Clone, Copy)]
    struct Clock {
        began: u64,
        hz: u64,
    }

    impl Clock {
        fn now(&self) -> u64 {
            let count = counter().saturating_sub(self.began);
            let whole = count.checked_div(self.hz).unwrap_or(0);
            let part = count.checked_rem(self.hz).unwrap_or(0);
            let part = part.saturating_mul(SECOND).checked_div(self.hz);
            let whole = whole.saturating_mul(SECOND);
            whole.saturating_add(part.unwrap_or(0))
        }

        /// What the counter says then, or a little later.
        fn count(&self, at: u64) -> u64 {
            let (whole, part) = (at / SECOND, at % SECOND);
            let part = part.saturating_mul(self.hz).div_ceil(SECOND);
            let count = whole.saturating_mul(self.hz).saturating_add(part);
            self.began.saturating_add(count)
        }
    }

    /// The filter ended, and with it all that it was told and given.
    struct Ended;

    struct Whole<'a> {
        k: Own<'a>,
        clock: Clock,
        filter: Filter,
        shared: Mapped,
        cnode: Cap<CNode>,
        secret: Secret,
        uplink: Option<(Hardware, Uplink)>,
        says: Says,
        owes: Owes<TEXTS>,
        /// What this filter was told of the network.
        told: Option<(Four, u8, Option<Four>)>,
        /// A bit for each slot that the filter has.
        given: u32,
        /// How long the frame is in each slot for those that go, until it is
        /// given.
        goes: [Option<u16>; MANY],
        /// How many frames the filter did not let out.
        refused: u64,
    }

    /// Nothing if it was not given what it needs; else for ever.
    fn serve(started: &Started) -> Option<()> {
        let k = Kernel::new(&started.gate).with(started.buffer);
        let record = &started.record;
        let mut slots: Slots<1> = Slots::of_record(record)?;
        let memory: Untypeds = Untypeds::of_record(record, Given::Memory)?;
        let parent: Cap<Endpoint> = Cap::at(record.given(Given::Parent)?.0);
        let secret = Secret::of_record(record)?;
        let filter = Filter(Service::of_record(record, TO_FILTER)?);
        let cnode = memory.make(&k, &mut slots, INSIDE_BITS).ok()?;
        let nobody: Cap<Notification> = memory.make(&k, &mut slots, 0).ok()?;
        let shared = Shared::of_record(record, With::Service(TO_FILTER))?;
        let mut space = started.own_space()?;
        let (frame, bits) = (shared.frame, shared.bits);
        let shared = space.map(&memory, &mut slots, frame, bits, Access::Write);
        let answer = ipc::call(&k, parent, &Message::empty(READY), FOREVER).ok()?;
        let [_, hz, ..] = answer.first;
        if answer.label != HEARD || hz == 0 {
            return None;
        }
        let log = Service::of_record(record, TO_LOG).map(|log| Service {
            patience: hz.checked_div(LOGS).unwrap_or(0),
            ..log
        });
        let began = counter();
        let mut whole = Whole {
            k,
            clock: Clock { began, hz },
            filter,
            shared: shared.ok()?,
            cnode,
            secret,
            uplink: None,
            says: Says::new(log, None),
            owes: Owes::new(),
            told: None,
            given: 0,
            goes: [None; MANY],
            refused: 0,
        };
        loop {
            // It ends with the filter, and then looks for the next one.
            let Ended = whole.with_one().err()?;
            let _ = whole.says_to_log();
            let at = whole.clock.now().saturating_add(AGAIN);
            let _ = ipc::wait(&whole.k, nobody, whole.clock.count(at));
        }
    }

    fn bit(slot: u8) -> u32 {
        1u32.checked_shl(slot.into()).unwrap_or(0)
    }

    /// Where a slot begins.
    fn start_of(slot: u8) -> Option<usize> {
        usize::from(slot).checked_mul(usize::try_from(SLOT).ok()?)
    }

    fn four(address: Address) -> Option<Four> {
        let Address(all) = address;
        let low = u32::try_from(all & u128::from(u32::MAX)).ok()?;
        address.is_four().then_some(low.to_be_bytes())
    }

    impl Whole<'_> {
        fn log(&mut self, severity: Severity, code: u64, text: &'static str) {
            self.owes.owes(((severity, code), text));
        }

        /// What waits for the log, and when there is more to say to it.
        fn says_to_log(&mut self) -> Option<u64> {
            let (now, k, says) = (self.clock.now(), &self.k, &mut self.says);
            self.owes
                .says(now, LATER, |(what, text)| says.say(k, counter, *what, text));
            self.owes.next()
        }

        /// What an answer that is none means: if the filter is there and
        /// doesn't do what it should, it is begun anew as well, after a wait.
        fn ended(&mut self, no: No) -> Ended {
            if let No::Refused | No::Answer(_) = no {
                let text = "the filter refused a call";
                self.log(Severity::Warning, 0, text);
            }
            Ended
        }

        /// Go on with the filter that is there, until it ends.
        fn with_one(&mut self) -> Result<(), Ended> {
            (self.told, self.given, self.goes) = (None, 0, [None; MANY]);
            // What was there is of the filter before.
            let _ = self.cnode.delete(&self.k, INSIDE);
            let into = SlotAddr::within(self.cnode.slot().index(), INSIDE).ok_or(Ended)?;
            let begun = self.filter.begin(&self.k, into, counter());
            let (begun, bell) = begun.map_err(|no| self.ended(no))?;
            let old = self.filter.told(&self.k, counter());
            let old = old.map_err(|no| self.ended(no))?;
            if let Some((_, uplink)) = &mut self.uplink {
                uplink.another_filter(self.clock.now());
            }
            let mut tells = self.clock.now().saturating_add(TELLS);
            loop {
                let seen = self.filter.look(&self.k, counter());
                let seen = seen.map_err(|no| self.ended(no))?;
                self.sees(&seen, &old)?;
                let now = self.clock.now();
                if now >= tells {
                    tells = now.saturating_add(TELLS);
                    if let Some((_, uplink)) = &mut self.uplink {
                        uplink.says();
                    }
                    self.steps()?;
                }
                // Until nothing goes any more: an answer may be the reason
                // for the next frame.
                for _ in 0..MANY {
                    self.exchange(begun.epoch)?;
                    if self.goes == [None; MANY] {
                        break;
                    }
                }
                let now = self.clock.now();
                let next = self.uplink.as_ref().map_or(u64::MAX, |(_, it)| it.next());
                let until = next.min(now.saturating_add(LOOKS));
                let until = self.says_to_log().map_or(until, |at| until.min(at));
                // If the filter ended the next call says so.
                let _ = ipc::wait(&self.k, bell, self.clock.count(until));
            }
        }

        /// The cable, the card, and who is wanted.
        fn sees(&mut self, seen: &Seen, old: &[Option<Fact>; 3]) -> Result<(), Ended> {
            let now = self.clock.now();
            let Some(card) = seen.card else {
                return Ok(());
            };
            let same = self.uplink.as_ref().is_some_and(|(us, _)| *us == card);
            if !same {
                // Each has its own beginning, as the numbers that it draws
                // are the same for the same one.
                let mut uplink = Uplink::new(card, self.secret, counter());
                if let Some(grant) = was(old).filter(|_| self.uplink.is_none()) {
                    self.told = Some((grant.address, grant.bits, grant.router));
                    uplink.had(now, grant);
                }
                self.uplink = Some((card, uplink));
            }
            if let Some((_, uplink)) = &mut self.uplink {
                uplink.cable(now, seen.is_in);
            }
            self.steps()?;
            for address in seen.wanted().filter_map(four) {
                if let Some((_, uplink)) = &mut self.uplink {
                    uplink.wants(now, address);
                }
                self.steps()?;
            }
            Ok(())
        }

        /// Say what is to be said by now.
        fn steps(&mut self) -> Result<(), Ended> {
            loop {
                let now = self.clock.now();
                let Some((_, uplink)) = &mut self.uplink else {
                    return Ok(());
                };
                let Some(what) = uplink.step(now) else {
                    return Ok(());
                };
                match what {
                    // What has no room is lost, as it can be on the way.
                    Say::Sends(frame) => drop(self.sends(frame.bytes())),
                    Say::Network(grant, until) => self.network(&grant, until)?,
                    Say::Lost => {
                        self.told = None;
                        self.tell(&[], true)?;
                        self.log(Severity::Warning, 0, "no address any more");
                    }
                    Say::Neighbour(address, card) => {
                        let address = Address::four(address);
                        let fact = match card {
                            Some(card) => Fact::Neighbour(address, card),
                            None => Fact::Gone(address),
                        };
                        self.tell(&[fact], false)?;
                    }
                    Say::Claims(address, _) => {
                        let code = u32::from_be_bytes(address).into();
                        let text = "another says it has this address";
                        self.log(Severity::Warning, code, text);
                    }
                }
            }
        }

        fn tell(&mut self, facts: &[Fact], anew: bool) -> Result<(), Ended> {
            match self.filter.tell(&self.k, facts, anew, counter()) {
                Ok(()) => Ok(()),
                // It may not believe what the network said. Then it goes on
                // without.
                Err(No::Refused) => {
                    self.log(Severity::Warning, 0, "the filter did not believe it");
                    Ok(())
                }
                Err(no) => Err(self.ended(no)),
            }
        }

        fn network(&mut self, grant: &Grant, until: u64) -> Result<(), Ended> {
            let is = (grant.address, grant.bits, grant.router);
            let anew = self.told != Some(is);
            let left = until.saturating_sub(self.clock.now()) / SECOND;
            let names = grant.names.map(|name| name.unwrap_or(NOBODY));
            let more = [
                Fact::Lasts(u32::try_from(left).unwrap_or(u32::MAX)),
                Fact::Names(names),
                Fact::Longest(grant.longest),
            ];
            if !anew {
                return self.tell(&more, false);
            }
            let address = Address::four(grant.address);
            let [lasts, names, longest] = more;
            let all = [
                Fact::Address(address, grant.bits, None),
                lasts,
                names,
                longest,
                // Without one there is nothing more to say.
                Fact::Router(Address::four(grant.router.unwrap_or(NOBODY))),
            ];
            let count = if grant.router.is_some() { 5 } else { 4 };
            self.told = Some(is);
            self.tell(all.get(..count).unwrap_or(&all), true)?;
            let code = u32::from_be_bytes(grant.address).into();
            self.log(Severity::Note, code, "this is our address");
            Ok(())
        }

        /// Put a frame where the filter takes it. Nothing if there is no room.
        fn sends(&mut self, frame: &[u8]) -> Option<()> {
            let given = self.given;
            let mut free = (WAYS..).zip(&mut self.goes);
            let (slot, place) =
                free.find(|(slot, goes)| goes.is_none() && given & bit(*slot) == 0)?;
            self.shared.write_bytes(start_of(slot)?, frame)?;
            *place = Some(u16::try_from(frame.len().checked_sub(BEFORE)?).ok()?);
            Some(())
        }

        /// Give what there is, and hear what came.
        fn exchange(&mut self, epoch: u64) -> Result<(), Ended> {
            let mut gives = [(0, Give::Fill); 2 * MANY];
            let given = self.given;
            let fills = (0..WAYS).filter(|slot| given & bit(*slot) == 0);
            let goes = (WAYS..).zip(&mut self.goes);
            let goes = goes.filter_map(|(slot, goes)| Some((slot, Give::Send(goes.take()?))));
            let all = fills.map(|slot| (slot, Give::Fill)).chain(goes);
            let mut count = 0usize;
            for (to, give) in gives.iter_mut().zip(all) {
                *to = give;
                count = count.saturating_add(1);
                self.given |= bit(give.0);
            }
            let wakes = Wakes {
                filled: true,
                sent: false,
            };
            let gives = gives.get(..count).unwrap_or(&[]);
            let backs = self
                .filter
                .exchange(&self.k, (epoch, wakes), gives, counter());
            let backs = backs.map_err(|no| self.ended(no))?;
            let mut refused = 0u64;
            for (slot, how) in backs.iter() {
                self.given &= !bit(slot);
                match how {
                    Done::Filled(length) if slot < WAYS => self.came(slot, length)?,
                    Done::Refused(_) => refused = refused.saturating_add(1),
                    Done::Filled(_) | Done::Sent => {}
                }
            }
            if refused != 0 {
                self.refused = self.refused.saturating_add(refused);
                let text = "the filter kept frames back";
                self.log(Severity::Warning, self.refused, text);
                let now = self.clock.now();
                if let Some((_, uplink)) = &mut self.uplink {
                    uplink.is_kept(now);
                }
            }
            self.steps()
        }

        /// Hear a frame: a copy of it, as anybody may write to the slot.
        fn came(&mut self, slot: u8, length: u16) -> Result<(), Ended> {
            let mut frame = [0u8; FRAME];
            let long = usize::from(length.min(LONGEST)).saturating_add(BEFORE);
            let read = frame.get_mut(..long).and_then(|frame| {
                self.shared.read_bytes(start_of(slot)?, frame)?;
                Some(&*frame)
            });
            let now = self.clock.now();
            if let (Some(frame), Some((_, uplink))) = (read, &mut self.uplink) {
                uplink.heard(now, frame);
            }
            self.steps()
        }
    }

    /// What the instance before this one had told, as far as the filter still
    /// believes it. Who gave it isn't known.
    fn was(old: &[Option<Fact>; 3]) -> Option<Grant> {
        let (mut lasts, mut own, mut router) = (0, None, None);
        for fact in old.iter().flatten() {
            match *fact {
                Fact::Lasts(seconds) => lasts = seconds,
                Fact::Address(address, bits, None) => own = Some((four(address)?, bits)),
                Fact::Router(address) => router = four(address),
                _ => return None,
            }
        }
        let (address, bits) = own?;
        Grant::had(address, bits, router, lasts)
    }
}
