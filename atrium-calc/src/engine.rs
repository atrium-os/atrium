//! The arithmetic (calculator.md §2): an expression in, a number out.
//!
//! Numbers are exact fractions while every step is exact (`0.1 + 0.2` is
//! `0.3`, `1/3 × 3` is `1`), and become a 64-bit float only through a
//! function with no exact answer (`sin`, `ln`, a root that isn't whole).
//! Everything a person types is bounded before it is worked on: its length,
//! its nesting, and the size of every number on the way (a fraction's
//! numerator and denominator, a power, a factorial), so no expression can
//! make the window hang or run out of memory.

use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_rational::BigRational;
use num_traits::{One, Signed, ToPrimitive, Zero};

/// The longest expression taken, in bytes.
pub const MAX_INPUT: usize = 1024;
/// The deepest nesting of brackets, functions and powers.
pub const MAX_DEPTH: usize = 64;
/// The most bits in a fraction's numerator or denominator (about 1200
/// decimal digits).
pub const MAX_BITS: u64 = 4096;
/// The largest whole number with a factorial.
pub const MAX_FACTORIAL: u64 = 400;
/// Significant digits shown.
pub const DIGITS: usize = 15;
/// Whole numbers up to this many digits are shown in full.
pub const WHOLE_DIGITS: usize = 40;

/// What can go wrong, in the words the window and the command show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalcError {
    Empty,
    /// Something that isn't a sum, at this byte of the input.
    Syntax { at: usize, what: &'static str },
    DivideByZero,
    /// A function given a number it has no answer for.
    Domain(&'static str),
    TooLarge,
    /// Not zero, but closer to it than a float holds (about 1e-308).
    TooSmall,
    TooLong,
    TooDeep,
}

impl std::fmt::Display for CalcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CalcError::Empty => write!(f, "Nothing to work out"),
            CalcError::Syntax { what, .. } => write!(f, "{what}"),
            CalcError::DivideByZero => write!(f, "Can't divide by zero"),
            CalcError::Domain(what) => write!(f, "{what}"),
            CalcError::TooLarge => write!(f, "Too large to work out"),
            CalcError::TooSmall => write!(f, "Too small to show (not zero, but under 1e-308)"),
            CalcError::TooLong => write!(f, "Too long (at most {MAX_INPUT} characters)"),
            CalcError::TooDeep => write!(f, "Too many brackets inside each other"),
        }
    }
}

impl std::error::Error for CalcError {}

/// How angles are read by `sin`, `cos`, `tan` and given by their inverses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Angle {
    #[default]
    Degrees,
    Radians,
}

/// A number: exact while it can be.
#[derive(Debug, Clone, PartialEq)]
pub enum Num {
    Exact(BigRational),
    /// Finite, always.
    Approx(f64),
}

impl Num {
    pub fn int(n: i64) -> Num {
        Num::Exact(BigRational::from_integer(BigInt::from(n)))
    }

    pub fn is_exact(&self) -> bool {
        matches!(self, Num::Exact(_))
    }

    fn to_f64(&self) -> f64 {
        match self {
            Num::Exact(r) => ratio_f64(r),
            Num::Approx(f) => *f,
        }
    }

    /// As a float for a step with no exact answer: refused, not turned
    /// into infinity or zero, when it is out of a float's range.
    fn f(&self) -> Result<f64, CalcError> {
        let v = self.to_f64();
        if v.is_infinite() {
            Err(CalcError::TooLarge)
        } else if v == 0.0 && !self.is_zero() {
            Err(CalcError::TooSmall)
        } else if v.is_nan() {
            Err(CalcError::Domain("Not defined for that number"))
        } else {
            Ok(v)
        }
    }

    fn is_zero(&self) -> bool {
        match self {
            Num::Exact(r) => r.is_zero(),
            Num::Approx(f) => *f == 0.0,
        }
    }

    /// The number in words for the display: [`DIGITS`] significant digits,
    /// whole numbers in full up to [`WHOLE_DIGITS`].
    pub fn show(&self) -> String {
        match self {
            Num::Exact(r) => show_ratio(r, DIGITS),
            Num::Approx(f) => match BigRational::from_float(*f) {
                Some(r) => show_ratio(&r, DIGITS),
                None => "0".into(),
            },
        }
    }
}

/// `r` as `m × 2^k`, `m` a float of each side's top 64 bits: a value far
/// outside a float's range still has a logarithm and a root.
fn parts(r: &BigRational) -> (f64, i64) {
    let top = |n: &BigInt| {
        let cut = n.bits().saturating_sub(64);
        ((n >> cut as usize).to_f64().unwrap_or(f64::NAN), cut as i64)
    };
    let ((n, nc), (d, dc)) = (top(r.numer()), top(r.denom()));
    (n / d, nc - dc)
}

/// The `k`th root of a positive exact `r` by its parts.
fn root_by_parts(r: &BigRational, k: i64) -> f64 {
    let (mut m, mut e) = parts(r);
    let rem = e.rem_euclid(k);
    m *= 2f64.powi(rem as i32);
    e -= rem;
    scale2(m.powf(1.0 / k as f64), e / k)
}

