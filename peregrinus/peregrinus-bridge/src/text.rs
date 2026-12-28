//! FEN1 v2 font and text RPC translation (`FONT_OPEN`, `FONT_CLOSE`, `TEXT_MEASURE`,
//! `NODE_SET_TEXT_RUN`) over `fresco-client`.

use std::collections::HashMap;

use fresco_client::Connection as FrescoConn;
use peregrinus_wire::{FontOpen, FontReply, TextMeasure, TextMeasureReply};

use crate::error::BridgeError;
use crate::scene_v2::srgb_to_linear_rgba;
pub use crate::scene_v2::MAX_V2_FONTS_PER_CONN;

/// Default OpenType/CSS font weight used when FEN1 v2 wire `weight == 0`.
pub const DEFAULT_FONT_WEIGHT: u16 = 400;

/// Normalize FEN1 v2 wire font weight (`0` -> `400`; `100..=900` unchanged).
///
/// `fresco-scene-server` passes `weight` directly to the variable-font `wght`
/// axis, so `0` would render Thin (`100`) rather than Regular (`400`).
#[inline]
pub fn normalize_weight(weight: u16) -> u16 {
    if weight == 0 {
        DEFAULT_FONT_WEIGHT
    } else {
        weight
    }
}

/// Per-connection tracking of fonts opened via `TAG_FONT_OPEN`.
///
/// Tracks per-`font_id` open refcounts (mirroring `fresco-scene-server::TextEngine`
/// deduplication) and total open handles capped at [`MAX_V2_FONTS_PER_CONN`].
#[derive(Debug, Default)]
pub struct TextState {
    /// Owned Fresco `font_id` (always non-zero) -> open refcount on this connection.
    fonts: HashMap<u32, u32>,
    /// Sum of all values in `fonts` (capped at `MAX_V2_FONTS_PER_CONN`).
    total_opens: usize,
}

impl TextState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Total open font handles held by this connection (including duplicate opens).
    pub fn open_count(&self) -> usize {
        self.total_opens
    }

    /// Number of distinct Fresco `font_id`s currently owned by this connection.
    pub fn distinct_font_count(&self) -> usize {
        self.fonts.len()
    }

    /// Whether `font_id` is currently owned by this connection.
    pub fn is_owned(&self, font_id: u32) -> bool {
        font_id != 0 && self.fonts.contains_key(&font_id)
    }

    /// Fail closed before sending `OP_FONT_OPEN` if the connection is already at capacity.
    pub fn check_can_open(&self) -> Result<(), BridgeError> {
        if self.total_opens >= MAX_V2_FONTS_PER_CONN {
            return Err(BridgeError::Invalid(
                "open font count exceeds MAX_V2_FONTS_PER_CONN",
            ));
        }
        Ok(())
    }

    /// Record the result of `fresco.font_open`.
    ///
    /// `fresco_font_id == 0` (font not found) is not tracked and does not count
    /// against [`MAX_V2_FONTS_PER_CONN`].
    pub fn record_open(&mut self, fresco_font_id: u32) -> Result<(), BridgeError> {
        if fresco_font_id == 0 {
            return Ok(());
        }
        self.check_can_open()?;
        let next_total = self
            .total_opens
            .checked_add(1)
            .ok_or(BridgeError::Overflow("font open count"))?;
        let entry = self.fonts.entry(fresco_font_id).or_insert(0);
        *entry = entry
            .checked_add(1)
            .ok_or(BridgeError::Overflow("font refcount"))?;
        self.total_opens = next_total;
        Ok(())
    }

    /// Release one open reference to `font_id`.
    ///
    /// Rejects `0` or unowned IDs so the caller never forwards unauthorized
    /// `OP_FONT_CLOSE` requests to `frescod`.
    pub fn release(&mut self, font_id: u32) -> Result<u32, BridgeError> {
        if font_id == 0 {
            return Err(BridgeError::Invalid("font_id must be non-zero"));
        }
        let Some(count) = self.fonts.get_mut(&font_id) else {
            return Err(BridgeError::Invalid("FontClose references unowned font_id"));
        };
        if *count <= 1 {
            self.fonts.remove(&font_id);
        } else {
            *count -= 1;
        }
        self.total_opens = self.total_opens.saturating_sub(1);
        Ok(font_id)
    }

    /// Drain all remaining open font handles for best-effort `OP_FONT_CLOSE` on
    /// bridge drop, emitting each `font_id` once per outstanding refcount.
    pub fn drain_for_close(&mut self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.total_opens);
        for (fid, count) in self.fonts.drain() {
            for _ in 0..count {
                out.push(fid);
            }
        }
        self.total_opens = 0;
        out
    }
}

