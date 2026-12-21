//! One calculator: what is typed, the modes, the last answer and the
//! history (calculator.md §4). The window and the `calc` command both drive
//! one of these. History is kept in memory only, at most [`MAX_HISTORY`]
//! entries, and is gone with the process.

use std::collections::VecDeque;

use crate::engine::{self, Angle, CalcError, Num, MAX_INPUT};
use crate::prog::{self, Base, Word};

pub const MAX_HISTORY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Basic,
    Scientific,
    Programmer,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Basic, Mode::Scientific, Mode::Programmer];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Basic => "Basic",
            Mode::Scientific => "Scientific",
            Mode::Programmer => "Programmer",
        }
    }
}

/// One worked-out sum.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub input: String,
    pub result: String,
    pub mode: Mode,
}

/// What a key on the keypad does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// Text added where the cursor is (the cursor is always at the end).
    Text(String),
    Equals,
    Back,
    Clear,
    /// Change the sign of the whole input.
    Negate,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub mode: Mode,
    pub angle: Angle,
    pub word: Word,
    pub base: Base,
    pub input: String,
    /// The answer to the last `=`, or why there is none.
    pub shown: Result<String, String>,
    pub ans: Num,
    pub prog_ans: u64,
    pub history: VecDeque<Entry>,
    /// After `=`, a digit starts a new sum and an operator continues the
    /// answer.
    fresh: bool,
    /// [`Session::preview`], worked out once per change, not per frame.
    preview: Option<String>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            mode: Mode::Basic,
            angle: Angle::Degrees,
            word: Word::default(),
            base: Base::Dec,
            input: String::new(),
            shown: Ok("0".into()),
            ans: Num::int(0),
            prog_ans: 0,
            history: VecDeque::new(),
            fresh: false,
            preview: None,
        }
    }
}

fn continues(s: &str) -> bool {
    matches!(s.chars().next(), Some('+' | '-' | '−' | '*' | '×' | '/' | '÷' | '^' | '!' | '%' | '&' | '|' | '<' | '>')) || s == " mod "
}

impl Session {
    /// Works out `input` in the current mode, without changing anything.
    pub fn work_out(&self, input: &str) -> Result<String, CalcError> {
        match self.mode {
            Mode::Programmer => prog::eval(input, self.word, self.base).map(|v| prog::show(v, self.word, self.base)),
            _ => engine::eval(input, self.angle, &self.ans).map(|v| v.show()),
        }
    }

    pub fn press(&mut self, p: Press) {
        self.press_only(p);
        self.refresh();
    }

    fn press_only(&mut self, p: Press) {
        match p {
            Press::Text(t) => {
                if self.fresh {
                    self.fresh = false;
                    self.input = if continues(&t) { self.answer_text() } else { String::new() };
                }
                if self.input.len() + t.len() <= MAX_INPUT {
                    self.input.push_str(&t);
                }
            }
            Press::Back => {
                self.fresh = false;
                // " mod " and "sin(" go as one.
                for word in [" mod ", "asin(", "acos(", "atan(", "sin(", "cos(", "tan(", "log(", "ln(", "√(", "ans"] {
                    if self.input.ends_with(word) {
                        self.input.truncate(self.input.len() - word.len());
                        return;
                    }
                }
                self.input.pop();
            }
            Press::Clear => {
                self.input.clear();
                self.shown = Ok("0".into());
                self.fresh = false;
            }
            Press::Negate => {
                if self.fresh {
                    self.input = self.answer_text();
                    self.fresh = false;
                }
                if let Some(rest) = self.input.strip_prefix("-(").and_then(|r| r.strip_suffix(')')) {
                    self.input = rest.to_string();
                } else if !self.input.is_empty() {
                    self.input = format!("-({})", self.input);
                }
            }
            Press::Equals => self.equals_only(),
        }
    }

    /// The last answer as something to type on with.
    fn answer_text(&self) -> String {
        match self.mode {
            Mode::Programmer => match self.base {
                Base::Hex => format!("0x{:X}", self.prog_ans & self.word.mask()),
                _ => prog::show(self.prog_ans, self.word, Base::Dec).replace(' ', ""),
            },
            _ => "ans".into(),
        }
    }

    pub fn equals(&mut self) {
        self.equals_only();
        self.refresh();
    }

    fn equals_only(&mut self) {
        let input = self.input.trim().to_string();
        if input.is_empty() {
            return;
        }
        let got = match self.mode {
            Mode::Programmer => prog::eval(&input, self.word, self.base).map(|v| {
                self.prog_ans = v;
                prog::show(v, self.word, self.base)
            }),
            _ => engine::eval(&input, self.angle, &self.ans).map(|v| {
                let s = v.show();
                self.ans = v;
                s
            }),
        };
        match got {
            Ok(result) => {
                if self.history.len() == MAX_HISTORY {
                    self.history.pop_front();
                }
                self.history.push_back(Entry { input, result: result.clone(), mode: self.mode });
                self.shown = Ok(result);
                self.fresh = true;
            }
            Err(e) => self.shown = Err(e.to_string()),
        }
    }