fn ratio_f64(r: &BigRational) -> f64 {
    // Each side cut on its own (see parts): neither overflows or becomes 0
    // when the two are of very different sizes.
    let (m, k) = parts(r);
    scale2(m, k)
}

/// `x × 2^k`, in steps a float can hold.
fn scale2(mut x: f64, mut k: i64) -> f64 {
    while k > 1000 && x.is_finite() && x != 0.0 {
        x *= 2f64.powi(1000);
        k -= 1000;
    }
    while k < -1000 && x.is_finite() && x != 0.0 {
        x *= 2f64.powi(-1000);
        k += 1000;
    }
    if k.abs() > 1000 { x * if k > 0 { f64::INFINITY } else { 0.0 } } else { x * 2f64.powi(k as i32) }
}

/// The size in bits of `n` raised to `e`, about.
fn pow_bits(n: &BigInt, e: u64) -> f64 {
    let cut = n.bits().saturating_sub(64);
    let top = (n.abs() >> cut as usize).to_f64().unwrap_or(1.0).max(1.0);
    (top.log2() + cut as f64) * e as f64
}

fn checked(r: BigRational) -> Result<Num, CalcError> {
    if r.numer().bits() > MAX_BITS || r.denom().bits() > MAX_BITS {
        // Too fine or too large to keep exactly: a float if it is one.
        return Num::Exact(r).f().map(Num::Approx);
    }
    Ok(Num::Exact(r))
}

/// A float answer of a step whose inputs were all non-zero (a product, a
/// quotient, a power), which can't be 0 unless it fell under a float's
/// range.
fn approx_nonzero(f: f64) -> Result<Num, CalcError> {
    if f == 0.0 { Err(CalcError::TooSmall) } else { approx(f) }
}

fn approx(f: f64) -> Result<Num, CalcError> {
    if f.is_nan() {
        Err(CalcError::Domain("Not defined for that number"))
    } else if f.is_infinite() {
        Err(CalcError::TooLarge)
    } else {
        Ok(Num::Approx(f))
    }
}

fn add(a: Num, b: Num) -> Result<Num, CalcError> {
    match (a, b) {
        (Num::Exact(a), Num::Exact(b)) => checked(a + b),
        (a, b) => approx(a.f()? + b.f()?),
    }
}

fn neg(a: Num) -> Num {
    match a {
        Num::Exact(a) => Num::Exact(-a),
        Num::Approx(f) => Num::Approx(-f),
    }
}

fn mul(a: Num, b: Num) -> Result<Num, CalcError> {
    match (a, b) {
        (Num::Exact(a), Num::Exact(b)) => {
            // Bound before multiplying: the product's size is the sum.
            if a.numer().bits() + b.numer().bits() > 2 * MAX_BITS || a.denom().bits() + b.denom().bits() > 2 * MAX_BITS {
                return mul(Num::Approx(Num::Exact(a).f()?), Num::Approx(Num::Exact(b).f()?));
            }
            checked(a * b)
        }
        (a, b) if a.is_zero() || b.is_zero() => Ok(Num::int(0)),
        (a, b) => approx_nonzero(a.f()? * b.f()?),
    }
}

fn div(a: Num, b: Num) -> Result<Num, CalcError> {
    if b.is_zero() {
        return Err(CalcError::DivideByZero);
    }
    match (a, b) {
        (Num::Exact(a), Num::Exact(b)) => {
            if a.numer().bits() + b.denom().bits() > 2 * MAX_BITS || a.denom().bits() + b.numer().bits() > 2 * MAX_BITS {
                return div(Num::Approx(Num::Exact(a).f()?), Num::Approx(Num::Exact(b).f()?));
            }
            checked(a / b)
        }
        (a, _) if a.is_zero() => Ok(Num::int(0)),
        (a, b) => approx_nonzero(a.f()? / b.f()?),
    }
}

/// `a mod b`, with the sign of `b` (as a clock does: `-1 mod 12` is 11).
fn modulo(a: Num, b: Num) -> Result<Num, CalcError> {
    if b.is_zero() {
        return Err(CalcError::DivideByZero);
    }
    match (a, b) {
        (Num::Exact(a), Num::Exact(b)) => {
            let q = (&a / &b).floor();
            checked(a - b * q)
        }
        (a, b) => {
            let (a, b) = (a.f()?, b.f()?);
            approx(a - b * (a / b).floor())
        }
    }
}

fn whole(r: &BigRational) -> Option<&BigInt> {
    r.is_integer().then(|| r.numer())
}