/// Handle `TAG_FONT_OPEN`: enforce [`MAX_V2_FONTS_PER_CONN`] before calling
/// `fresco.font_open`, track non-zero handles, and return the wire [`FontReply`].
pub fn handle_font_open(
    state: &mut TextState,
    fresco: &mut FrescoConn,
    req: &FontOpen,
) -> Result<FontReply, BridgeError> {
    req.validate()?;
    state.check_can_open()?;
    let resp = fresco.font_open(req.name.as_str())?;
    state.record_open(resp.font_id)?;
    Ok(FontReply {
        req_id: req.req_id,
        font_id: resp.font_id,
        units_per_em: resp.units_per_em,
        ascent_units: resp.ascent_units,
        descent_units: resp.descent_units,
        mono_advance_units: resp.mono_advance_units,
    })
}

/// Handle `TAG_FONT_CLOSE`: reject unowned `font_id`s without sending
/// `OP_FONT_CLOSE`, otherwise forward `fresco.font_close` and release ownership.
pub fn handle_font_close(
    state: &mut TextState,
    fresco: &mut FrescoConn,
    font_id: u32,
) -> Result<(), BridgeError> {
    if font_id == 0 {
        return Err(BridgeError::Invalid("font_id must be non-zero"));
    }
    if !state.is_owned(font_id) {
        return Err(BridgeError::Invalid("FontClose references unowned font_id"));
    }
    fresco.font_close(font_id)?;
    state.release(font_id)?;
    Ok(())
}

/// Handle `TAG_TEXT_MEASURE`: verify `font_id` ownership, normalize `weight == 0 -> 400`,
/// query `fresco.text_measure`, and validate the wire [`TextMeasureReply`].
pub fn handle_text_measure(
    state: &TextState,
    fresco: &mut FrescoConn,
    req: &TextMeasure,
) -> Result<TextMeasureReply, BridgeError> {
    req.validate()?;
    if !state.is_owned(req.font_id) {
        return Err(BridgeError::Invalid(
            "TextMeasure references unowned font_id",
        ));
    }
    let eff_weight = normalize_weight(req.weight);
    let resp = fresco.text_measure(req.font_id, req.size_px, eff_weight, req.text.as_str())?;
    let reply = TextMeasureReply {
        req_id: req.req_id,
        width_px: resp.width_px,
        ascent_px: resp.ascent_px,
        descent_px: resp.descent_px,
    };
    reply.validate()?;
    Ok(reply)
}

/// Handle `NODE_SET_TEXT_RUN`: verify `font_id` ownership, normalize `weight == 0 -> 400`,
/// linearize sRGB RGBA8, and call `fresco.text_run_install` (with `weight` last).
#[allow(clippy::too_many_arguments)]
pub fn handle_text_run_install(
    state: &TextState,
    fresco: &mut FrescoConn,
    fresco_node_id: u32,
    font_id: u32,
    size_px: f32,
    weight: u16,
    x: f32,
    y: f32,
    rgba: [u8; 4],
    text: &str,
) -> Result<(), BridgeError> {
    if !state.is_owned(font_id) {
        return Err(BridgeError::Invalid(
            "NodeSetTextRun references unowned font_id",
        ));
    }
    let eff_weight = normalize_weight(weight);
    let color = srgb_to_linear_rgba(rgba);
    fresco.text_run_install(fresco_node_id, font_id, size_px, x, y, color, text, eff_weight)?;
    Ok(())
}
