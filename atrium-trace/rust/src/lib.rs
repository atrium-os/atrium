//! Cross-boundary tracing — Rust side. Mirrors atrium_trace.h's userspace flavor:
//! emits Chrome Trace Format (catapult) JSON to `$ATRIUM_TRACE_FILE.<pid>` when
//! the env var is set; no-op otherwise.
//!
//! Output is mergeable with C-side outputs via atrium-trace/scripts/merge_traces.py.
//!
//! Usage:
//!     atrium_trace::begin("guest.render_to_buffer");
//!     ...work...
//!     atrium_trace::end("guest.render_to_buffer");
//!     atrium_trace::instant("guest.fence_signaled");
//!
//! The static FILE is initialized once on first emit and reused for the
//! lifetime of the process. `flush()` is implicit via line-buffering; the
//! `_end` sentinel emitted by other tracers isn't needed since the merger
//! tolerates partial output.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static FILE: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

fn file() -> Option<&'static Mutex<BufWriter<File>>> {
    FILE.get_or_init(|| {
        let env = std::env::var("ATRIUM_TRACE_FILE").ok()?;
        let pid = std::process::id();
        let path = format!("{env}.{pid}");
        let f = File::create(&path).ok()?;
        let mut bw = BufWriter::new(f);
        let _ = writeln!(bw, "[");
        Some(Mutex::new(bw))
    })
    .as_ref()
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

const MAX_TRACE_NAME_LEN: usize = 128;

fn sanitize_phase(ph: char) -> char {
    match ph {
        'B' | 'E' | 'X' | 'i' | 'I' | 'C' | 'b' | 'n' | 'e' | 's' | 't' | 'f' | 'M' => ph,
        _ => 'i',
    }
}

fn sanitize_trace_char(c: char) -> Option<char> {
    match c {
        '"' | '\\' => Some('_'),
        c if (c as u32) < 0x20 || c as u32 == 0x7f => None,
        c => Some(c),
    }
}

fn sanitize_trace_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_TRACE_NAME_LEN));
    for c in name.chars() {
        let Some(mapped) = sanitize_trace_char(c) else {
            continue;
        };
        if out.len() + mapped.len_utf8() > MAX_TRACE_NAME_LEN {
            break;
        }
        out.push(mapped);
    }
    out
}

fn parse_thread_id_debug(s: &str) -> u64 {
    parse_thread_id_debug_bytes(s.as_bytes())
}

fn parse_thread_id_debug_bytes(b: &[u8]) -> u64 {
    let prefix = b"ThreadId(";
    if b.len() <= prefix.len() + 1 {
        return 0;
    }
    let mut i = 0usize;
    while i < prefix.len() {
        if b[i] != prefix[i] {
            return 0;
        }
        i += 1;
    }
    if b[b.len() - 1] != b')' {
        return 0;
    }
    let digits = &b[prefix.len()..b.len() - 1];
    if digits.is_empty() {
        return 0;
    }
    let mut acc: u64 = 0;
    let mut j = 0usize;
    while j < digits.len() {
        let d = digits[j];
        if d < b'0' || d > b'9' {
            return 0;
        }
        acc = match acc.checked_mul(10).and_then(|v| v.checked_add((d - b'0') as u64)) {
            Some(v) => v,
            None => return 0,
        };
        j += 1;
    }
    acc
}

fn tid() -> u64 {
    let id = std::thread::current().id();
    let s = format!("{id:?}");
    parse_thread_id_debug(&s)
}

pub fn emit(name: &str, ph: char) {
    emit_id(name, ph, 0);
}

pub fn emit_id(name: &str, ph: char, id: u64) {
    if let Some(m) = file() {
        let ts = now_us();
        let pid = std::process::id();
        let tid = tid();
        let safe_name = sanitize_trace_name(name);
        let safe_ph = sanitize_phase(ph);
        if let Ok(mut g) = m.lock() {
            if id != 0 {
                let _ = writeln!(
                    g,
                    "{{\"name\":\"{safe_name}\",\"ph\":\"{safe_ph}\",\"ts\":{ts},\"pid\":{pid},\"tid\":{tid},\"args\":{{\"id\":{id}}}}},"
                );
            } else {
                let _ = writeln!(
                    g,
                    "{{\"name\":\"{safe_name}\",\"ph\":\"{safe_ph}\",\"ts\":{ts},\"pid\":{pid},\"tid\":{tid}}},"
                );
            }
            let _ = g.flush();
        }
    }
}

pub fn begin(name: &str) { emit(name, 'B'); }
pub fn end(name: &str)   { emit(name, 'E'); }
pub fn instant(name: &str) { emit(name, 'i'); }
pub fn begin_id(name: &str, id: u64)   { emit_id(name, 'B', id); }
pub fn end_id(name: &str, id: u64)     { emit_id(name, 'E', id); }
pub fn instant_id(name: &str, id: u64) { emit_id(name, 'i', id); }

/// RAII scope guard. Drop emits 'E'.
pub struct Scope {
    name: &'static str,
}

impl Scope {
    pub fn new(name: &'static str) -> Self {
        emit(name, 'B');
        Self { name }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        emit(self.name, 'E');
    }
}

#[cfg(test)]
mod w24_tests {
    use super::*;

    #[test]
    fn sanitize_trace_name_escapes_json_and_caps_length() {
        assert_eq!(sanitize_trace_name("paint\"\\frame\n"), "paint__frame");
        let long = "x".repeat(MAX_TRACE_NAME_LEN + 20);
        assert_eq!(sanitize_trace_name(&long).len(), MAX_TRACE_NAME_LEN);
    }

    #[test]
    fn sanitize_phase_accepts_known_and_defaults_to_i() {
        assert_eq!(sanitize_phase('B'), 'B');
        assert_eq!(sanitize_phase('E'), 'E');
        assert_eq!(sanitize_phase('"'), 'i');
        assert_eq!(sanitize_phase('\n'), 'i');
    }

    #[test]
    fn parse_thread_id_debug_parses_valid_and_rejects_malformed() {
        assert_eq!(parse_thread_id_debug("ThreadId(42)"), 42);
        assert_eq!(parse_thread_id_debug("ThreadId()"), 0);
        assert_eq!(parse_thread_id_debug("ThreadId(abc)"), 0);
        assert_eq!(parse_thread_id_debug("other"), 0);
        assert_eq!(parse_thread_id_debug("ThreadId(99999999999999999999999)"), 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn trace_sanitize_phase_always_valid_ascii() {
        let ph: char = kani::any();
        let out = sanitize_phase(ph);
        assert!(out.is_ascii());
        assert!(out != '"' && out != '\\');
        assert!((out as u32) >= 0x20 && (out as u32) != 0x7f);
    }

    #[kani::proof]
    fn trace_sanitize_name_json_safe_and_bounded() {
        let c: char = kani::any();
        if let Some(m) = sanitize_trace_char(c) {
            assert!(m != '"' && m != '\\');
            assert!((m as u32) >= 0x20 && (m as u32) != 0x7f);
        }
        assert!(MAX_TRACE_NAME_LEN == 128);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn trace_parse_thread_id_debug_never_panics() {
        let raw: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let _ = parse_thread_id_debug_bytes(&raw[..len]);
        assert_eq!(parse_thread_id_debug("ThreadId(42)"), 42);
    }
}