fn pow(a: Num, b: Num) -> Result<Num, CalcError> {
    if let (Num::Exact(base), Num::Exact(exp)) = (&a, &b) {
        if let Some(e) = whole(exp) {
            if base.is_zero() {
                return match e.sign() {
                    Sign::Minus => Err(CalcError::DivideByZero),
                    Sign::NoSign => Ok(Num::int(1)),
                    Sign::Plus => Ok(Num::int(0)),
                };
            }
            // |base| = 1 never grows; otherwise the result's size is
            // e × log2 of each side, checked before it is worked out.
            let one = base.abs().is_one();
            if let Some(e) = e.abs().to_u64() {
                let size = pow_bits(base.numer(), e).max(pow_bits(base.denom(), e));
                if one || size <= MAX_BITS as f64 {
                    let e32 = u32::try_from(e).map_err(|_| CalcError::TooLarge)?;
                    let e32 = if one { e32 % 2 } else { e32 };
                    let p = BigRational::new(base.numer().pow(e32), base.denom().pow(e32));
                    return if exp.is_negative() { div(Num::int(1), Num::Exact(p)) } else { checked(p) };
                }
            }
            return approx_nonzero(a.f()?.powf(b.f()?));
        }
        // An exact root: 8^(1/3) is 2.
        if let (Some(n), Some(d)) = (exp.numer().to_u32(), exp.denom().to_u32()) {
            if d <= 64 && n <= 64 {
                if let Some(r) = exact_root(base, d) {
                    return pow(Num::Exact(r), Num::int(n as i64));
                }
            }
        }
    }
    let (x, y) = (a.f()?, b.f()?);
    if x < 0.0 && y.fract() != 0.0 {
        return Err(CalcError::Domain("No real root of a negative number"));
    }
    if x == 0.0 { approx(x.powf(y)) } else { approx_nonzero(x.powf(y)) }
}

/// The exact `k`th root of `r`, when there is one.
fn exact_root(r: &BigRational, k: u32) -> Option<BigRational> {
    if k == 0 || r.is_negative() && k % 2 == 0 {
        return None;
    }
    let root = |n: &BigInt| {
        let m = n.abs().nth_root(k);
        (m.pow(k) == n.abs()).then(|| if n.is_negative() { -m } else { m })
    };
    Some(BigRational::new(root(r.numer())?, root(r.denom())?))
}

fn sqrt(a: Num) -> Result<Num, CalcError> {
    if let Num::Exact(r) = &a {
        if r.is_negative() {
            return Err(CalcError::Domain("No real square root of a negative number"));
        }
        if let Some(s) = exact_root(r, 2) {
            return Ok(Num::Exact(s));
        }
        if !r.is_zero() {
            return approx(root_by_parts(r, 2));
        }
    }
    let x = a.f()?;
    if x < 0.0 {
        return Err(CalcError::Domain("No real square root of a negative number"));
    }
    approx(x.sqrt())
}

fn factorial(a: Num) -> Result<Num, CalcError> {
    let n = match &a {
        Num::Exact(r) => whole(r).and_then(|n| n.to_u64()),
        Num::Approx(f) if f.fract() == 0.0 && *f >= 0.0 => Some(*f as u64),
        Num::Approx(_) => None,
    };
    let Some(n) = n else { return Err(CalcError::Domain("Factorial needs a whole number, 0 or more")) };
    if n > MAX_FACTORIAL {
        return Err(CalcError::TooLarge);
    }
    let mut p = BigInt::one();
    for i in 2..=n {
        p *= i;
    }
    let p = Num::Exact(BigRational::from_integer(p));
    Ok(if a.is_exact() { p } else { Num::Approx(p.f()?) })
}

/// `x` degrees as a whole number of degrees in 0..360, when it is one.
fn whole_degrees(x: &Num) -> Option<i64> {
    let Num::Exact(r) = x else { return None };
    let d = whole(r)?;
    d.mod_floor(&BigInt::from(360)).to_i64()
}

#[derive(Clone, Copy)]
enum Trig {
    Sin,
    Cos,
    Tan,
}

fn trig(t: Trig, x: Num, angle: Angle) -> Result<Num, CalcError> {
    if angle == Angle::Degrees {
        // The angles people type most come out exact: sin 30 is 0.5, not
        // 0.49999999999999994, and cos 90 is 0, not 6.1e-17.
        if let Some(d) = whole_degrees(&x) {
            let half = || Num::Exact(BigRational::new(BigInt::from(1), BigInt::from(2)));
            let sin = |d: i64| match d {
                0 | 180 => Some(Num::int(0)),
                90 => Some(Num::int(1)),
                270 => Some(Num::int(-1)),
                30 | 150 => Some(half()),
                210 | 330 => Some(neg(half())),
                _ => None,
            };
            let exact = match t {
                Trig::Sin => sin(d),
                Trig::Cos => sin((d + 90) % 360),
                Trig::Tan => match d {
                    90 | 270 => return Err(CalcError::Domain("Tangent is not defined there")),
                    0 | 180 => Some(Num::int(0)),
                    45 | 225 => Some(Num::int(1)),
                    135 | 315 => Some(Num::int(-1)),
                    _ => None,
                },
            };
            if let Some(v) = exact {
                return Ok(v);
            }
        }
    }
    let mut r = x.f()?;
    if angle == Angle::Degrees {
        r = (r % 360.0).to_radians();
    }
    let v = match t {
        Trig::Sin => r.sin(),
        Trig::Cos => r.cos(),
        Trig::Tan => r.tan(),
    };
    // What is left of a float's rounding at a zero of the function.
    approx(if v.abs() < 1e-15 { 0.0 } else { v })
}

