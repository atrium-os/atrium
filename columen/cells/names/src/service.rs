//! The calls of the apps, over what there is.

use crate::calls::{
    looked, Heard, ANOTHER, AROUND, ASK_ROOM, DONE, FULL, HEAR, INTERNET, LOOK, MOST_TEXT, REFUSED,
};
use crate::message::Addresses;
use crate::name::Name;
use crate::questions::{Questions, Told, SERVERS};
use crate::MOST_APPS;
use columen_filter::address::{Address, Prefix};
use columen_filter::judge::{is_around, is_nobody, Own};
use columen_rt::badge::InstanceBadge;
use columen_rt::ipc::HandedOver;
use columen_stack::calls::About;

pub use columen_net::service::Request;

/// Who is to be answered, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    /// This one, now, with this label and the first so many of these words.
    Now(u16, [u64; 2], usize),
    /// This one later, when one of the app's questions is over.
    Later(usize),
}

/// What came of a request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handled {
    /// To whoever asked.
    pub answer: Answer,
    /// A call of this app waited, which is now over: it is refused.
    pub ends: Option<usize>,
}

/// An app: who has its place, and whether a call of its waits.
#[derive(Clone, Copy, Debug)]
struct App {
    instance: u64,
    waits: bool,
}

/// All that this cell knows.
pub struct Names {
    /// The number of this instance.
    pub epoch: u64,
    /// What is asked.
    pub questions: Questions,
    apps: [App; MOST_APPS],
    /// How many networks there were.
    network: u64,
    /// Who the machine is there.
    own: Option<Own>,
}

const fn now<const N: usize>(label: u16, words: [u64; 2]) -> Answer {
    Answer::Now(label, words, N)
}

impl Names {
    /// Nobody has asked yet.
    #[must_use]
    pub fn new(epoch: u64, questions: Questions) -> Names {
        let nobody = App {
            instance: 0,
            waits: false,
        };
        Names {
            epoch,
            questions,
            apps: [nobody; MOST_APPS],
            network: 0,
            own: None,
        }
    }

    /// What the stack says of the network that there is now, or that there is
    /// no stack. No socket of before is there any more.
    pub fn network(&mut self, about: Option<&About>, at: u64) {
        self.network = self.network.saturating_add(1);
        self.own = about.and_then(|about| {
            let address = Address::four(about.four?);
            Some(Own {
                address,
                near: Prefix::of(address, about.bits.into())?,
                lane: None,
            })
        });
        let names = about.map_or([[0; 4]; SERVERS], |about| about.names);
        let servers = names.map(|name| (name != [0; 4]).then(|| Address::four(name)));
        self.questions.network(servers, about.is_none(), at);
    }

    /// Do what is asked, with these words.
    pub fn handle(&mut self, request: Request, words: &[u64; ASK_ROOM], at: u64) -> Handled {
        let mut ends = None;
        let answer = self.answer(request, words, &mut ends, at);
        Handled {
            answer: answer.unwrap_or(now::<0>(REFUSED, [0; 2])),
            ends,
        }
    }

    fn answer(
        &mut self,
        request: Request,
        words: &[u64; ASK_ROOM],
        ends: &mut Option<usize>,
        at: u64,
    ) -> Option<Answer> {
        let badge = InstanceBadge::from_raw(request.badge);
        let may = |right: u32| badge.rights() & right != 0;
        let n = badge.entry();
        let app = self.apps.get_mut(n)?;
        let words = words.get(..request.count)?;
        if !may(INTERNET | AROUND) {
            return None;
        }
        match request.label {
            LOOK => {
                let mut text = [0; MOST_TEXT + 2];
                let (length, kind) = looked(words, &mut text)?;
                let name = Name::of(text.get(..length)?).ok()?;
                if !may(INTERNET) && !name.is_at_home() {
                    return None;
                }
                if app.instance != badge.number() {
                    app.instance = badge.number();
                    if core::mem::take(&mut app.waits) {
                        *ends = Some(n);
                    }
                    self.questions.forget(n);
                }
                Some(match self.questions.look(n, name, kind, at) {
                    Some(number) => now::<2>(DONE, [self.epoch, number]),
                    None => now::<1>(FULL, [self.epoch, 0]),
                })
            }
            HEAR => {
                let [epoch] = words else {
                    return None;
                };
                if *epoch != self.epoch || app.instance != badge.number() {
                    return Some(now::<1>(ANOTHER, [self.epoch, 0]));
                }
                if core::mem::replace(&mut app.waits, true) {
                    *ends = Some(n);
                }
                Some(Answer::Later(n))
            }
            _ => None,
        }
    }

    /// An app that waits for a question that is over, and what it is to hear.
    /// It has heard it once [`Names::arrived`] says so.
    #[must_use]
    pub fn answers(&self) -> Option<(usize, Heard)> {
        let waits = (0..).zip(&self.apps).filter(|(_, app)| app.waits);
        waits.into_iter().find_map(|(n, _)| {
            let (number, told) = self.questions.is_over(n)?;
            let (told, around) = self.sees(told);
            let heard = Heard {
                epoch: self.epoch,
                network: self.network,
                number,
                told,
                around,
            };
            Some((n, heard))
        })
    }

    /// The call of this app is over, and so went the answer that told of that
    /// question, if that is known. It has heard of it only if the answer
    /// arrived: what is told twice does no harm, and an app waits in vain for
    /// what is never told.
    pub fn arrived(&mut self, n: usize, number: u64, went: Option<HandedOver>) {
        if let Some(app) = self.apps.get_mut(n) {
            app.waits = false;
        }
        if went == Some(HandedOver::Whole) {
            self.questions.heard(n, number);
        }
    }

    /// An address at which nobody else can be is none, and of each other it is
    /// told whether it is around here.
    fn sees(&self, told: Told) -> (Told, u8) {
        let Told::Addresses(all) = told else {
            return (told, 0);
        };
        let own = || self.own.iter();
        let good = all.all().iter().copied();
        let good = good.filter(|address| !is_nobody(own, *address));
        let around = good.clone().enumerate().fold(0u8, |bits, (n, address)| {
            let bit = 1u8.checked_shl(u32::try_from(n).unwrap_or(u32::MAX));
            bits | bit.filter(|_| is_around(own, address)).unwrap_or(0)
        });
        let told = match Addresses::of(good, all.seconds) {
            Some(all) => Told::Addresses(all),
            None => Told::Nothing(all.seconds),
        };
        (told, around)
    }
}
