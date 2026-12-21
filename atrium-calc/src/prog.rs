//! Programmer mode (calculator.md §3): whole numbers of a fixed width, in
//! any of four bases, with the bit operators. Arithmetic wraps at the
//! width, as the machine's does; a number typed wider than the width is
//! refused rather than cut.

use crate::engine::{CalcError, MAX_DEPTH, MAX_INPUT};

/// The width and whether the top bit is a sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Word {
    pub bits: u32,
    pub signed: bool,
}

impl Default for Word {
    fn default() -> Self {
        Word { bits: 64, signed: true }
    }
}

pub const WIDTHS: [u32; 4] = [8, 16, 32, 64];

impl Word {
    pub fn new(bits: u32, signed: bool) -> Option<Word> {
        WIDTHS.contains(&bits).then_some(Word { bits, signed })
    }

    pub fn mask(self) -> u64 {
        if self.bits == 64 { u64::MAX } else { (1u64 << self.bits) - 1 }
    }

    fn wrap(self, v: u64) -> u64 {
        v & self.mask()
    }

    /// The bits as a signed number, when the word is signed.
    pub fn signed_value(self, v: u64) -> i64 {
        let v = self.wrap(v);
        if self.bits == 64 {
            v as i64
        } else if v >> (self.bits - 1) & 1 == 1 {
            (v | !self.mask()) as i64
        } else {
            v as i64
        }
    }

    fn negative(self, v: u64) -> bool {
        self.signed && self.signed_value(v) < 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Base {
    Bin,
    Oct,
    #[default]
    Dec,
    Hex,
}

impl Base {
    pub fn radix(self) -> u32 {
        match self {
            Base::Bin => 2,
            Base::Oct => 8,
            Base::Dec => 10,
            Base::Hex => 16,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Base::Bin => "BIN",
            Base::Oct => "OCT",
            Base::Dec => "DEC",
            Base::Hex => "HEX",
        }
    }
}

/// `v` in `base`: decimal with its sign when the word is signed, the other
/// bases as the word's bits, hexadecimal and binary grouped.
pub fn show(v: u64, word: Word, base: Base) -> String {
    let v = word.wrap(v);
    match base {
        Base::Dec if word.signed => word.signed_value(v).to_string(),
        Base::Dec => v.to_string(),
        Base::Hex => group(&format!("{v:X}"), 4),
        Base::Oct => format!("{v:o}"),
        Base::Bin => group(&format!("{v:b}"), 4),
    }
}

fn group(s: &str, n: usize) -> String {
    let mut out = String::new();
    let lead = s.len() % n;
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (i + n - lead) % n == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok {
    Num(u64),
    /// + - * / % & | ^ ~ ( ), '<' for <<, '>' for >>.
    Op(char),
}

fn lex(s: &str, word: Word, base: Base) -> Result<Vec<(usize, Tok)>, CalcError> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let at = i;
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_alphanumeric() {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let word_s = &s[i..j];
            let (radix, digits) = match word_s.get(..2).map(|p| p.to_ascii_lowercase()) {
                Some(p) if p == "0x" => (16, &word_s[2..]),
                Some(p) if p == "0b" && base != Base::Hex => (2, &word_s[2..]),
                Some(p) if p == "0o" => (8, &word_s[2..]),
                Some(p) if p == "0d" && base != Base::Hex => (10, &word_s[2..]),
                _ => (base.radix(), word_s),
            };
            let digits: String = digits.chars().filter(|c| *c != '_').collect();
            if digits.is_empty() {
                return Err(CalcError::Syntax { at, what: "A number is written wrong" });
            }
            let v = u64::from_str_radix(&digits, radix).map_err(|e| match e.kind() {
                std::num::IntErrorKind::PosOverflow => CalcError::TooLarge,
                _ => CalcError::Syntax { at, what: "Not a digit in this base" },
            })?;
            if v & !word.mask() != 0 {
                return Err(CalcError::TooLarge);
            }
            out.push((at, Tok::Num(v)));
            i = j;
            continue;
        }
        let (op, n) = match (c, b.get(i + 1)) {
            (b'<', Some(b'<')) => ('<', 2),
            (b'>', Some(b'>')) => ('>', 2),
            (b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'~' | b'(' | b')', _) => (c as char, 1),
            _ => return Err(CalcError::Syntax { at, what: "Not a sum" }),
        };
        out.push((at, Tok::Op(op)));
        i += n;
    }
    Ok(out)
}

struct P<'a> {
    toks: &'a [(usize, Tok)],
    i: usize,
    depth: usize,
    word: Word,
    end: usize,
}