fn inverse_trig(t: Trig, x: Num, angle: Angle) -> Result<Num, CalcError> {
    let v = x.f()?;
    let r = match t {
        Trig::Sin | Trig::Cos if !(-1.0..=1.0).contains(&v) => {
            return Err(CalcError::Domain("Only defined from -1 to 1"));
        }
        Trig::Sin => v.asin(),
        Trig::Cos => v.acos(),
        Trig::Tan => v.atan(),
    };
    if angle == Angle::Degrees {
        let d = r.to_degrees();
        // asin 0.5 is 30 exactly, not 30.000000000000004.
        let near = d.round();
        if (d - near).abs() < 1e-9 {
            return Ok(Num::int(near as i64));
        }
        return approx(d);
    }
    approx(r)
}

fn log(x: Num, base: Option<f64>) -> Result<Num, CalcError> {
    // log10 of an exact power of ten is exact.
    if base == Some(10.0) {
        if let Num::Exact(r) = &x {
            for (n, d, sign) in [(r.numer(), r.denom(), 1i64), (r.denom(), r.numer(), -1)] {
                if n.is_positive() && d.is_one() {
                    let s = n.to_string();
                    if s.len() > 1 && s.starts_with('1') && s[1..].bytes().all(|b| b == b'0') {
                        return Ok(Num::int(sign * (s.len() as i64 - 1)));
                    }
                    if s == "1" {
                        return Ok(Num::int(0));
                    }
                }
            }
        }
    }
    let v = match &x {
        Num::Exact(r) if r.is_positive() => {
            // ln m + k ln 2, without making the value a float first.
            let (m, k) = parts(r);
            let ln = m.ln() + k as f64 * std::f64::consts::LN_2;
            return approx(match base {
                Some(b) => ln / b.ln(),
                None => ln,
            });
        }
        x => x.f()?,
    };
    if v <= 0.0 {
        return Err(CalcError::Domain("Logarithms need a number above 0"));
    }
    approx(match base {
        Some(b) if b == 10.0 => v.log10(),
        Some(b) => v.log(b),
        None => v.ln(),
    })
}

fn func(name: &str, x: Num, angle: Angle) -> Result<Num, CalcError> {
    match name {
        "sin" => trig(Trig::Sin, x, angle),
        "cos" => trig(Trig::Cos, x, angle),
        "tan" => trig(Trig::Tan, x, angle),
        "asin" => inverse_trig(Trig::Sin, x, angle),
        "acos" => inverse_trig(Trig::Cos, x, angle),
        "atan" => inverse_trig(Trig::Tan, x, angle),
        "ln" => log(x, None),
        "log" => log(x, Some(10.0)),
        "log2" => log(x, Some(2.0)),
        "sqrt" | "√" => sqrt(x),
        "cbrt" | "∛" => match &x {
            Num::Exact(r) => match exact_root(r, 3) {
                Some(c) => Ok(Num::Exact(c)),
                None if r.is_negative() => approx(-root_by_parts(&-r.clone(), 3)),
                None => approx(root_by_parts(r, 3)),
            },
            Num::Approx(f) => approx(f.cbrt()),
        },
        "abs" => Ok(match x {
            Num::Exact(r) => Num::Exact(r.abs()),
            Num::Approx(f) => Num::Approx(f.abs()),
        }),
        "exp" => approx_nonzero(x.f()?.exp()),
        _ => Err(CalcError::Syntax { at: 0, what: "Unknown function" }),
    }
}

const FUNCS: &[&str] = &["asin", "acos", "atan", "sin", "cos", "tan", "log2", "ln", "log", "sqrt", "cbrt", "abs", "exp"];

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(Num),
    Name(String),
    /// One of + - * / ^ ! % ( ) √ ∛, `mod` as 'm'.
    Op(char),
}

fn lex(s: &str) -> Result<Vec<(usize, Tok)>, CalcError> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = s[i..].chars().next().ok_or(CalcError::Syntax { at: i, what: "Not a sum" })?;
        let at = i;
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        if c.is_ascii_digit() || c == '.' {
            let (r, n) = number(&s[i..], at)?;
            out.push((at, Tok::Num(r)));
            i += n;
            continue;
        }
        if c.is_ascii_alphabetic() || c == 'π' {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric()) {
                j += 1;
            }
            let word = if c == 'π' { j = i + c.len_utf8(); "pi".to_string() } else { s[i..j].to_ascii_lowercase() };
            i = j;
            // "sin30" and "2pi" are read as the parts they start with.
            out.extend(split_word(&word, at)?);
            continue;
        }
        let op = match c {
            '+' | '-' | '−' => if c == '−' { '-' } else { c },
            '*' | '×' | '·' => '*',
            '/' | '÷' => '/',
            '^' | '!' | '%' | '(' | ')' | '√' | '∛' => c,
            _ => return Err(CalcError::Syntax { at, what: "Not a sum" }),
        };
        out.push((at, Tok::Op(op)));
        i += c.len_utf8();
    }
    Ok(out)
}

