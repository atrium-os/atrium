//! Hardened pure-Rust Excalidraw v2 (`.excalidraw`) JSON reader.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker with zero external JSON parser dependencies.
//! Enforces strict hostile-input bounds before allocation (`MAX_EXCALIDRAW_BYTES`,
//! `MAX_JSON_DEPTH`, `MAX_JSON_TOKENS`, `MAX_ELEMENTS`, `MAX_POINTS_PER_ELEMENT`,
//! `MAX_TEXT_BYTES`, finite coordinates, no NUL/control bytes, safe lone-surrogate
//! handling) and strictly allowlists `https://`, `http://`, and `mailto:` links
//! (neutralizing any other scheme with a fixed path-free `Kind::Inert` note and
//! zero URL leakage).

use std::collections::HashMap;

use officina_diagram::containers::sync_cells_from_structure;
use officina_diagram::hyperlinks::is_safe_external_url;
use officina_diagram::model::*;
use officina_diagram::routing::set_manual_waypoints;
use officina_diagram::units::PT_PER_IN;

use super::*;
use crate::mermaid::read::parse_color_value;
use crate::report::{Kind, Report};

/// Margin around normalized content on the fitted Visio page (inches).
const PAGE_MARGIN_IN: f64 = 0.5;
/// Maximum fitted page dimension in inches (guards against huge canvas coordinates).
const MAX_PAGE_IN: f64 = 200.0;
/// Maximum group IDs preserved per Excalidraw element.
const MAX_GROUP_IDS_PER_ELEMENT: usize = 16;
/// Maximum byte length for element IDs, type names, color tokens, and link candidates.
const MAX_SHORT_STR_BYTES: usize = 4_096;

/// Import statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub connects: u64,
}

