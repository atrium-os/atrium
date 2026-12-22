//! calc: Calculator's engine as a command (calculator.md §5).
//!
//!   calc 'sqrt 2 * 3'                 # one sum: prints 4.24264068711929
//!   calc --rad 'sin(pi/2)'            # angles in radians (degrees by default)
//!   calc --prog --hex 'ff & ~0x0f'    # programmer mode, numbers read in hex
//!   calc --prog --bits 8 --unsigned '200 + 100'
//!   calc --json '1/3'                 # one JSON object per sum
//!   calc                              # no sum given: one per line from stdin;
//!                                     # `ans` is the line before's answer
//!
//! Exit status 1 if any sum could not be worked out, 2 for a bad option.

use std::io::{BufRead, Read, Write};

use atrium_calc::engine::MAX_INPUT;
use atrium_calc::prog::{self, Base, Word};
use atrium_calc::session::{Mode, Session};

fn usage() -> ! {
    eprintln!("usage: calc [--deg|--rad] [--prog [--bits 8|16|32|64] [--unsigned] [--bin|--oct|--dec|--hex]] [--json] [SUM...]");
    std::process::exit(2)
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// One sum: its line of output, and whether it was worked out.
fn one(s: &mut Session, input: &str, json: bool) -> (String, bool) {
    s.input = input.to_string();
    s.equals();
    let ok = s.shown.is_ok();
    let line = match (&s.shown, json) {
        (Ok(r), false) => r.clone(),
        (Err(e), false) => format!("calc: {input}: {e}"),
        (Ok(r), true) if s.mode == Mode::Programmer => {
            let v = s.prog_ans;
            let w = s.word;
            format!(
                "{{\"input\":{},\"result\":{},\"dec\":{},\"hex\":{},\"oct\":{},\"bin\":{},\"bits\":{},\"signed\":{}}}",
                json_str(input), json_str(r),
                json_str(&prog::show(v, w, Base::Dec)), json_str(&prog::show(v, w, Base::Hex).replace(' ', "")),
                json_str(&prog::show(v, w, Base::Oct)), json_str(&prog::show(v, w, Base::Bin).replace(' ', "")),
                w.bits, w.signed,
            )
        }
        (Ok(r), true) => format!("{{\"input\":{},\"result\":{},\"exact\":{}}}", json_str(input), json_str(r), s.ans.is_exact()),
        (Err(e), true) => format!("{{\"input\":{},\"error\":{}}}", json_str(input), json_str(e)),
    };
    (line, ok)
}

fn main() {
    let mut s = Session::default();
    let mut json = false;
    let mut bits = 64;
    let mut signed = true;
    let mut sums = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--deg" => s.set_angle(atrium_calc::engine::Angle::Degrees),
            "--rad" => s.set_angle(atrium_calc::engine::Angle::Radians),
            "--prog" => s.set_mode(Mode::Programmer),
            "--bits" => bits = args.next().and_then(|b| b.parse().ok()).unwrap_or_else(|| usage()),
            "--unsigned" => signed = false,
            "--bin" => s.base = Base::Bin,
            "--oct" => s.base = Base::Oct,
            "--dec" => s.base = Base::Dec,
            "--hex" => s.base = Base::Hex,
            "--json" => json = true,
            "--" => sums.extend(args.by_ref()),
            "-h" | "--help" => usage(),
            // A sum may start with a minus: only these words are options.
            _ => sums.push(a),
        }
    }
    s.set_word(Word::new(bits, signed).unwrap_or_else(|| usage()));

    let out = std::io::stdout();
    let mut out = out.lock();
    let mut failed = false;
    let mut emit = |line: String, ok: bool, out: &mut dyn Write| {
        failed |= !ok;
        let r = if ok || json { writeln!(out, "{line}") } else { eprintln!("{line}"); Ok(()) };
        if r.is_err() {
            std::process::exit(1);
        }
    };
    if sums.is_empty() {
        let stdin = std::io::stdin();
        let mut stdin = stdin.lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            // A line is read only up to the longest sum, plus one byte to
            // tell it was longer; the rest of it is passed over.
            let n = match (&mut stdin).take(MAX_INPUT as u64 + 1).read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    eprintln!("calc: {e}");
                    std::process::exit(1);
                }
            };
            if n > MAX_INPUT && line.last() != Some(&b'\n') {
                let mut skip = Vec::new();
                while matches!((&mut stdin).take(64 * 1024).read_until(b'\n', &mut skip), Ok(n) if n > 0 && skip.last() != Some(&b'\n')) {
                    skip.clear();
                }
                let why = atrium_calc::engine::CalcError::TooLong.to_string();
                let l = if json { format!("{{\"error\":{}}}", json_str(&why)) } else { format!("calc: {why}") };
                emit(l, false, &mut out);
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let (l, ok) = one(&mut s, text, json);
            emit(l, ok, &mut out);
        }
    } else {
        for sum in &sums {
            let (l, ok) = one(&mut s, sum, json);
            emit(l, ok, &mut out);
        }
    }
    drop(emit);
    std::process::exit(if failed { 1 } else { 0 });
}
