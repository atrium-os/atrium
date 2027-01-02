//! An app that asks for names in the boot test
//! (`columen_supervisor::trial::packets`).

use columen_filter::address::Address;
use columen_names::calls::Heard;
use columen_names::client::{Names, No};
use columen_names::message::Kind;
use columen_names::questions::Told;
use columen_rt::arch::own::counter;
use columen_rt::cap::Kernel;
use columen_rt::start::Service;
use columen_rt::Gate;
use columen_supervisor::trial::packets::{
    BELOW, FAR, GOOD, GUESSED, HOME, LIES, NEIGHBOUR, NONE, OTHER, PASSED, SILENT,
};

/// What is wrong.
mod wrong {
    /// An answer that there should not be.
    pub const CALL: u64 = 1;
    /// It is to no question of this one's, or to one that had its answer.
    pub const NOT_ITS: u64 = 4;
    /// It is another one than the name has, by these and the place in
    /// [`super::ALL`].
    pub const OTHER: u64 = 0x10;
    /// Nothing came in time.
    pub const LATE: u64 = 6;
    /// Something that can't be in this program.
    pub const HERE: u64 = 9;
    /// What is no name was asked for, or a name that is nobody's to answer.
    pub const RULES: u64 = 0x20;
}

/// One of each in a batch: as many as may be open.
const ALL: [&str; 8] = [GOOD, OTHER, LIES, HOME, NONE, GUESSED, PASSED, SILENT];
/// How often the one is asked for which nobody answers at first.
const SELDOM: u64 = 4;
/// How many seconds any of them may take, and a bit.
const MOST: u64 = 10;

/// What it has to tell.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    /// Names that had the address that they have.
    pub good: u64,
    /// Those that weren't there, as it has to be.
    pub none: u64,
    /// Those for which only guesses came.
    pub guessed: u64,
    /// Those that no server answered, which is so when something ended.
    pub nobody: u64,
}

/// An app.
pub struct Asks<'a, G: Gate> {
    k: Kernel<'a, G>,
    names: Names,
    second: u64,
    batch: u64,
    /// Of the cell for names, if there is one.
    pub epoch: u64,
    /// A call had no answer: there may be some open of which this knows
    /// nothing.
    behind: bool,
    /// See [`Counts`].
    pub counts: Counts,
}

/// A name as it is written.
struct Text {
    bytes: [u8; 64],
    length: usize,
}

impl Text {
    fn push(&mut self, more: &[u8]) -> Option<()> {
        let end = self.length.checked_add(more.len())?;
        self.bytes.get_mut(self.length..end)?.copy_from_slice(more);
        self.length = end;
        Some(())
    }

    /// The first part, this number in eight digits, and the rest.
    fn of(first: &str, number: u64) -> Option<Text> {
        let mut text = Text {
            bytes: [0; 64],
            length: 0,
        };
        text.push(first.as_bytes())?;
        for n in (0..8).rev() {
            let digit = number.checked_div(10u64.checked_pow(n)?)?.checked_rem(10)?;
            text.push(&[b'0'.checked_add(u8::try_from(digit).ok()?)?])?;
        }
        text.push(BELOW.as_bytes())?;
        Some(text)
    }

    fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
}