/// A word of letters and digits as names: known functions and constants
/// first, longest first; digits after a function are its argument.
fn split_word(word: &str, at: usize) -> Result<Vec<(usize, Tok)>, CalcError> {
    let mut out = Vec::new();
    let mut rest = word;
    let mut pos = at;
    while !rest.is_empty() {
        if rest.as_bytes()[0].is_ascii_digit() {
            let (r, n) = number(rest, pos)?;
            out.push((pos, Tok::Num(r)));
            rest = &rest[n..];
            pos += n;
            continue;
        }
        let name = FUNCS.iter().chain(&["ans", "pi", "mod", "e"]).find(|n| rest.starts_with(**n))
            .ok_or(CalcError::Syntax { at: pos, what: "Unknown name" })?;
        out.push((pos, if *name == "mod" { Tok::Op('m') } else { Tok::Name(name.to_string()) }));
        rest = &rest[name.len()..];
        pos += name.len();
    }
    Ok(out)
}

/// A decimal number at the start of `s` (`12`, `1.5`, `.5`, `2e10`,
/// `1.5E-3`), exactly, and how many bytes it took. `at` is where `s` is in
/// the input, for the error.
fn number(s: &str, at: usize) -> Result<(Num, usize), CalcError> {
    let wrong = CalcError::Syntax { at, what: "A number is written wrong" };
    let b = s.as_bytes();
    let mut i = 0;
    let mut digits = String::new();
    let mut scale: i64 = 0;
    let mut dot = false;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.' && !dot) {
        if b[i] == b'.' {
            dot = true;
        } else {
            digits.push(b[i] as char);
            if dot {
                scale += 1;
            }
        }
        i += 1;
        if digits.len() > MAX_INPUT {
            return Err(CalcError::TooLong);
        }
    }
    if digits.is_empty() {
        return Err(wrong);
    }
    // An exponent only when a digit follows: "2e" is 2 × e.
    let mut exp: i64 = 0;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        let neg = j < b.len() && b[j] == b'-';
        if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
            j += 1;
        }
        let start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > start {
            // Past 9 digits the exponent is out of every range anyway.
            let d = s[start..j].trim_start_matches('0');
            exp = if d.len() > 9 { i64::MAX / 2 } else { d.parse::<i64>().unwrap_or(0) };
            if neg {
                exp = -exp;
            }
            i = j;
        }
    }
    let n: BigInt = digits.parse().map_err(|_| wrong)?;
    if n.is_zero() {
        return Ok((Num::int(0), i));
    }
    let e = exp - scale;
    if e.unsigned_abs() > 1200 {
        return Err(if e > 0 { CalcError::TooLarge } else { CalcError::TooSmall });
    }
    let ten = BigInt::from(10).pow(e.unsigned_abs() as u32);
    let r = if e >= 0 { BigRational::from_integer(n * ten) } else { BigRational::new(n, ten) };
    Ok((checked(r)?, i))
}

struct Parser<'a> {
    toks: &'a [(usize, Tok)],
    i: usize,
    depth: usize,
    angle: Angle,
    ans: &'a Num,
    end: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i).map(|(_, t)| t)
    }

    fn at(&self) -> usize {
        self.toks.get(self.i).map(|(a, _)| *a).unwrap_or(self.end)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Op(c)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn deeper(&mut self) -> Result<(), CalcError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(CalcError::TooDeep);
        }
        Ok(())
    }

    fn expr(&mut self) -> Result<Num, CalcError> {
        self.deeper()?;
        let mut v = self.term()?;
        loop {
            if self.eat('+') {
                v = add(v, self.term()?)?;
            } else if self.eat('-') {
                v = add(v, neg(self.term()?))?;
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(v)
    }

    fn term(&mut self) -> Result<Num, CalcError> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') {
                v = mul(v, self.unary()?)?;
            } else if self.eat('/') {
                v = div(v, self.unary()?)?;
            } else if self.eat('m') {
                v = modulo(v, self.unary()?)?;
            } else if matches!(self.peek(), Some(Tok::Name(_)) | Some(Tok::Op('(')) | Some(Tok::Op('√')) | Some(Tok::Op('∛'))) {
                // 2π, 2(3 + 1), 3 sin 30: side by side is times.
                v = mul(v, self.power()?)?;
            } else {
                break;
            }
        }
        Ok(v)
    }

    fn unary(&mut self) -> Result<Num, CalcError> {
        if self.eat('-') {
            self.deeper()?;
            let v = neg(self.unary()?);
            self.depth -= 1;
            return Ok(v);
        }
        if self.eat('+') {
            self.deeper()?;
            let v = self.unary()?;
            self.depth -= 1;
            return Ok(v);
        }
        self.power()
    }

    /// `a ^ b`, to the right: 2^3^2 is 2^9, and -2^2 is -(2^2).
    fn power(&mut self) -> Result<Num, CalcError> {
        let base = self.postfix()?;
        if self.eat('^') {
            self.deeper()?;
            let e = self.unary()?;
            self.depth -= 1;
            return pow(base, e);
        }
        Ok(base)
    }

    fn postfix(&mut self) -> Result<Num, CalcError> {
        let mut v = self.primary()?;
        loop {
            if self.eat('!') {
                v = factorial(v)?;
            } else if self.eat('%') {
                v = div(v, Num::int(100))?;
            } else {
                return Ok(v);
            }
        }
    }

    fn primary(&mut self) -> Result<Num, CalcError> {
        let at = self.at();
        let Some((_, t)) = self.toks.get(self.i).cloned() else {
            return Err(CalcError::Syntax { at, what: "The sum ends too soon" });
        };
        self.i += 1;
        match t {
            Tok::Num(r) => Ok(r),
            Tok::Op('(') => {
                let v = self.expr()?;
                if !self.eat(')') {
                    return Err(CalcError::Syntax { at: self.at(), what: "A bracket isn't closed" });
                }
                Ok(v)
            }
            Tok::Op(c @ ('√' | '∛')) => {
                self.deeper()?;
                let x = self.unary()?;
                self.depth -= 1;
                func(if c == '√' { "sqrt" } else { "cbrt" }, x, self.angle)
            }
            Tok::Name(n) => match n.as_str() {
                "pi" => Ok(Num::Approx(std::f64::consts::PI)),
                "e" => Ok(Num::Approx(std::f64::consts::E)),
                "ans" => Ok(self.ans.clone()),
                f => {
                    // sin 30, sin(30), sin 30^2 is sin(900): the argument
                    // is the power that follows.
                    self.deeper()?;
                    let x = self.unary()?;
                    self.depth -= 1;
                    func(f, x, self.angle).map_err(|e| match e {
                        CalcError::Syntax { what, .. } => CalcError::Syntax { at, what },
                        e => e,
                    })
                }
            },
            Tok::Op(')') => Err(CalcError::Syntax { at, what: "A bracket closes with none open" }),
            Tok::Op(_) => Err(CalcError::Syntax { at, what: "A number is missing" }),
        }
    }
}