// ── Bounded pure-Rust RFC 8259 streaming JSON parser ─────────────────────────

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
    depth: usize,
    tokens: usize,
    had_lone_surrogate: bool,
    had_stripped_ctrl: bool,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            pos: 0,
            depth: 0,
            tokens: 0,
            had_lone_surrogate: false,
            had_stripped_ctrl: false,
        }
    }

    #[inline]
    fn bump_token(&mut self) -> Result<(), ExcalidrawError> {
        self.tokens = self.tokens.saturating_add(1);
        if self.tokens > MAX_JSON_TOKENS {
            return Err(ExcalidrawError::Limit(
                "Excalidraw JSON exceeds MAX_JSON_TOKENS".into(),
            ));
        }
        Ok(())
    }

    #[inline]
    fn enter_container(&mut self) -> Result<(), ExcalidrawError> {
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_JSON_DEPTH {
            return Err(ExcalidrawError::Limit(
                "Excalidraw JSON nesting exceeds MAX_JSON_DEPTH".into(),
            ));
        }
        Ok(())
    }

    #[inline]
    fn leave_container(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    #[inline]
    fn skip_ws(&mut self) {
        while let Some(&b) = self.src.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.src.get(self.pos).copied()
    }

    fn expect_byte(&mut self, want: u8) -> Result<(), ExcalidrawError> {
        self.skip_ws();
        match self.src.get(self.pos).copied() {
            Some(b) if b == want => {
                self.pos += 1;
                self.bump_token()
            }
            Some(_) => Err(ExcalidrawError::Json(format!(
                "expected '{}' at byte {}",
                want as char, self.pos
            ))),
            None => Err(ExcalidrawError::Json(format!(
                "unexpected end of input while expecting '{}'",
                want as char
            ))),
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, ExcalidrawError> {
        let slice = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| ExcalidrawError::Json("truncated \\uXXXX escape".into()))?;
        let mut val = 0u16;
        for &b in slice {
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => {
                    return Err(ExcalidrawError::Json(
                        "invalid hex digit in \\uXXXX escape".into(),
                    ))
                }
            };
            val = (val << 4) | d;
        }
        self.pos += 4;
        Ok(val)
    }

    fn push_bounded(out: &mut String, ch: char, max_bytes: usize, truncated: &mut bool) {
        if *truncated {
            return;
        }
        let len = ch.len_utf8();
        if out.len().saturating_add(len) <= max_bytes {
            out.push(ch);
        } else {
            *truncated = true;
        }
    }

    fn parse_string_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<(String, bool), ExcalidrawError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        let mut truncated = false;

        loop {
            let start = self.pos;
            while let Some(&b) = self.src.get(self.pos) {
                if b == b'"' || b == b'\\' {
                    break;
                }
                if b < 0x20 {
                    return Err(ExcalidrawError::Json(
                        "unescaped control character in JSON string".into(),
                    ));
                }
                self.pos += 1;
            }
            if self.pos > start && !truncated {
                let run = std::str::from_utf8(&self.src[start..self.pos])
                    .map_err(|_| ExcalidrawError::InvalidUtf8)?;
                if out.len().saturating_add(run.len()) <= max_bytes {
                    out.push_str(run);
                } else {
                    for ch in run.chars() {
                        Self::push_bounded(&mut out, ch, max_bytes, &mut truncated);
                        if truncated {
                            break;
                        }
                    }
                }
            }
            let Some(&b) = self.src.get(self.pos) else {
                return Err(ExcalidrawError::Json("unterminated JSON string".into()));
            };
            if b == b'"' {
                self.pos += 1;
                return Ok((out, truncated));
            }
            // Escape sequence (`\`).
            self.pos += 1;
            let Some(&esc) = self.src.get(self.pos) else {
                return Err(ExcalidrawError::Json("truncated JSON escape".into()));
            };
            self.pos += 1;
            match esc {
                b'"' => Self::push_bounded(&mut out, '"', max_bytes, &mut truncated),
                b'\\' => Self::push_bounded(&mut out, '\\', max_bytes, &mut truncated),
                b'/' => Self::push_bounded(&mut out, '/', max_bytes, &mut truncated),
                b'n' => Self::push_bounded(&mut out, '\n', max_bytes, &mut truncated),
                b'r' => Self::push_bounded(&mut out, '\r', max_bytes, &mut truncated),
                b't' => Self::push_bounded(&mut out, '\t', max_bytes, &mut truncated),
                b'b' | b'f' => {
                    self.had_stripped_ctrl = true;
                }
                b'u' => {
                    let code = self.parse_hex4()?;
                    let ch = if (0xD800..=0xDBFF).contains(&code) {
                        // High surrogate: combine with immediately following low surrogate if present.
                        if self.src.get(self.pos..self.pos + 2) == Some(b"\\u") {
                            let saved = self.pos;
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let combined = 0x10000
                                    + (((code as u32) - 0xD800) << 10)
                                    + ((low as u32) - 0xDC00);
                                char::from_u32(combined).unwrap_or('\u{FFFD}')
                            } else {
                                // Next \uXXXX is not a low surrogate: rewind so it is processed normally.
                                self.pos = saved;
                                self.had_lone_surrogate = true;
                                '\u{FFFD}'
                            }
                        } else {
                            self.had_lone_surrogate = true;
                            '\u{FFFD}'
                        }
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        self.had_lone_surrogate = true;
                        '\u{FFFD}'
                    } else if code == 0 || (code < 0x20 && !matches!(code, 0x09 | 0x0A | 0x0D)) {
                        self.had_stripped_ctrl = true;
                        continue;
                    } else {
                        char::from_u32(code as u32).unwrap_or('\u{FFFD}')
                    };
                    Self::push_bounded(&mut out, ch, max_bytes, &mut truncated);
                }
                _ => {
                    return Err(ExcalidrawError::Json(
                        "invalid escape sequence in JSON string".into(),
                    ))
                }
            }
        }
    }

    fn skip_string(&mut self) -> Result<(), ExcalidrawError> {
        self.expect_byte(b'"')?;
        loop {
            let Some(&b) = self.src.get(self.pos) else {
                return Err(ExcalidrawError::Json("unterminated JSON string".into()));
            };
            if b == b'"' {
                self.pos += 1;
                return Ok(());
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(&esc) = self.src.get(self.pos) else {
                    return Err(ExcalidrawError::Json("truncated JSON escape".into()));
                };
                self.pos += 1;
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        let _ = self.parse_hex4()?;
                    }
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "invalid escape sequence in JSON string".into(),
                        ))
                    }
                }
            } else if b < 0x20 {
                return Err(ExcalidrawError::Json(
                    "unescaped control character in JSON string".into(),
                ));
            } else {
                self.pos += 1;
            }
        }
    }

    fn parse_number(&mut self) -> Result<f64, ExcalidrawError> {
        self.skip_ws();
        self.bump_token()?;
        let start = self.pos;

        if self.src.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.src.get(self.pos).copied() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
            }
            _ => return Err(ExcalidrawError::Json("invalid JSON number".into())),
        }
        if self.src.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return Err(ExcalidrawError::Json(
                    "expected digit after decimal point".into(),
                ));
            }
            while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if matches!(self.src.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.src.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return Err(ExcalidrawError::Json("expected digit in exponent".into()));
            }
            while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }

        let s = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| ExcalidrawError::InvalidUtf8)?;
        let v = s
            .parse::<f64>()
            .map_err(|_| ExcalidrawError::Json("unparseable JSON number".into()))?;
        if !v.is_finite() {
            return Err(ExcalidrawError::Bad(
                "non-finite JSON number (NaN/Inf)".into(),
            ));
        }
        Ok(v)
    }

    fn parse_bool(&mut self) -> Result<bool, ExcalidrawError> {
        self.skip_ws();
        self.bump_token()?;
        if self.src.get(self.pos..self.pos + 4) == Some(b"true") {
            self.pos += 4;
            Ok(true)
        } else if self.src.get(self.pos..self.pos + 5) == Some(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(ExcalidrawError::Json("expected JSON boolean".into()))
        }
    }

    fn parse_null(&mut self) -> Result<(), ExcalidrawError> {
        self.skip_ws();
        self.bump_token()?;
        if self.src.get(self.pos..self.pos + 4) == Some(b"null") {
            self.pos += 4;
            Ok(())
        } else {
            Err(ExcalidrawError::Json("expected JSON null".into()))
        }
    }

    fn skip_value(&mut self) -> Result<(), ExcalidrawError> {
        match self.peek() {
            Some(b'"') => self.skip_string(),
            Some(b'-' | b'0'..=b'9') => {
                let _ = self.parse_number()?;
                Ok(())
            }
            Some(b't' | b'f') => {
                let _ = self.parse_bool()?;
                Ok(())
            }
            Some(b'n') => self.parse_null(),
            Some(b'{') => {
                self.expect_byte(b'{')?;
                self.enter_container()?;
                if self.peek() == Some(b'}') {
                    self.expect_byte(b'}')?;
                    self.leave_container();
                    return Ok(());
                }
                loop {
                    self.skip_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value()?;
                    match self.peek() {
                        Some(b',') => {
                            self.expect_byte(b',')?;
                        }
                        Some(b'}') => {
                            self.expect_byte(b'}')?;
                            self.leave_container();
                            return Ok(());
                        }
                        _ => {
                            return Err(ExcalidrawError::Json(
                                "expected ',' or '}' in JSON object".into(),
                            ))
                        }
                    }
                }
            }
            Some(b'[') => {
                self.expect_byte(b'[')?;
                self.enter_container()?;
                if self.peek() == Some(b']') {
                    self.expect_byte(b']')?;
                    self.leave_container();
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    match self.peek() {
                        Some(b',') => {
                            self.expect_byte(b',')?;
                        }
                        Some(b']') => {
                            self.expect_byte(b']')?;
                            self.leave_container();
                            return Ok(());
                        }
                        _ => {
                            return Err(ExcalidrawError::Json(
                                "expected ',' or ']' in JSON array".into(),
                            ))
                        }
                    }
                }
            }
            Some(_) => Err(ExcalidrawError::Json(format!(
                "unexpected token at byte {}",
                self.pos
            ))),
            None => Err(ExcalidrawError::Json("unexpected end of JSON input".into())),
        }
    }

    fn parse_nullable_string(
        &mut self,
        max_bytes: usize,
    ) -> Result<Option<(String, bool)>, ExcalidrawError> {
        match self.peek() {
            Some(b'n') => {
                self.parse_null()?;
                Ok(None)
            }
            Some(b'"') => Ok(Some(self.parse_string_bounded(max_bytes)?)),
            _ => {
                self.skip_value()?;
                Ok(None)
            }
        }
    }

    fn parse_opt_number(&mut self) -> Result<Option<f64>, ExcalidrawError> {
        match self.peek() {
            Some(b'n') => {
                self.parse_null()?;
                Ok(None)
            }
            Some(b'-' | b'0'..=b'9') => Ok(Some(self.parse_number()?)),
            _ => {
                self.skip_value()?;
                Ok(None)
            }
        }
    }

    fn parse_roundness(&mut self) -> Result<(bool, Option<f64>), ExcalidrawError> {
        match self.peek() {
            Some(b'n') => {
                self.parse_null()?;
                Ok((false, None))
            }
            Some(b'{') => {
                self.expect_byte(b'{')?;
                self.enter_container()?;
                let mut val: Option<f64> = None;
                if self.peek() != Some(b'}') {
                    loop {
                        let (k, _) = self.parse_string_bounded(64)?;
                        self.expect_byte(b':')?;
                        if k == "value" {
                            if let Some(n) = self.parse_opt_number()? {
                                if n.is_finite() && n > 0.0 && n <= MAX_COORD_PX {
                                    val = Some(n);
                                }
                            }
                        } else {
                            self.skip_value()?;
                        }
                        match self.peek() {
                            Some(b',') => self.expect_byte(b',')?,
                            Some(b'}') => break,
                            _ => {
                                return Err(ExcalidrawError::Json(
                                    "expected ',' or '}' in roundness object".into(),
                                ))
                            }
                        }
                    }
                }
                self.expect_byte(b'}')?;
                self.leave_container();
                Ok((true, val))
            }
            _ => {
                self.skip_value()?;
                Ok((false, None))
            }
        }
    }

    fn parse_binding(&mut self) -> Result<Option<String>, ExcalidrawError> {
        match self.peek() {
            Some(b'n') => {
                self.parse_null()?;
                Ok(None)
            }
            Some(b'{') => {
                self.expect_byte(b'{')?;
                self.enter_container()?;
                let mut el_id: Option<String> = None;
                if self.peek() != Some(b'}') {
                    loop {
                        let (k, _) = self.parse_string_bounded(64)?;
                        self.expect_byte(b':')?;
                        if k == "elementId" {
                            if let Some((s, _)) = self.parse_nullable_string(MAX_SHORT_STR_BYTES)? {
                                if !s.is_empty() {
                                    el_id = Some(s);
                                }
                            }
                        } else {
                            self.skip_value()?;
                        }
                        match self.peek() {
                            Some(b',') => self.expect_byte(b',')?,
                            Some(b'}') => break,
                            _ => {
                                return Err(ExcalidrawError::Json(
                                    "expected ',' or '}' in binding object".into(),
                                ))
                            }
                        }
                    }
                }
                self.expect_byte(b'}')?;
                self.leave_container();
                Ok(el_id)
            }
            _ => {
                self.skip_value()?;
                Ok(None)
            }
        }
    }

    fn parse_points(&mut self) -> Result<Vec<(f64, f64)>, ExcalidrawError> {
        if self.peek() != Some(b'[') {
            self.skip_value()?;
            return Ok(Vec::new());
        }
        self.expect_byte(b'[')?;
        self.enter_container()?;
        let mut pts = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                if pts.len() >= MAX_POINTS_PER_ELEMENT {
                    return Err(ExcalidrawError::Limit(
                        "Excalidraw element points exceed MAX_POINTS_PER_ELEMENT".into(),
                    ));
                }
                if self.peek() == Some(b'[') {
                    self.expect_byte(b'[')?;
                    self.enter_container()?;
                    let mut x = None;
                    let mut y = None;
                    let mut idx = 0usize;
                    if self.peek() != Some(b']') {
                        loop {
                            if idx == 0 {
                                x = Some(self.parse_number()?);
                            } else if idx == 1 {
                                y = Some(self.parse_number()?);
                            } else {
                                self.skip_value()?;
                            }
                            idx += 1;
                            match self.peek() {
                                Some(b',') => self.expect_byte(b',')?,
                                Some(b']') => break,
                                _ => {
                                    return Err(ExcalidrawError::Json(
                                        "expected ',' or ']' in point tuple".into(),
                                    ))
                                }
                            }
                        }
                    }
                    self.expect_byte(b']')?;
                    self.leave_container();
                    let (Some(px), Some(py)) = (x, y) else {
                        return Err(ExcalidrawError::Bad(
                            "Excalidraw point tuple missing x or y".into(),
                        ));
                    };
                    if !px.is_finite()
                        || !py.is_finite()
                        || px.abs() > MAX_COORD_PX
                        || py.abs() > MAX_COORD_PX
                    {
                        return Err(ExcalidrawError::Bad(
                            "Excalidraw point coordinate out of bounds".into(),
                        ));
                    }
                    pts.push((px, py));
                } else {
                    self.skip_value()?;
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b']') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or ']' in points array".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b']')?;
        self.leave_container();
        Ok(pts)
    }

    fn parse_group_ids(&mut self) -> Result<Vec<String>, ExcalidrawError> {
        if self.peek() != Some(b'[') {
            self.skip_value()?;
            return Ok(Vec::new());
        }
        self.expect_byte(b'[')?;
        self.enter_container()?;
        let mut out = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                if out.len() < MAX_GROUP_IDS_PER_ELEMENT {
                    if let Some((gid, _)) = self.parse_nullable_string(128)? {
                        if !gid.is_empty() {
                            out.push(gid);
                        }
                    }
                } else {
                    self.skip_value()?;
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b']') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or ']' in groupIds array".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b']')?;
        self.leave_container();
        Ok(out)
    }

    fn parse_element(&mut self) -> Result<RawElement, ExcalidrawError> {
        self.expect_byte(b'{')?;
        self.enter_container()?;
        let mut el = RawElement::default();
        if self.peek() != Some(b'}') {
            loop {
                let (key, _) = self.parse_string_bounded(128)?;
                self.expect_byte(b':')?;
                match key.as_str() {
                    "id" => {
                        if let Some((s, _)) = self.parse_nullable_string(MAX_SHORT_STR_BYTES)? {
                            el.id = s;
                        }
                    }
                    "type" => {
                        if let Some((s, _)) = self.parse_nullable_string(128)? {
                            el.el_type = s;
                        }
                    }
                    "x" => {
                        if let Some(v) = self.parse_opt_number()? {
                            el.x = v;
                        }
                    }
                    "y" => {
                        if let Some(v) = self.parse_opt_number()? {
                            el.y = v;
                        }
                    }
                    "width" => {
                        if let Some(v) = self.parse_opt_number()? {
                            el.width = v;
                        }
                    }
                    "height" => {
                        if let Some(v) = self.parse_opt_number()? {
                            el.height = v;
                        }
                    }
                    "angle" => {
                        if let Some(v) = self.parse_opt_number()? {
                            el.angle = v;
                        }
                    }
                    "strokeColor" => {
                        if let Some((s, _)) = self.parse_nullable_string(128)? {
                            el.stroke_color = Some(s);
                        }
                    }
                    "backgroundColor" => {
                        if let Some((s, _)) = self.parse_nullable_string(128)? {
                            el.background_color = Some(s);
                        }
                    }
                    "fillStyle" => {
                        if let Some((s, _)) = self.parse_nullable_string(64)? {
                            el.fill_style = Some(s);
                        }
                    }
                    "strokeWidth" => {
                        el.stroke_width = self.parse_opt_number()?;
                    }
                    "strokeStyle" => {
                        if let Some((s, _)) = self.parse_nullable_string(64)? {
                            el.stroke_style = Some(s);
                        }
                    }
                    "opacity" => {
                        el.opacity = self.parse_opt_number()?;
                    }
                    "roundness" => {
                        let (has_r, r_val) = self.parse_roundness()?;
                        el.has_roundness = has_r;
                        el.roundness_value = r_val;
                    }
                    "points" => {
                        el.points = self.parse_points()?;
                    }
                    "text" => {
                        if let Some((s, trunc)) = self.parse_nullable_string(MAX_TEXT_BYTES)? {
                            el.text = Some(s);
                            el.text_truncated = trunc;
                        }
                    }
                    "fontSize" => {
                        el.font_size = self.parse_opt_number()?;
                    }
                    "fontFamily" => {
                        if let Some(n) = self.parse_opt_number()? {
                            if n.is_finite() && (0.0..=100.0).contains(&n) {
                                el.font_family = Some(n.round() as u32);
                            }
                        }
                    }
                    "textAlign" => {
                        if let Some((s, _)) = self.parse_nullable_string(32)? {
                            el.text_align = Some(s);
                        }
                    }
                    "verticalAlign" => {
                        if let Some((s, _)) = self.parse_nullable_string(32)? {
                            el.vertical_align = Some(s);
                        }
                    }
                    "containerId" => {
                        el.container_id = self
                            .parse_nullable_string(MAX_SHORT_STR_BYTES)?
                            .map(|(s, _)| s)
                            .filter(|s| !s.is_empty());
                    }
                    "startBinding" => {
                        el.start_binding = self.parse_binding()?;
                    }
                    "endBinding" => {
                        el.end_binding = self.parse_binding()?;
                    }
                    "startArrowhead" => {
                        el.start_arrowhead = Some(
                            self.parse_nullable_string(64)?
                                .map(|(s, _)| s)
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    "endArrowhead" => {
                        el.end_arrowhead = Some(
                            self.parse_nullable_string(64)?
                                .map(|(s, _)| s)
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    "frameId" => {
                        el.frame_id = self
                            .parse_nullable_string(MAX_SHORT_STR_BYTES)?
                            .map(|(s, _)| s)
                            .filter(|s| !s.is_empty());
                    }
                    "groupIds" => {
                        el.group_ids = self.parse_group_ids()?;
                    }
                    "link" => {
                        // Read up to MAX_SHORT_STR_BYTES + 1 and retain `link_truncated` so
                        // links exceeding MAX_HYPERLINK_BYTES (even with leading whitespace)
                        // are refused cleanly rather than silently truncated.
                        if let Some((s, trunc)) =
                            self.parse_nullable_string(MAX_SHORT_STR_BYTES + 1)?
                        {
                            el.link = Some(s);
                            el.link_truncated = trunc;
                        } else {
                            el.link = None;
                            el.link_truncated = false;
                        }
                    }
                    "isDeleted" => {
                        if matches!(self.peek(), Some(b't' | b'f')) {
                            el.is_deleted = self.parse_bool()?;
                        } else {
                            self.skip_value()?;
                        }
                    }
                    "name" => {
                        if let Some((s, _)) = self.parse_nullable_string(MAX_NAME_BYTES)? {
                            el.name = Some(s);
                        }
                    }
                    _ => {
                        self.skip_value()?;
                    }
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b'}') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or '}' in Excalidraw element".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b'}')?;
        self.leave_container();

        if !el.x.is_finite()
            || !el.y.is_finite()
            || !el.width.is_finite()
            || !el.height.is_finite()
            || !el.angle.is_finite()
            || el.x.abs() > MAX_COORD_PX
            || el.y.abs() > MAX_COORD_PX
            || el.width.abs() > MAX_COORD_PX
            || el.height.abs() > MAX_COORD_PX
        {
            return Err(ExcalidrawError::Bad(
                "Excalidraw element geometry out of bounds".into(),
            ));
        }
        Ok(el)
    }

    fn parse_elements_array(&mut self) -> Result<Vec<RawElement>, ExcalidrawError> {
        self.expect_byte(b'[')?;
        self.enter_container()?;
        let mut elements = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                if elements.len() >= MAX_ELEMENTS {
                    return Err(ExcalidrawError::Limit(
                        "Excalidraw elements exceed MAX_ELEMENTS".into(),
                    ));
                }
                if self.peek() == Some(b'{') {
                    elements.push(self.parse_element()?);
                } else {
                    self.skip_value()?;
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b']') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or ']' in elements array".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b']')?;
        self.leave_container();
        Ok(elements)
    }

    fn parse_app_state(&mut self) -> Result<Option<String>, ExcalidrawError> {
        if self.peek() != Some(b'{') {
            self.skip_value()?;
            return Ok(None);
        }
        self.expect_byte(b'{')?;
        self.enter_container()?;
        let mut view_bg: Option<String> = None;
        if self.peek() != Some(b'}') {
            loop {
                let (k, _) = self.parse_string_bounded(128)?;
                self.expect_byte(b':')?;
                if k == "viewBackgroundColor" {
                    if let Some((s, _)) = self.parse_nullable_string(64)? {
                        view_bg = Some(s);
                    }
                } else {
                    self.skip_value()?;
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b'}') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or '}' in appState object".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b'}')?;
        self.leave_container();
        Ok(view_bg)
    }

    fn parse_root(&mut self) -> Result<ParsedDoc, ExcalidrawError> {
        self.expect_byte(b'{')?;
        self.enter_container()?;
        let mut doc = ParsedDoc::default();
        if self.peek() != Some(b'}') {
            loop {
                let (key, _) = self.parse_string_bounded(128)?;
                self.expect_byte(b':')?;
                match key.as_str() {
                    "type" => {
                        doc.doc_type = self
                            .parse_nullable_string(64)?
                            .map(|(s, _)| s);
                    }
                    "elements" => {
                        if self.peek() == Some(b'[') {
                            doc.elements = self.parse_elements_array()?;
                        } else {
                            return Err(ExcalidrawError::Bad(
                                "Excalidraw \"elements\" must be a JSON array".into(),
                            ));
                        }
                    }
                    "appState" => {
                        doc.view_bg = self.parse_app_state()?;
                    }
                    _ => {
                        self.skip_value()?;
                    }
                }
                match self.peek() {
                    Some(b',') => self.expect_byte(b',')?,
                    Some(b'}') => break,
                    _ => {
                        return Err(ExcalidrawError::Json(
                            "expected ',' or '}' in root Excalidraw object".into(),
                        ))
                    }
                }
            }
        }
        self.expect_byte(b'}')?;
        self.leave_container();
        self.skip_ws();
        if self.pos != self.src.len() {
            return Err(ExcalidrawError::Json(
                "trailing data after root Excalidraw JSON object".into(),
            ));
        }
        Ok(doc)
    }
}

#[derive(Debug, Default)]
struct ParsedDoc {
    doc_type: Option<String>,
    elements: Vec<RawElement>,
    view_bg: Option<String>,
}

#[derive(Debug, Default)]
struct RawElement {
    id: String,
    el_type: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    angle: f64,
    stroke_color: Option<String>,
    background_color: Option<String>,
    fill_style: Option<String>,
    stroke_width: Option<f64>,
    stroke_style: Option<String>,
    opacity: Option<f64>,
    has_roundness: bool,
    roundness_value: Option<f64>,
    points: Vec<(f64, f64)>,
    text: Option<String>,
    text_truncated: bool,
    font_size: Option<f64>,
    font_family: Option<u32>,
    text_align: Option<String>,
    vertical_align: Option<String>,
    container_id: Option<String>,
    start_binding: Option<String>,
    end_binding: Option<String>,
    start_arrowhead: Option<Option<String>>,
    end_arrowhead: Option<Option<String>>,
    frame_id: Option<String>,
    group_ids: Vec<String>,
    link: Option<String>,
    link_truncated: bool,
    is_deleted: bool,
    name: Option<String>,
}

// ── Coordinate & style helpers ───────────────────────────────────────────────

fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn normalized_rect_px(el: &RawElement) -> (f64, f64, f64, f64) {
    let x0 = el.x.min(el.x + el.width);
    let y0 = el.y.min(el.y + el.height);
    let w = el.width.abs();
    let h = el.height.abs();
    (x0, y0, w, h)
}

fn absolute_points_px(el: &RawElement) -> Vec<(f64, f64)> {
    if el.points.len() >= 2 {
        el.points
            .iter()
            .map(|&(dx, dy)| (el.x + dx, el.y + dy))
            .collect()
    } else if el.points.len() == 1 {
        let p0 = (el.x + el.points[0].0, el.y + el.points[0].1);
        let p1 = (el.x + el.width, el.y + el.height);
        vec![p0, p1]
    } else {
        vec![(el.x, el.y), (el.x + el.width, el.y + el.height)]
    }
}

fn font_family_name(id: Option<u32>) -> String {
    match id {
        Some(3) | Some(8) => "IBM Plex Mono".into(),
        _ => "IBM Plex Sans".into(),
    }
}

fn parse_h_align(raw: Option<&str>) -> HAlign {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("left") => HAlign::Left,
        Some("right") => HAlign::Right,
        _ => HAlign::Center,
    }
}

fn parse_v_align(raw: Option<&str>) -> VAlign {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("top") => VAlign::Top,
        Some("bottom") => VAlign::Bottom,
        _ => VAlign::Middle,
    }
}

fn parse_dash(raw: Option<&str>) -> DashPattern {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("dashed") => DashPattern::Dash,
        Some("dotted") => DashPattern::Dot,
        _ => DashPattern::Solid,
    }
}

fn parse_fill(bg_raw: Option<&str>, fill_style: Option<&str>) -> Fill {
    let Some(bg_str) = bg_raw else {
        return Fill::None;
    };
    let Some(color) = parse_color_value(bg_str) else {
        return Fill::None;
    };
    match fill_style.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("hachure") => Fill::Hatch {
            pattern: HatchPattern::Diag45,
            fg: color,
            bg: None,
            spacing_in: 0.125,
        },
        Some("cross-hatch") => Fill::Hatch {
            pattern: HatchPattern::CrossDiag,
            fg: color,
            bg: None,
            spacing_in: 0.125,
        },
        _ => Fill::Solid(color),
    }
}

fn parse_stroke_width_pt(raw: Option<f64>) -> f64 {
    let px = raw.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(2.0);
    if px <= 0.0 {
        0.0
    } else {
        (px * (PT_PER_IN / PX_PER_IN)).clamp(0.25, 48.0)
    }
}

fn parse_opacity(raw: Option<f64>) -> Option<f32> {
    let v = raw.filter(|n| n.is_finite())?;
    let clamped = (v / 100.0).clamp(0.0, 1.0) as f32;
    if clamped < 0.999 {
        Some(clamped)
    } else {
        None
    }
}

fn apply_group_ids(shape: &mut Shape, group_ids: &[String]) {
    if group_ids.is_empty() {
        return;
    }
    let clean: Vec<String> = group_ids
        .iter()
        .take(MAX_GROUP_IDS_PER_ELEMENT)
        .map(|g| {
            g.chars()
                .filter(|&c| c != ',' && !c.is_control())
                .take(128)
                .collect::<String>()
        })
        .filter(|g| !g.is_empty())
        .collect();
    if !clean.is_empty() {
        let joined = truncate_bytes(&clean.join(","), MAX_NAME_BYTES);
        shape
            .cells
            .insert(CELL_EXCALIDRAW_GROUPS.into(), Cell::str(joined));
    }
}

/// Strictly allowlists `https://`, `http://`, and `mailto:` links.
/// Any truncated or non-allowlisted link is neutralized with a fixed path-free
/// `Kind::Inert` report note and ZERO URL bytes retained anywhere.
/// When `only_if_empty` is `true`, a safe link is only attached if `shape.hyperlinks`
/// is empty, while any disallowed/truncated link is still reported as `Kind::Inert`.
fn apply_link(
    shape: &mut Shape,
    raw_link: Option<&str>,
    link_truncated: bool,
    only_if_empty: bool,
    report: &mut Report,
) {
    if link_truncated {
        report.note(Kind::Inert, "disallowed Excalidraw link scheme removed");
        return;
    }
    let Some(raw) = raw_link else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if is_safe_external_url(trimmed) {
        if !only_if_empty || shape.hyperlinks.is_empty() {
            shape.hyperlinks.push(Hyperlink {
                name: "Link1".into(),
                description: String::new(),
                address: trimmed.to_string(),
                sub_address: String::new(),
                new_window: true,
            });
        }
    } else {
        report.note(Kind::Inert, "disallowed Excalidraw link scheme removed");
    }
}

fn build_shape_text_from_text_el(el: &RawElement, report: &mut Report) -> (ShapeText, VAlign) {
    if el.text_truncated {
        report.note(
            Kind::Dropped,
            "oversized Excalidraw text truncated to MAX_TEXT_BYTES",
        );
    }
    let content = el.text.as_deref().unwrap_or("");
    let size_pt = el
        .font_size
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|px| (px * (PT_PER_IN / PX_PER_IN)).clamp(4.0, 200.0))
        .unwrap_or(15.0);
    let color = el
        .stroke_color
        .as_deref()
        .and_then(parse_color_value)
        .unwrap_or_else(|| Color::rgb(0x1E, 0x1E, 0x1E));
    let cs = CharStyle {
        ix: 0,
        font: font_family_name(el.font_family),
        size_pt,
        color,
        bold: false,
        italic: false,
        underline: false,
        strike: false,
    };
    let ps = ParaStyle {
        ix: 0,
        align: parse_h_align(el.text_align.as_deref()),
        ..Default::default()
    };
    let stxt = if content.is_empty() {
        ShapeText::default()
    } else {
        ShapeText {
            runs: vec![TextRun {
                text: content.to_string(),
                char_ix: 0,
                para_ix: 0,
                field_ix: None,
            }],
            char_styles: vec![cs],
            para_styles: vec![ps],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        }
    };
    (stxt, parse_v_align(el.vertical_align.as_deref()))
}

fn resolve_arrowhead(
    raw: Option<&Option<String>>,
    default_visio: u8,
    report: &mut Report,
) -> u8 {
    match raw {
        None => default_visio,
        Some(None) => 0,
        Some(Some(name)) => match excalidraw_arrow_to_visio(name) {
            Some(v) => v,
            None => {
                report.note(
                    Kind::Approximate,
                    "unknown Excalidraw arrowhead mapped to open arrow",
                );
                1
            }
        },
    }
}

fn is_supported_container_target(el_type: &str) -> bool {
    matches!(
        el_type,
        "rectangle" | "diamond" | "ellipse" | "frame" | "magicframe" | "arrow" | "line"
    )
}

/// Parses an Excalidraw v2 `.excalidraw` JSON byte slice into a native
/// [`officina_diagram::model::Diagram`] plus import statistics and fidelity report.
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), ExcalidrawError> {
    if data.len() > MAX_EXCALIDRAW_BYTES {
        return Err(ExcalidrawError::Limit(
            "Excalidraw input exceeds MAX_EXCALIDRAW_BYTES".into(),
        ));
    }
    let text = std::str::from_utf8(data).map_err(|_| ExcalidrawError::InvalidUtf8)?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    for &b in text.as_bytes() {
        if b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) {
            return Err(ExcalidrawError::ControlChar);
        }
    }

    let mut parser = JsonParser::new(text.as_bytes());
    let parsed = parser.parse_root()?;
    if parsed.doc_type.as_deref() != Some("excalidraw") {
        return Err(ExcalidrawError::Bad(
            "top-level JSON \"type\" must be \"excalidraw\"".into(),
        ));
    }

    let mut loaded = Loaded::default();
    if parser.had_lone_surrogate {
        loaded.report.note(
            Kind::Approximate,
            "unpaired UTF-16 surrogate in Excalidraw JSON replaced with U+FFFD",
        );
    }
    if parser.had_stripped_ctrl {
        loaded.report.note(
            Kind::Approximate,
            "escaped control character in Excalidraw JSON string removed",
        );
    }

    // Filter out deleted elements (`isDeleted: true`).
    let live: Vec<&RawElement> = parsed
        .elements
        .iter()
        .filter(|e| !e.is_deleted)
        .collect();

    // Index live container targets by Excalidraw element ID for bound text lookup.
    let mut live_by_id: HashMap<&str, usize> = HashMap::with_capacity(live.len());
    for (idx, el) in live.iter().enumerate() {
        if !el.id.is_empty() {
            live_by_id.entry(el.id.as_str()).or_insert(idx);
        }
    }

    // Separate bound text elements attached to a live container shape/connector.
    let mut bound_texts: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut is_bound_text = vec![false; live.len()];
    for (idx, el) in live.iter().enumerate() {
        if el.el_type == "text" {
            if let Some(cid) = el.container_id.as_deref() {
                if let Some(&target_idx) = live_by_id.get(cid) {
                    if target_idx != idx && is_supported_container_target(&live[target_idx].el_type)
                    {
                        bound_texts.entry(target_idx).or_default().push(idx);
                        is_bound_text[idx] = true;
                    }
                }
            }
        }
    }

    // Compute overall content bounding box across all live non-bound elements in CSS px.
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    let mut include_pt = |px: f64, py: f64| {
        if px.is_finite() && py.is_finite() {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
    };

    for (idx, el) in live.iter().enumerate() {
        if is_bound_text[idx] {
            continue;
        }
        match el.el_type.as_str() {
            "rectangle" | "diamond" | "ellipse" | "frame" | "magicframe" | "text" => {
                let (x0, y0, w, h) = normalized_rect_px(el);
                include_pt(x0, y0);
                include_pt(x0 + w.max(1.0), y0 + h.max(1.0));
            }
            "arrow" | "line" | "freedraw" => {
                for (px, py) in absolute_points_px(el) {
                    include_pt(px, py);
                }
            }
            _ => {}
        }
    }

    let (origin_x_px, origin_y_px, scale, page_w_in, page_h_in) =
        if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite() {
            let span_w_in = ((max_x - min_x) / PX_PER_IN).max(0.5);
            let span_h_in = ((max_y - min_y) / PX_PER_IN).max(0.5);
            let avail = MAX_PAGE_IN - 2.0 * PAGE_MARGIN_IN;
            let max_span = span_w_in.max(span_h_in);
            let sc = if max_span > avail {
                loaded.report.note(
                    Kind::Approximate,
                    "large Excalidraw canvas scaled down to fit page limits",
                );
                avail / max_span
            } else {
                1.0
            };
            let pw = (span_w_in * sc + 2.0 * PAGE_MARGIN_IN).clamp(4.0, MAX_PAGE_IN);
            let ph = (span_h_in * sc + 2.0 * PAGE_MARGIN_IN).clamp(3.0, MAX_PAGE_IN);
            (min_x, min_y, sc, pw, ph)
        } else {
            (0.0, 0.0, 1.0, 11.0, 8.5)
        };

    let map_pt_in = |px: f64, py: f64| -> (f64, f64) {
        let x_in = ((px - origin_x_px) * scale) / PX_PER_IN + PAGE_MARGIN_IN;
        let y_td_in = ((py - origin_y_px) * scale) / PX_PER_IN + PAGE_MARGIN_IN;
        (x_in, page_h_in - y_td_in)
    };

    let map_rect_in = |x_px: f64, y_px: f64, w_px: f64, h_px: f64| -> (f64, f64, f64, f64) {
        let x_in = ((x_px - origin_x_px) * scale) / PX_PER_IN + PAGE_MARGIN_IN;
        let w_in = ((w_px * scale) / PX_PER_IN).max(0.05);
        let h_in = ((h_px * scale) / PX_PER_IN).max(0.05);
        let y_top_td = ((y_px - origin_y_px) * scale) / PX_PER_IN + PAGE_MARGIN_IN;
        let y_in = page_h_in - (y_top_td + h_in);
        (x_in, y_in, w_in, h_in)
    };

    let mut doc = Diagram::new();
    doc.title = "Excalidraw Diagram".into();
    let mut page = Page::new(1, "Excalidraw");
    page.width_in = page_w_in;
    page.height_in = page_h_in;
    page.routing.route_style = 2; // straight by default for Excalidraw connectors

    if let Some(bg) = parsed.view_bg.as_deref() {
        let trimmed = bg.trim();
        if !trimmed.is_empty() && parse_color_value(trimmed).is_some() {
            page.cells.insert(
                CELL_EXCALIDRAW_BG.into(),
                Cell::str(truncate_bytes(trimmed, 64)),
            );
        }
    }

    // Assign ShapeIds for all live emitted elements (frames first, then 2D, then 1D).
    let mut frame_indices = Vec::new();
    let mut shape_2d_indices = Vec::new();
    let mut conn_1d_indices = Vec::new();

    for (idx, el) in live.iter().enumerate() {
        if is_bound_text[idx] {
            continue;
        }
        match el.el_type.as_str() {
            "frame" | "magicframe" => frame_indices.push(idx),
            "rectangle" | "diamond" | "ellipse" | "text" | "freedraw" => shape_2d_indices.push(idx),
            "arrow" | "line" => conn_1d_indices.push(idx),
            _ => {
                loaded.report.note(
                    Kind::Dropped,
                    "unsupported Excalidraw element type skipped",
                );
            }
        }
    }

    let mut sid_by_live_idx: HashMap<usize, ShapeId> = HashMap::with_capacity(live.len());
    let mut sid_by_ex_id: HashMap<&str, ShapeId> = HashMap::with_capacity(live.len());

    for &idx in frame_indices
        .iter()
        .chain(shape_2d_indices.iter())
        .chain(conn_1d_indices.iter())
    {
        let sid = doc.alloc_id();
        sid_by_live_idx.insert(idx, sid);
        let eid = live[idx].id.as_str();
        if !eid.is_empty() {
            sid_by_ex_id.entry(eid).or_insert(sid);
        }
    }

    // Track frame bounding boxes in Visio page inches for spatial fallback membership.
    let mut frame_boxes: Vec<(ShapeId, (f64, f64, f64, f64))> = Vec::with_capacity(frame_indices.len());
    let mut frame_members: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();

    // Helper to attach bound text elements to a built shape.
    let attach_bound_text = |sh: &mut Shape, live_idx: usize, report: &mut Report| {
        let Some(t_idxs) = bound_texts.get(&live_idx) else {
            return;
        };
        let mut combined_text = String::new();
        let mut first_cs: Option<CharStyle> = None;
        let mut first_ps: Option<ParaStyle> = None;
        let mut first_va: Option<VAlign> = None;

        for &tidx in t_idxs {
            let tel = live[tidx];
            let (stxt, va) = build_shape_text_from_text_el(tel, report);
            let piece = stxt.plain_string();
            if first_cs.is_none() {
                first_cs = stxt.char_styles.into_iter().next();
                first_ps = stxt.para_styles.into_iter().next();
                first_va = Some(va);
            }
            if !piece.is_empty() {
                if !combined_text.is_empty() {
                    combined_text.push('\n');
                }
                let remain = MAX_TEXT_BYTES.saturating_sub(combined_text.len());
                if piece.len() <= remain {
                    combined_text.push_str(&piece);
                } else {
                    combined_text.push_str(&truncate_bytes(&piece, remain));
                    report.note(
                        Kind::Dropped,
                        "oversized Excalidraw bound text truncated to MAX_TEXT_BYTES",
                    );
                }
            }
            // Always validate any link on bound text (recording `Kind::Inert` if disallowed
            // or oversized), and fall back to attaching a safe link only when parent has none.
            apply_link(sh, tel.link.as_deref(), tel.link_truncated, true, report);
        }
        if !combined_text.is_empty() {
            sh.text = ShapeText {
                runs: vec![TextRun {
                    text: combined_text,
                    char_ix: 0,
                    para_ix: 0,
                    field_ix: None,
                }],
                char_styles: vec![first_cs.unwrap_or_default()],
                para_styles: vec![first_ps.unwrap_or_default()],
                tabs: Vec::new(),
                fields: Vec::new(),
                xform: None,
            };
            if let Some(va) = first_va {
                sh.style.v_align = Some(va);
            }
        }
    };

    // 1. Emit Frame containers (painted behind members).
    for &idx in &frame_indices {
        let el = live[idx];
        let Some(&sid) = sid_by_live_idx.get(&idx) else {
            continue;
        };
        let (x0, y0, w, h) = normalized_rect_px(el);
        let (x_in, y_in, w_in, h_in) = map_rect_in(x0, y0, w, h);
        let mut sh = Shape::new_rect(sid, x_in, y_in, w_in, h_in);
        let frame_title = el
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Frame");
        sh.name = truncate_bytes(frame_title, MAX_NAME_BYTES);
        sh.xform.angle = -el.angle;

        let fill = parse_fill(el.background_color.as_deref(), el.fill_style.as_deref());
        let stroke_col = match el.stroke_color.as_deref() {
            Some(s) => parse_color_value(s),
            None => Some(Color::rgb(0x94, 0xA3, 0xB8)),
        };
        let stroke_w = parse_stroke_width_pt(el.stroke_width.or(Some(1.5)));
        sh.style.fill = Some(fill);
        sh.style.stroke = Some(Stroke {
            color: if stroke_w > 0.0 { stroke_col } else { None },
            width_pt: stroke_w,
            dash: parse_dash(el.stroke_style.as_deref()),
            rounding_in: if el.has_roundness {
                el.roundness_value
                    .map(|v| (v * scale / PX_PER_IN).min(w_in.min(h_in) * 0.5))
                    .unwrap_or_else(|| (w_in.min(h_in) * 0.08).clamp(0.04, 0.2))
            } else {
                0.0
            },
            ..Default::default()
        });
        sh.style.opacity = parse_opacity(el.opacity);
        sh.style.v_align = Some(VAlign::Top);
        sh.text = ShapeText {
            runs: vec![TextRun {
                text: frame_title.to_string(),
                char_ix: 0,
                para_ix: 0,
                field_ix: None,
            }],
            char_styles: vec![CharStyle {
                ix: 0,
                font: "IBM Plex Sans".into(),
                size_pt: 11.0,
                color: Color::rgb(0x33, 0x41, 0x55),
                bold: true,
                ..Default::default()
            }],
            para_styles: vec![ParaStyle {
                ix: 0,
                align: HAlign::Left,
                ..Default::default()
            }],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        sh.structure = Structure {
            kind: StructureKind::Container {
                margin_in: 0.25,
                lock_membership: false,
            },
            members: Vec::new(),
            relationships: None,
        };
        apply_link(&mut sh, el.link.as_deref(), el.link_truncated, false, &mut loaded.report);
        attach_bound_text(&mut sh, idx, &mut loaded.report);
        apply_group_ids(&mut sh, &el.group_ids);

        frame_boxes.push((sid, (x_in, y_in, x_in + w_in, y_in + h_in)));
        frame_members.entry(sid).or_default();

        // Support nested frames referencing a parent `frameId` (only referencing earlier-emitted
        // frames to keep the container hierarchy strictly acyclic).
        if let Some(pfid) = el.frame_id.as_deref() {
            if let Some(&parent_sid) = sid_by_ex_id.get(pfid) {
                if parent_sid != sid && frame_members.contains_key(&parent_sid) {
                    frame_members.entry(parent_sid).or_default().push(sid);
                }
            }
        }
        page.add_shape(sh);
    }

    // 2. Emit 2D shapes (`rectangle`, `diamond`, `ellipse`, standalone `text`, `freedraw`).
    for &idx in &shape_2d_indices {
        let el = live[idx];
        let Some(&sid) = sid_by_live_idx.get(&idx) else {
            continue;
        };

        let mut sh = if el.el_type == "freedraw" {
            let abs_pts = absolute_points_px(el);
            let in_pts: Vec<(f64, f64)> = abs_pts.iter().map(|&(px, py)| map_pt_in(px, py)).collect();
            let mut bx0 = f64::INFINITY;
            let mut by0 = f64::INFINITY;
            let mut bx1 = f64::NEG_INFINITY;
            let mut by1 = f64::NEG_INFINITY;
            for &(px, py) in &in_pts {
                bx0 = bx0.min(px);
                by0 = by0.min(py);
                bx1 = bx1.max(px);
                by1 = by1.max(py);
            }
            let bw = (bx1 - bx0).max(0.05);
            let bh = (by1 - by0).max(0.05);
            let mut s = Shape::new_rect(sid, bx0, by0, bw, bh);
            s.name = if el.id.is_empty() {
                format!("Freedraw.{sid}")
            } else {
                truncate_bytes(&el.id, MAX_NAME_BYTES)
            };
            s.xform.angle = -el.angle;
            let rows: Vec<GeomRow> = in_pts
                .iter()
                .enumerate()
                .map(|(k, &(px, py))| {
                    let lx = px - bx0;
                    let ly = py - by0;
                    if k == 0 {
                        GeomRow::MoveTo { x: lx, y: ly }
                    } else {
                        GeomRow::LineTo { x: lx, y: ly }
                    }
                })
                .collect();
            let fill = parse_fill(el.background_color.as_deref(), el.fill_style.as_deref());
            s.geoms = vec![GeomSection {
                ix: 0,
                no_fill: matches!(fill, Fill::None),
                rows,
                ..Default::default()
            }];
            let stroke_col = match el.stroke_color.as_deref() {
                Some(s) => parse_color_value(s),
                None => Some(Color::rgb(0x1E, 0x1E, 0x1E)),
            };
            let stroke_w = parse_stroke_width_pt(el.stroke_width);
            s.style.fill = Some(fill);
            s.style.stroke = Some(Stroke {
                color: if stroke_w > 0.0 { stroke_col } else { None },
                width_pt: stroke_w,
                cap: LineCap::Round,
                join: LineJoin::Round,
                dash: parse_dash(el.stroke_style.as_deref()),
                ..Default::default()
            });
            s.style.opacity = parse_opacity(el.opacity);
            s.cells
                .insert(CELL_EXCALIDRAW_TYPE.into(), Cell::str("freedraw"));
            s
        } else if el.el_type == "text" {
            let (x0, y0, w, h) = normalized_rect_px(el);
            let (x_in, y_in, w_in, h_in) = map_rect_in(x0, y0, w, h);
            let mut s = Shape::new_rect(sid, x_in, y_in, w_in, h_in);
            s.name = if el.id.is_empty() {
                format!("Text.{sid}")
            } else {
                truncate_bytes(&el.id, MAX_NAME_BYTES)
            };
            s.xform.angle = -el.angle;
            s.style.fill = Some(Fill::None);
            s.style.stroke = Some(Stroke::none());
            s.style.opacity = parse_opacity(el.opacity);
            let (stxt, va) = build_shape_text_from_text_el(el, &mut loaded.report);
            s.text = stxt;
            s.style.v_align = Some(va);
            s
        } else {
            let (x0, y0, w, h) = normalized_rect_px(el);
            let (x_in, y_in, w_in, h_in) = map_rect_in(x0, y0, w, h);
            let mut s = Shape::new_rect(sid, x_in, y_in, w_in, h_in);
            s.name = if el.id.is_empty() {
                format!("Shape.{sid}")
            } else {
                truncate_bytes(&el.id, MAX_NAME_BYTES)
            };
            s.xform.angle = -el.angle;

            match el.el_type.as_str() {
                "diamond" => {
                    s.geoms = vec![GeomSection {
                        ix: 0,
                        rows: vec![
                            GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.5, y: 1.0 },
                            GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.0 },
                        ],
                        ..Default::default()
                    }];
                }
                "ellipse" => {
                    s.geoms = vec![GeomSection::unit_ellipse(w_in, h_in)];
                }
                _ => {
                    s.geoms = vec![GeomSection::unit_rect()];
                }
            }

            let fill = parse_fill(el.background_color.as_deref(), el.fill_style.as_deref());
            let stroke_col = match el.stroke_color.as_deref() {
                Some(s) => parse_color_value(s),
                None => Some(Color::rgb(0x1E, 0x1E, 0x1E)),
            };
            let stroke_w = parse_stroke_width_pt(el.stroke_width);
            let rounding_in = if el.el_type == "rectangle" && el.has_roundness {
                el.roundness_value
                    .map(|v| (v * scale / PX_PER_IN).clamp(0.0, w_in.min(h_in) * 0.5))
                    .unwrap_or_else(|| (w_in.min(h_in) * 0.15).clamp(0.06, 0.35))
            } else {
                0.0
            };
            s.style.fill = Some(fill);
            s.style.stroke = Some(Stroke {
                color: if stroke_w > 0.0 { stroke_col } else { None },
                width_pt: stroke_w,
                dash: parse_dash(el.stroke_style.as_deref()),
                rounding_in,
                ..Default::default()
            });
            s.style.opacity = parse_opacity(el.opacity);
            apply_link(&mut s, el.link.as_deref(), el.link_truncated, false, &mut loaded.report);
            attach_bound_text(&mut s, idx, &mut loaded.report);
            s
        };

        apply_group_ids(&mut sh, &el.group_ids);
        if matches!(el.el_type.as_str(), "freedraw" | "text") {
            apply_link(&mut sh, el.link.as_deref(), el.link_truncated, false, &mut loaded.report);
        }

        // Determine frame container membership: explicit `frameId` first, else spatial enclosure.
        let mut assigned_frame: Option<ShapeId> = None;
        if let Some(fid) = el.frame_id.as_deref() {
            if let Some(&fsid) = sid_by_ex_id.get(fid) {
                if frame_members.contains_key(&fsid) && fsid != sid {
                    assigned_frame = Some(fsid);
                }
            }
        }
        if assigned_frame.is_none() && !frame_boxes.is_empty() {
            let cx = sh.xform.pin_x;
            let cy = sh.xform.pin_y;
            let mut best: Option<(ShapeId, f64)> = None;
            for &(fsid, (fx0, fy0, fx1, fy1)) in &frame_boxes {
                if cx >= fx0 && cx <= fx1 && cy >= fy0 && cy <= fy1 {
                    let area = (fx1 - fx0) * (fy1 - fy0);
                    if best.is_none_or(|(_, best_area)| area < best_area) {
                        best = Some((fsid, area));
                    }
                }
            }
            assigned_frame = best.map(|(fsid, _)| fsid);
        }
        if let Some(fsid) = assigned_frame {
            let entry = frame_members.entry(fsid).or_default();
            if !entry.contains(&sid) {
                entry.push(sid);
            }
        }

        page.add_shape(sh);
    }

    // Apply collected container memberships and synchronize Visio `DEPENDSON` cells.
    for (fsid, members) in frame_members {
        if let Some(frame_sh) = page.shape_mut(fsid) {
            frame_sh.structure.members = members;
        }
    }
    sync_cells_from_structure(&mut page);

    // 3. Emit 1D connectors (`arrow` & `line`) with `Connect` glue, arrowheads, dashes, and labels.
    for &idx in &conn_1d_indices {
        let el = live[idx];
        let Some(&sid) = sid_by_live_idx.get(&idx) else {
            continue;
        };
        let abs_pts = absolute_points_px(el);
        let in_pts: Vec<(f64, f64)> = abs_pts.iter().map(|&(px, py)| map_pt_in(px, py)).collect();
        let p_start = in_pts.first().copied().unwrap_or((PAGE_MARGIN_IN, PAGE_MARGIN_IN));
        let p_end = in_pts
            .last()
            .copied()
            .unwrap_or((p_start.0 + 1.0, p_start.1));

        let mut sh = Shape::new_connector(sid, p_start.0, p_start.1, p_end.0, p_end.1);
        sh.name = if el.id.is_empty() {
            format!("Connector.{sid}")
        } else {
            truncate_bytes(&el.id, MAX_NAME_BYTES)
        };

        let len = (p_end.0 - p_start.0).hypot(p_end.1 - p_start.1).max(1e-6);
        sh.xform = Xform2D {
            pin_x: p_start.0,
            pin_y: p_start.1,
            loc_pin_x: 0.0,
            loc_pin_y: 0.0,
            width: len,
            height: 0.0,
            angle: 0.0,
            flip_x: false,
            flip_y: false,
        };
        if let Some(l1d) = sh.line_1d.as_mut() {
            l1d.begin_x = p_start.0;
            l1d.begin_y = p_start.1;
            l1d.end_x = p_end.0;
            l1d.end_y = p_end.1;
            l1d.route_style = 2; // straight segments
            l1d.route_ext = if el.has_roundness && in_pts.len() >= 3 {
                2 // curved
            } else {
                1 // straight
            };
        }

        let rows: Vec<GeomRow> = in_pts
            .iter()
            .enumerate()
            .map(|(k, &(px, py))| {
                let lx = px - p_start.0;
                let ly = py - p_start.1;
                if k == 0 {
                    GeomRow::MoveTo { x: lx, y: ly }
                } else {
                    GeomRow::LineTo { x: lx, y: ly }
                }
            })
            .collect();
        sh.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows,
            ..Default::default()
        }];
        if in_pts.len() >= 3 {
            set_manual_waypoints(&mut sh, &in_pts[1..in_pts.len() - 1]);
        }

        let is_arrow = el.el_type == "arrow";
        let begin_arrow = resolve_arrowhead(el.start_arrowhead.as_ref(), 0, &mut loaded.report);
        let end_arrow = resolve_arrowhead(
            el.end_arrowhead.as_ref(),
            if is_arrow { 1 } else { 0 },
            &mut loaded.report,
        );
        let stroke_col = match el.stroke_color.as_deref() {
            Some(s) => parse_color_value(s),
            None => Some(Color::rgb(0x1E, 0x1E, 0x1E)),
        };
        let stroke_w = parse_stroke_width_pt(el.stroke_width);
        sh.style.fill = Some(Fill::None);
        sh.style.stroke = Some(Stroke {
            color: if stroke_w > 0.0 { stroke_col } else { None },
            width_pt: stroke_w,
            cap: LineCap::Round,
            join: LineJoin::Round,
            dash: parse_dash(el.stroke_style.as_deref()),
            begin_arrow,
            end_arrow,
            begin_arrow_size: 2,
            end_arrow_size: 2,
            ..Default::default()
        });
        sh.style.opacity = parse_opacity(el.opacity);

        apply_link(&mut sh, el.link.as_deref(), el.link_truncated, false, &mut loaded.report);
        attach_bound_text(&mut sh, idx, &mut loaded.report);
        if !sh.text.is_empty() && sh.style.text_bkgnd.is_none() {
            sh.style.text_bkgnd = Some(Color::rgb(0xFF, 0xFF, 0xFF));
        }
        apply_group_ids(&mut sh, &el.group_ids);

        // Emit dynamic `Connect` glue for `startBinding` and `endBinding`.
        if let Some(sb) = el.start_binding.as_deref() {
            if let Some(&target_sid) = sid_by_ex_id.get(sb) {
                if target_sid != sid && page.connects.len() < MAX_CONNECTS {
                    page.connects.push(Connect {
                        from_sheet: sid,
                        from_cell: "BeginX".into(),
                        from_part: FROM_PART_BEGIN,
                        to_sheet: target_sid,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    });
                }
            }
        }
        if let Some(eb) = el.end_binding.as_deref() {
            if let Some(&target_sid) = sid_by_ex_id.get(eb) {
                if target_sid != sid && page.connects.len() < MAX_CONNECTS {
                    page.connects.push(Connect {
                        from_sheet: sid,
                        from_cell: "EndX".into(),
                        from_part: FROM_PART_END,
                        to_sheet: target_sid,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    });
                }
            }
        }

        page.add_shape(sh);
    }

    loaded.pages = 1;
    loaded.shapes = page.shapes.len() as u64;
    loaded.connects = page.connects.len() as u64;
    doc.pages = vec![page];

    Ok((doc, loaded))
}