    /// Puts a history entry's sum back to edit.
    pub fn recall(&mut self, i: usize) {
        if let Some(e) = self.history.get(i).cloned() {
            if (e.mode == Mode::Programmer) != (self.mode == Mode::Programmer) {
                self.set_mode(e.mode);
            }
            self.input = e.input.clone();
            self.fresh = false;
        }
        self.refresh();
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    pub fn set_mode(&mut self, m: Mode) {
        let between = (m == Mode::Programmer) != (self.mode == Mode::Programmer);
        self.mode = m;
        if between {
            // A sum of one mode means nothing in the other.
            self.input.clear();
            self.shown = Ok("0".into());
            self.fresh = false;
        }
        self.refresh();
    }

    pub fn set_angle(&mut self, a: Angle) {
        self.angle = a;
        self.refresh();
    }

    /// Reads the shown programmer answer in another base.
    pub fn set_base(&mut self, b: Base) {
        self.base = b;
        if self.mode == Mode::Programmer && self.shown.is_ok() && self.input.is_empty() || self.fresh {
            self.shown = Ok(prog::show(self.prog_ans, self.word, b));
        }
        self.refresh();
    }

    pub fn set_word(&mut self, w: Word) {
        self.word = w;
        self.prog_ans &= w.mask();
        if self.mode == Mode::Programmer && self.shown.is_ok() {
            self.shown = Ok(prog::show(self.prog_ans, w, self.base));
        }
        self.refresh();
    }

    /// The input as it would be worked out now: a preview under the sum,
    /// or nothing while it isn't a sum yet.
    pub fn preview(&self) -> Option<String> {
        self.preview.clone()
    }

    fn refresh(&mut self) {
        self.preview = if self.fresh || self.input.trim().is_empty() { None } else { self.work_out(&self.input).ok() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &mut Session, t: &str) {
        s.press(Press::Text(t.into()));
    }

    #[test]
    fn equals_keeps_history_and_ans() {
        let mut s = Session::default();
        typed(&mut s, "6×7");
        s.press(Press::Equals);
        assert_eq!(s.shown, Ok("42".into()));
        // An operator goes on from the answer; a digit starts again.
        typed(&mut s, "+1");
        assert_eq!(s.input, "ans+1");
        s.press(Press::Equals);
        assert_eq!(s.shown, Ok("43".into()));
        typed(&mut s, "2");
        assert_eq!(s.input, "2");
        assert_eq!(s.history.len(), 2);
        s.recall(0);
        assert_eq!(s.input, "6×7");
    }

    #[test]
    fn a_mistake_keeps_the_sum_to_fix() {
        let mut s = Session::default();
        typed(&mut s, "1/0");
        s.press(Press::Equals);
        assert_eq!(s.shown, Err("Can't divide by zero".into()));
        assert_eq!(s.input, "1/0");
        assert!(s.history.is_empty());
        s.press(Press::Back);
        typed(&mut s, "4");
        s.press(Press::Equals);
        assert_eq!(s.shown, Ok("0.25".into()));
    }

    #[test]
    fn history_is_bounded() {
        let mut s = Session::default();
        for i in 0..MAX_HISTORY + 5 {
            s.press(Press::Clear);
            typed(&mut s, &i.to_string());
            s.press(Press::Equals);
        }
        assert_eq!(s.history.len(), MAX_HISTORY);
        assert_eq!(s.history[0].input, "5");
    }

    #[test]
    fn input_is_bounded() {
        let mut s = Session::default();
        for _ in 0..2000 {
            typed(&mut s, "1");
        }
        assert_eq!(s.input.len(), MAX_INPUT);
    }

    #[test]
    fn back_and_negate() {
        let mut s = Session::default();
        typed(&mut s, "2 mod ");
        s.press(Press::Back);
        assert_eq!(s.input, "2");
        typed(&mut s, "+sin(");
        s.press(Press::Back);
        assert_eq!(s.input, "2+");
        s.press(Press::Clear);
        typed(&mut s, "5");
        s.press(Press::Negate);
        assert_eq!(s.input, "-(5)");
        s.press(Press::Negate);
        assert_eq!(s.input, "5");
    }

    #[test]
    fn programmer_mode_shows_the_answer_in_each_base() {
        let mut s = Session::default();
        s.set_mode(Mode::Programmer);
        typed(&mut s, "0xff & 0x0f");
        s.press(Press::Equals);
        assert_eq!(s.shown, Ok("15".into()));
        s.set_base(Base::Hex);
        assert_eq!(s.shown, Ok("F".into()));
        typed(&mut s, "+1");
        assert_eq!(s.input, "0xF+1");
        s.press(Press::Equals);
        assert_eq!(s.shown, Ok("10".into()));
        s.set_word(Word::new(8, false).unwrap());
        assert_eq!(s.shown, Ok("10".into()));
        s.set_mode(Mode::Basic);
        assert_eq!(s.input, "");
    }

    #[test]
    fn preview_while_typing() {
        let mut s = Session::default();
        typed(&mut s, "2+");
        assert_eq!(s.preview(), None);
        typed(&mut s, "3");
        assert_eq!(s.preview(), Some("5".into()));
    }
}