/// Works out `input`. `ans` is what `ans` stands for (the last answer).
pub fn eval(input: &str, angle: Angle, ans: &Num) -> Result<Num, CalcError> {
    if input.len() > MAX_INPUT {
        return Err(CalcError::TooLong);
    }
    let toks = lex(input)?;
    if toks.is_empty() {
        return Err(CalcError::Empty);
    }
    let mut p = Parser { toks: &toks, i: 0, depth: 0, angle, ans, end: input.len() };
    let v = p.expr()?;
    if p.i < toks.len() {
        let what = if toks[p.i].1 == Tok::Op(')') { "A bracket closes with none open" } else { "Something is missing between these" };
        return Err(CalcError::Syntax { at: p.at(), what });
    }
    Ok(v)
}

fn ten_pow(n: u32) -> BigInt {
    BigInt::from(10).pow(n)
}

/// `r` with `digits` significant digits: whole numbers of up to
/// [`WHOLE_DIGITS`] digits in full, otherwise positional from 1e-6 up to
/// 1e21 and `1.5e25` outside it, without trailing zeros.
pub fn show_ratio(r: &BigRational, digits: usize) -> String {
    if r.is_zero() {
        return "0".into();
    }
    let sign = if r.is_negative() { "-" } else { "" };
    let a = r.abs();
    if let Some(n) = whole(&a) {
        let s = n.to_string();
        if s.len() <= WHOLE_DIGITS {
            return format!("{sign}{s}");
        }
        // A long whole number: its leading digits, rounded, straight from
        // its decimal form (no big powers of ten on every keystroke).
        let digits = digits.max(1);
        let mut m: BigInt = s[..digits].parse().unwrap_or_default();
        let mut e = s.len() as i64 - 1;
        if s.as_bytes()[digits] >= b'5' {
            m += 1;
            if m >= ten_pow(digits as u32) {
                m /= 10;
                e += 1;
            }
        }
        return scientific(sign, &m.to_string(), e);
    }
    // e10 = floor(log10(a)), from the digit counts and then exactly.
    let mut e = a.numer().to_string().len() as i64 - a.denom().to_string().len() as i64;
    let pow10 = |e: i64| -> BigRational {
        if e >= 0 { BigRational::from_integer(ten_pow(e as u32)) } else { BigRational::new(BigInt::one(), ten_pow((-e) as u32)) }
    };
    while a >= pow10(e + 1) {
        e += 1;
    }
    while a < pow10(e) {
        e -= 1;
    }
    let digits = digits.max(1);
    // m = round(a × 10^(digits-1-e)), half away from zero.
    let scaled = &a * pow10(digits as i64 - 1 - e);
    let mut m = (scaled + BigRational::new(BigInt::one(), BigInt::from(2))).floor().to_integer();
    if m >= ten_pow(digits as u32) {
        m /= 10;
        e += 1;
    }
    let ds = m.to_string();
    let ds = ds.trim_end_matches('0');
    let ds = if ds.is_empty() { "0" } else { ds };
    if (-6..21).contains(&e) {
        if e >= 0 {
            let e = e as usize;
            if ds.len() <= e + 1 {
                format!("{sign}{ds}{}", "0".repeat(e + 1 - ds.len()))
            } else {
                format!("{sign}{}.{}", &ds[..e + 1], &ds[e + 1..])
            }
        } else {
            format!("{sign}0.{}{ds}", "0".repeat((-e - 1) as usize))
        }
    } else {
        scientific(sign, ds, e)
    }
}