// Precedence, loosest first, as in C: | ^ & shifts +- */%.
const LEVELS: &[&[char]] = &[&['|'], &['^'], &['&'], &['<', '>'], &['+', '-'], &['*', '/', '%']];

impl P<'_> {
    fn at(&self) -> usize {
        self.toks.get(self.i).map(|t| t.0).unwrap_or(self.end)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.toks.get(self.i).map(|t| t.1) == Some(Tok::Op(c)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn deeper(&mut self) -> Result<(), CalcError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { Err(CalcError::TooDeep) } else { Ok(()) }
    }

    fn level(&mut self, n: usize) -> Result<u64, CalcError> {
        if n == LEVELS.len() {
            return self.unary();
        }
        let mut v = self.level(n + 1)?;
        'outer: loop {
            for &op in LEVELS[n] {
                if self.eat(op) {
                    let r = self.level(n + 1)?;
                    v = self.apply(op, v, r)?;
                    continue 'outer;
                }
            }
            return Ok(v);
        }
    }

    fn apply(&self, op: char, a: u64, b: u64) -> Result<u64, CalcError> {
        let w = self.word;
        let (sa, sb) = (w.signed_value(a), w.signed_value(b));
        Ok(w.wrap(match op {
            '|' => a | b,
            '^' => a ^ b,
            '&' => a & b,
            '+' => a.wrapping_add(b),
            '-' => a.wrapping_sub(b),
            '*' => a.wrapping_mul(b),
            '/' | '%' => {
                if w.wrap(b) == 0 {
                    return Err(CalcError::DivideByZero);
                }
                match (op, w.signed) {
                    ('/', true) => sa.wrapping_div(sb) as u64,
                    ('%', true) => sa.wrapping_rem(sb) as u64,
                    ('/', false) => a / b,
                    _ => a % b,
                }
            }
            '<' | '>' => {
                // A shift by the width or more empties the word (or fills
                // it with the sign, shifting a negative number right).
                let n = if w.negative(b) { return Err(CalcError::Domain("Can't shift by a negative number")) } else { b };
                if n >= w.bits as u64 {
                    if op == '>' && w.negative(a) { u64::MAX } else { 0 }
                } else if op == '<' {
                    a << n
                } else if w.signed {
                    (sa >> n) as u64
                } else {
                    a >> n
                }
            }
            _ => return Err(CalcError::Syntax { at: 0, what: "Not a sum" }),
        }))
    }

    fn unary(&mut self) -> Result<u64, CalcError> {
        for op in ['-', '~', '+'] {
            if self.eat(op) {
                self.deeper()?;
                let v = self.unary()?;
                self.depth -= 1;
                return Ok(self.word.wrap(match op {
                    '-' => v.wrapping_neg(),
                    '~' => !v,
                    _ => v,
                }));
            }
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<u64, CalcError> {
        let at = self.at();
        let Some(&(_, t)) = self.toks.get(self.i) else {
            return Err(CalcError::Syntax { at, what: "The sum ends too soon" });
        };
        self.i += 1;
        match t {
            Tok::Num(v) => Ok(v),
            Tok::Op('(') => {
                self.deeper()?;
                let v = self.level(0)?;
                self.depth -= 1;
                if !self.eat(')') {
                    return Err(CalcError::Syntax { at: self.at(), what: "A bracket isn't closed" });
                }
                Ok(v)
            }
            Tok::Op(')') => Err(CalcError::Syntax { at, what: "A bracket closes with none open" }),
            Tok::Op(_) => Err(CalcError::Syntax { at, what: "A number is missing" }),
        }
    }
}

/// Works out `input` in `word`, reading bare numbers in `base`.
pub fn eval(input: &str, word: Word, base: Base) -> Result<u64, CalcError> {
    if input.len() > MAX_INPUT {
        return Err(CalcError::TooLong);
    }
    let toks = lex(input, word, base)?;
    if toks.is_empty() {
        return Err(CalcError::Empty);
    }
    let mut p = P { toks: &toks, i: 0, depth: 0, word, end: input.len() };
    let v = p.level(0)?;
    if p.i < toks.len() {
        let what = if toks[p.i].1 == Tok::Op(')') { "A bracket closes with none open" } else { "Something is missing between these" };
        return Err(CalcError::Syntax { at: p.at(), what });
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W64: Word = Word { bits: 64, signed: true };
    const U8: Word = Word { bits: 8, signed: false };
    const I8: Word = Word { bits: 8, signed: true };

    fn dec(s: &str, w: Word) -> String {
        match eval(s, w, Base::Dec) {
            Ok(v) => show(v, w, Base::Dec),
            Err(e) => format!("error: {e}"),
        }
    }

    #[test]
    fn operators_in_c_order() {
        assert_eq!(dec("1 + 2 * 3", W64), "7");
        assert_eq!(dec("1 | 2 & 3", W64), "3");
        assert_eq!(dec("1 << 4 + 1", W64), "32");
        assert_eq!(dec("0xff & 0x0f", W64), "15");
        assert_eq!(dec("0b1010 ^ 0b0110", W64), "12");
        assert_eq!(dec("~0", W64), "-1");
        assert_eq!(dec("-7 / 2", W64), "-3");
        assert_eq!(dec("-7 % 2", W64), "-1");
        assert_eq!(dec("0o17", W64), "15");
        assert_eq!(dec("1_000", W64), "1000");
    }

    #[test]
    fn the_word_wraps_and_refuses_what_is_too_wide() {
        assert_eq!(dec("255 + 1", U8), "0");
        assert_eq!(dec("127 + 1", I8), "-128");
        assert_eq!(dec("-1", U8), "255");
        assert_eq!(dec("256", U8), "error: Too large to work out");
        assert_eq!(dec("0x1ff", U8), "error: Too large to work out");
        assert_eq!(dec("99999999999999999999", W64), "error: Too large to work out");
        assert_eq!(dec("-128 >> 1", I8), "-64");
        assert_eq!(dec("128 >> 1", U8), "64");
        assert_eq!(dec("1 << 8", U8), "0");
        assert_eq!(dec("-1 >> 9", I8), "-1");
        assert_eq!(dec("1 << -1", W64), "error: Can't shift by a negative number");
        assert_eq!(dec("1 / 0", W64), "error: Can't divide by zero");
        assert_eq!(dec("-128 / -1", I8), "-128");
    }

    #[test]
    fn bases_in_and_out() {
        assert_eq!(eval("ff", W64, Base::Hex).unwrap(), 255);
        assert_eq!(eval("0b1", W64, Base::Hex).unwrap(), 0xb1);
        assert_eq!(eval("101", W64, Base::Bin).unwrap(), 5);
        assert!(eval("2", W64, Base::Bin).is_err());
        assert_eq!(show(255, W64, Base::Hex), "FF");
        assert_eq!(show(0x12345, W64, Base::Hex), "1 2345");
        assert_eq!(show(5, W64, Base::Bin), "101");
        assert_eq!(show(0xff, W64, Base::Bin), "1111 1111");
        assert_eq!(show(8, W64, Base::Oct), "10");
        assert_eq!(show(u64::MAX, U8, Base::Hex), "FF");
        assert_eq!(show(0xff, I8, Base::Dec), "-1");
    }

    #[test]
    fn nothing_typed_can_run_away() {
        assert_eq!(eval(&"1+".repeat(600), W64, Base::Dec), Err(CalcError::TooLong));
        assert_eq!(eval(&format!("{}1{}", "(".repeat(100), ")".repeat(100)), W64, Base::Dec), Err(CalcError::TooDeep));
        assert_eq!(eval(&"~".repeat(100), W64, Base::Dec), Err(CalcError::TooDeep));
        assert!(eval("1 +", W64, Base::Dec).is_err());
        assert!(eval("1 2", W64, Base::Dec).is_err());
        assert!(eval("0x", W64, Base::Dec).is_err());
    }
}
