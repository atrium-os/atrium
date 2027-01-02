//! The way to the log: to say a line without ever suffering for it, and
//! to read.
use crate::calls::{
    self, About, Severity, BOUNDS, DONE, MOST_TEXT, MOST_TEXT_WORDS, NOTHING, READ, SAY,
};
use crate::rings::Line;
use columen_abi::Taking;
use columen_rt::cap::Kernel;
use columen_rt::ipc::{self, Incoming, Message};
use columen_rt::start::{Service, Serving};
use columen_rt::{Error, Gate};
use core::fmt::{self, Write};

/// How many of its deadlines it is quiet after a line that was lost: a
/// second, for one of 20 milliseconds.
const QUIET: u64 = 50;

/// Where a cell says its lines.
///
/// Each is a call, so two switches between cells: not for a loop with a
/// deadline. It writes over the thread's message buffer: a server reads
/// all it needs of a request first.
#[derive(Debug)]
pub struct Says {
    log: Option<Service>,
    serving: Option<Serving>,
    lost: u32,
    quiet_until: u64,
}

impl Says {
    /// By that name, if the cell has it. What a server takes with a
    /// message is said to the kernel anew after each line.
    #[must_use]
    pub const fn new(log: Option<Service>, serving: Option<Serving>) -> Says {
        Says {
            log,
            serving,
            lost: 0,
            quiet_until: 0,
        }
    }

    /// Say it: as much of the text as a line takes. If that does not
    /// work it is counted, for a while no other is tried, and the next
    /// one that arrives says how many were lost. Whether it arrived.
    pub fn say<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        now: impl Fn() -> u64,
        (severity, code): (Severity, u64),
        text: &str,
    ) -> bool {
        let Some(log) = self.log else {
            return false;
        };
        let at = now();
        if at < self.quiet_until {
            self.lost = self.lost.saturating_add(1);
            return false;
        }
        let said = self.try_say(k, (log, at), (severity, code), text);
        if let (Some(serving), Some(buffer)) = (&self.serving, k.buffer) {
            // There are as many slots as it takes.
            let _ = serving.say(buffer);
        }
        if said {
            self.lost = 0;
        } else {
            self.lost = self.lost.saturating_add(1);
            let quiet = log.patience.saturating_mul(QUIET);
            self.quiet_until = now().saturating_add(quiet);
        }
        said
    }

    fn try_say<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        (log, now): (Service, u64),
        (severity, code): (Severity, u64),
        text: &str,
    ) -> bool {
        let text = text.get(..text.floor_char_boundary(MOST_TEXT));
        let text = text.unwrap_or("").as_bytes();
        let about = About {
            severity,
            length: u8::try_from(text.len()).unwrap_or(0),
            lost: self.lost,
        };
        let mut words = [0u64; 2 + MOST_TEXT_WORDS];
        let head = [about.raw(), code];
        let parts = text.chunks(8).map(|part| {
            let mut bytes = [0; 8];
            for (to, from) in bytes.iter_mut().zip(part) {
                *to = *from;
            }
            u64::from_le_bytes(bytes)
        });
        for (to, from) in words.iter_mut().zip(head.into_iter().chain(parts)) {
            *to = from;
        }
        let count = about.text_words().saturating_add(head.len());
        let words = words.get(..count).unwrap_or(&[]);
        let until = now.saturating_add(log.patience);
        ask(k, log, (SAY, words), until).is_ok_and(|answer| answer.label == DONE)
    }
}

/// A call to the log, whose answers bring no capability.
fn ask<G: Gate>(
    k: &Kernel<'_, G>,
    log: Service,
    (label, words): (u16, &[u64]),
    until: u64,
) -> Result<Incoming, Error> {
    let nothing = Taking::new(0, false, false, 0).ok_or(Error::TooLong)?;
    k.buffer.ok_or(Error::NoBuffer)?.take_into(&[], nothing)?;
    let message = Message {
        label,
        words,
        caps: &[],
    };
    ipc::call(k, log.way, &message, until)
}

/// Why nothing was read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call failed.
    Call(Error),
    /// [`calls::REFUSED`]: there is no such entry, or it may not read.
    Refused,
    /// An answer this does not know.
    Answer(u16),
}

/// Reads lines: a way whose badge has [`calls::MAY_READ`].
#[derive(Clone, Copy, Debug)]
pub struct Reads(pub Service);

/// Which lines of an entry there are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bounds {
    /// The number of the oldest.
    pub oldest: u64,
    /// The number that the next one gets.
    pub next: u64,
    /// How many were pushed out by later ones.
    pub pushed: u64,
    /// How many its cells said they could not say: their claim, which
    /// nothing checks and which counts for their entry alone.
    pub lost: u64,
}

impl Reads {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        until: u64,
    ) -> Result<Option<Incoming>, No> {
        let answer = ask(k, self.0, (label, words), until).map_err(No::Call)?;
        match answer.label {
            DONE => Ok(Some(answer)),
            NOTHING => Ok(None),
            calls::REFUSED => Err(No::Refused),
            other => Err(No::Answer(other)),
        }
    }

    /// The first line of an entry from this number on, with its number,
    /// or nothing if there is none yet.
    ///
    /// # Errors
    /// [`No`].
    pub fn read<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (entry, from): (u64, u64),
        until: u64,
    ) -> Result<Option<(u64, Line)>, No> {
        let Some(answer) = self.ask(k, (READ, &[entry, from]), until)? else {
            return Ok(None);
        };
        let odd = No::Answer(answer.label);
        let word = |n| answer.word(k, n).ok_or(odd);
        let about = About::from_raw(word(3)?).ok_or(odd)?;
        let mut text = [0; MOST_TEXT_WORDS];
        for (to, n) in text.iter_mut().take(about.text_words()).zip(5..) {
            *to = word(n)?;
        }
        let line = Line {
            at: word(1)?,
            who: word(2)?,
            about,
            code: word(4)?,
            text,
        };
        Ok(Some((word(0)?, line)))
    }

    /// Which lines of an entry there are.
    ///
    /// # Errors
    /// [`No`].
    pub fn bounds<G: Gate>(self, k: &Kernel<'_, G>, entry: u64, until: u64) -> Result<Bounds, No> {
        let answer = self.ask(k, (BOUNDS, &[entry]), until)?;
        let [oldest, next, pushed, lost, ..] = answer.ok_or(No::Answer(NOTHING))?.first;
        Ok(Bounds {
            oldest,
            next,
            pushed,
            lost,
        })
    }
}

/// A line's text as it can be shown: whoever said it does not steer the
/// screen it is shown on. What is no text, what is not printed and what
/// turns or hides other letters is written out in ASCII.
impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bytes = [0u8; MOST_TEXT];
        let (parts, _) = bytes.as_chunks_mut::<8>();
        for (to, from) in parts.iter_mut().zip(self.text) {
            *to = from.to_le_bytes();
        }
        let text = bytes.get(..usize::from(self.about.length)).unwrap_or(&[]);
        for part in text.utf8_chunks() {
            for c in part.valid().chars() {
                if is_shown(c) {
                    f.write_char(c)?;
                } else {
                    write!(f, "{}", c.escape_unicode())?;
                }
            }
            write!(f, "{}", part.invalid().escape_ascii())?;
        }
        Ok(())
    }
}

/// Whether a letter is shown as it is.
fn is_shown(c: char) -> bool {
    // Controls; then what turns the direction of writing, joins, splits
    // or takes no room, and the tags.
    let hidden = matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}');
    !c.is_control() && !hidden && c != '\\'
}