impl<'a, G: Gate> Asks<'a, G> {
    /// By this way.
    pub fn new(k: Kernel<'a, G>, way: Service, second: u64) -> Asks<'a, G> {
        Asks {
            k,
            names: Names(way),
            second,
            batch: 0,
            epoch: 0,
            behind: false,
            counts: Counts::default(),
        }
    }

    /// Why the call was none: nought if the cell ended.
    fn ended(&mut self, no: No) -> u64 {
        match no {
            No::Anew | No::Call(_) => {
                (self.epoch, self.behind) = (0, true);
                0
            }
            _ => wrong::CALL,
        }
    }

    /// Ask for one of each, and hear of all.
    ///
    /// # Errors
    /// What is wrong, or nought if the cell ended under way.
    pub fn round(&mut self) -> Result<(), u64> {
        self.batch = self.batch.saturating_add(1);
        for text in [&b"10.67.0.9"[..], b"printer.local", b"a b.example.com"] {
            let asked = self.names.look(&self.k, (text, Kind::Four), counter());
            match asked {
                Err(No::Refused) => {}
                Err(no @ No::Call(_)) => return Err(self.ended(no)),
                _ => return Err(wrong::RULES),
            }
        }
        let seldom = self.batch.checked_rem(SELDOM) != Some(0);
        let mut asked = [None; ALL.len()];
        for (n, first) in ALL.iter().enumerate() {
            if *first == SILENT && seldom {
                continue;
            }
            let text = Text::of(first, self.batch).ok_or(wrong::HERE)?;
            let what = (text.bytes(), Kind::Four);
            let (epoch, number) = loop {
                match self.names.look(&self.k, what, counter()) {
                    Err(No::Full(epoch)) if self.behind => {
                        self.epoch = epoch;
                        let until = self.most();
                        self.hears(&mut asked, until)?;
                    }
                    looked => break looked.map_err(|no| self.ended(no))?,
                }
            };
            if epoch != self.epoch && asked.iter().any(Option::is_some) {
                // The next cell knows nothing of those before this one.
                return Err(self.ended(No::Anew));
            }
            self.epoch = epoch;
            *asked.get_mut(n).ok_or(wrong::HERE)? = Some(number);
        }
        let until = self.most();
        while asked.iter().any(Option::is_some) {
            self.hears(&mut asked, until)?;
        }
        self.behind = false;
        Ok(())
    }

    fn most(&self) -> u64 {
        counter().saturating_add(self.second.saturating_mul(MOST))
    }

    /// Hear of one of these by then, or of one from before a call that had no
    /// answer.
    fn hears(&mut self, asked: &mut [Option<u64>; ALL.len()], until: u64) -> Result<(), u64> {
        let now = counter();
        if now >= until {
            return Err(wrong::LATE);
        }
        let heard = self.names.hear(&self.k, self.epoch, (now, until));
        let heard = heard.map_err(|no| self.ended(no))?;
        let mut all = (0..).zip(asked);
        match all.find(|(_, number)| **number == Some(heard.number)) {
            Some((n, place)) => {
                *place = None;
                self.judges(n, &heard)
            }
            None if self.behind => Ok(()),
            None => Err(wrong::NOT_ITS),
        }
    }

    /// Whether the `n`th had the answer that it has.
    fn judges(&mut self, n: usize, heard: &Heard) -> Result<(), u64> {
        let first = ALL.get(n).copied().unwrap_or("");
        let counts = &mut self.counts;
        let count = match heard.told {
            Told::Nobody => &mut counts.nobody,
            Told::Nothing(seconds) if first == NONE && seconds == 30 => &mut counts.none,
            Told::Strange if first == GUESSED => &mut counts.guessed,
            // The guesses for that one are as many again each time it is asked,
            // and those that come late find the next question at its port.
            Told::Strange => &mut counts.nobody,
            Told::Addresses(all) if all.seconds == 60 => {
                let [a, b, c, _] = FAR;
                let last = self.batch.checked_rem(200).unwrap_or(0).saturating_add(1);
                let far = [a, b, c, u8::try_from(last).unwrap_or(0)];
                let is = match first {
                    HOME => (Address::four(NEIGHBOUR), true),
                    NONE | GUESSED => return Err(other(n)),
                    _ => (Address::four(far), false),
                };
                if !heard.addresses().eq([is]) {
                    return Err(other(n));
                }
                &mut counts.good
            }
            _ => return Err(other(n)),
        };
        *count = count.saturating_add(1);
        Ok(())
    }
}

fn other(n: usize) -> u64 {
    wrong::OTHER | u64::try_from(n).unwrap_or(0)
}