/// `d.ddd…e{e}` from the significant digits `ds`, trailing zeros dropped.
fn scientific(sign: &str, ds: &str, e: i64) -> String {
    let ds = ds.trim_end_matches('0');
    let ds = if ds.is_empty() { "0" } else { ds };
    let (h, t) = ds.split_at(1);
    let t = if t.is_empty() { String::new() } else { format!(".{t}") };
    format!("{sign}{h}{t}e{e}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(s: &str) -> String {
        match eval(s, Angle::Degrees, &Num::int(0)) {
            Ok(v) => v.show(),
            Err(e) => format!("error: {e}"),
        }
    }

    #[test]
    fn sums_are_exact() {
        assert_eq!(show("0.1 + 0.2"), "0.3");
        assert_eq!(show("1/3*3"), "1");
        assert_eq!(show("1/3"), "0.333333333333333");
        assert_eq!(show("2/3"), "0.666666666666667");
        assert_eq!(show("10 - 0.01"), "9.99");
        assert_eq!(show("2^64"), "18446744073709551616");
        assert_eq!(show("-2^2"), "-4");
        assert_eq!(show("2^3^2"), "512");
        assert_eq!(show("2^-2"), "0.25");
        assert_eq!(show("(1 + 2) × 3 ÷ 4"), "2.25");
        assert_eq!(show("7 mod 3"), "1");
        assert_eq!(show("-1 mod 12"), "11");
        assert_eq!(show("50%"), "0.5");
        assert_eq!(show("5!"), "120");
        assert_eq!(show("1.5e3"), "1500");
        assert_eq!(show("2e"), show("2*e"));
        assert_eq!(show("1e-9"), "1e-9");
        assert_eq!(show("123456789 * 987654321"), "121932631112635269");
    }

    #[test]
    fn functions_and_exact_angles() {
        assert_eq!(show("sin 30"), "0.5");
        assert_eq!(show("sin(30)"), "0.5");
        assert_eq!(show("cos 90"), "0");
        assert_eq!(show("sin 180"), "0");
        assert_eq!(show("cos 60"), "0.5");
        assert_eq!(show("tan 45"), "1");
        assert_eq!(show("sin 390"), "0.5");
        assert_eq!(show("asin 0.5"), "30");
        assert_eq!(show("sqrt 16"), "4");
        assert_eq!(show("√(9/4)"), "1.5");
        assert_eq!(show("sqrt 2"), "1.4142135623731");
        assert_eq!(show("8^(1/3)"), "2");
        assert_eq!(show("log 1000"), "3");
        assert_eq!(show("log 0.01"), "-2");
        assert_eq!(show("ln e"), "1");
        assert_eq!(show("2pi"), show("2*pi"));
        assert_eq!(show("abs(-3)"), "3");
        assert_eq!(eval("sin pi", Angle::Radians, &Num::int(0)).unwrap().show(), "0");
    }

    #[test]
    fn mistakes_have_words() {
        assert_eq!(show("1/0"), "error: Can't divide by zero");
        assert_eq!(show("0^-1"), "error: Can't divide by zero");
        assert_eq!(show("sqrt(-1)"), "error: No real square root of a negative number");
        assert_eq!(show("ln 0"), "error: Logarithms need a number above 0");
        assert_eq!(show("tan 90"), "error: Tangent is not defined there");
        assert_eq!(show("asin 2"), "error: Only defined from -1 to 1");
        assert_eq!(show("(1 + 2"), "error: A bracket isn't closed");
        assert_eq!(show("1 + 2)"), "error: A bracket closes with none open");
        assert_eq!(show("1 +"), "error: The sum ends too soon");
        assert_eq!(show("1 2"), "error: Something is missing between these");
        assert_eq!(show("foo"), "error: Unknown name");
        assert_eq!(show("1 $ 2"), "error: Not a sum");
        assert_eq!(show("1.2.3"), "error: Something is missing between these");
        assert_eq!(show(""), "error: Nothing to work out");
        assert_eq!(show("(-1)^0.5"), "error: No real root of a negative number");
        assert_eq!(show("2.5!"), "error: Factorial needs a whole number, 0 or more");
    }

    #[test]
    fn nothing_typed_can_run_away() {
        // Length, nesting, powers and factorials are all bounded.
        assert_eq!(eval(&"1+".repeat(600), Angle::Degrees, &Num::int(0)), Err(CalcError::TooLong));
        assert_eq!(eval(&format!("{}1{}", "(".repeat(100), ")".repeat(100)), Angle::Degrees, &Num::int(0)), Err(CalcError::TooDeep));
        assert_eq!(eval(&"-".repeat(200), Angle::Degrees, &Num::int(0)), Err(CalcError::TooDeep));
        assert_eq!(eval(&"sqrt ".repeat(100), Angle::Degrees, &Num::int(0)), Err(CalcError::TooDeep));
        assert_eq!(eval("2^2^2^2^2^2", Angle::Degrees, &Num::int(0)), Err(CalcError::TooLarge));
        assert_eq!(eval("10^100000000000", Angle::Degrees, &Num::int(0)), Err(CalcError::TooLarge));
        assert_eq!(eval("1000!", Angle::Degrees, &Num::int(0)), Err(CalcError::TooLarge));
        assert_eq!(eval("1e1201", Angle::Degrees, &Num::int(0)), Err(CalcError::TooLarge));
        assert_eq!(eval("1e99999999999", Angle::Degrees, &Num::int(0)), Err(CalcError::TooLarge));
        assert_eq!(eval("1e-1201", Angle::Degrees, &Num::int(0)), Err(CalcError::TooSmall));
        assert_eq!(show("0e99999"), "0");
        assert_eq!(show("1e1200 / 1e1199"), "10");
        // A huge but float-sized power becomes a float, not an error.
        assert_eq!(show("2^2000"), "1.14813069527425e602");
        // 400! is exact and shown with significant digits.
        assert!(show("400!").starts_with("6.40345228466239e868"));
        // Repeated exact division stays bounded: it falls back to a float.
        let v = eval("1/3/3/3/3/3/3/3/3/3/3", Angle::Degrees, &Num::int(0)).unwrap();
        assert!(v.is_exact());
        assert_eq!(show("∛-27"), "-3");
        assert_eq!(show("cbrt 2"), "1.25992104989487");
    }

    #[test]
    fn floats_near_their_limits() {
        // Review M1: a large exact value made a float on its own side.
        assert_eq!(show("ln(1e305)"), "702.288453363184");
        assert_eq!(show("sqrt(3e302)"), "1.73205080756888e151");
        assert_eq!(show("1e305/3 + pi"), "3.33333333333333e304");
        assert_eq!(show("2^1010*1.5 + e"), "1.64583722063811e304");
        // L1: past a float's top is too large, not undefined.
        assert_eq!(show("1e1000*1e1000"), "error: Too large to work out");
        assert_eq!(show("400!*400!"), "error: Too large to work out");
        assert_eq!(show("sin(1e1000)"), "error: Too large to work out");
        assert_eq!(show("200.0! + pi"), "error: Too large to work out");
        // L2: under a float's bottom is too small, not 0.
        assert_eq!(show("(1/3)^2048*(1/7)^2048"), "error: Too small to show (not zero, but under 1e-308)");
        assert_eq!(show("1e-1000*1e-1000"), "error: Too small to show (not zero, but under 1e-308)");
        assert_eq!(show("exp(-1000)"), "error: Too small to show (not zero, but under 1e-308)");
        assert_eq!(show("0 * 1e1000 * pi"), "0");
        // L3: a power's size is e × log2 of the base, not its bit count.
        assert!(eval("3^2500", Angle::Degrees, &Num::int(0)).unwrap().is_exact());
        assert_eq!(show("2^4000/3^2500"), "207417720342.07");
        // L4: a literal past the bounds says why.
        assert_eq!(show("1e1201"), "error: Too large to work out");
        // L7: logs and roots of values past a float's range.
        assert_eq!(show("ln(1e1200/7)"), "2761.1562014438");
        assert_eq!(show("log(1e1200/7)"), "1199.15490195999");
        assert_eq!(show("log2(2^4000/3)"), "3998.41503749928");
        assert_eq!(show("sqrt(1e601/3)"), "1.82574185835055e300");
        assert_eq!(show("cbrt(-1e900/7)"), "-5.2275795857471e299");
        assert_eq!(show("ln(1e-1200/7)"), "-2765.04802174191");
    }

    #[test]
    fn ans_is_the_last_answer() {
        let a = eval("6*7", Angle::Degrees, &Num::int(0)).unwrap();
        assert_eq!(eval("ans + 1", Angle::Degrees, &a).unwrap().show(), "43");
        assert_eq!(eval("2ans", Angle::Degrees, &a).unwrap().show(), "84");
    }

    #[test]
    fn numbers_are_shown_plainly() {
        let r = |n: i64, d: i64| BigRational::new(BigInt::from(n), BigInt::from(d));
        assert_eq!(show_ratio(&r(1, 8), 15), "0.125");
        assert_eq!(show_ratio(&r(-5, 2), 15), "-2.5");
        assert_eq!(show_ratio(&r(1, 10_000_000), 15), "1e-7");
        assert_eq!(show_ratio(&r(1, 1_000_000), 15), "0.000001");
        assert_eq!(show_ratio(&r(999_999_999_999_999_999, 1000), 15), "1000000000000000");
        assert_eq!(show_ratio(&r(2, 3), 3), "0.667");
        assert_eq!(Num::Approx(0.1 + 0.2).show(), "0.3");
        assert_eq!(Num::Approx(1e300).show(), "1e300");
    }
}
