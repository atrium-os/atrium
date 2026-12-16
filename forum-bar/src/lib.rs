//! forum-bar — the statusbar's data model (`docs/spec/forum.md` §3).
//!
//! The bar is an ordinary graphics-only app: it asks the WM core for the session's
//! surfaces over forum-ctl and summarises them. The *summary* logic lives here (pure
//! + testable); the bin does the I/O and (eventually) the drawing.

use forum_ctl::WmSurfaceInfo;

/// Maximum UTF-8 byte length kept for an app owner label in the status line.
pub const MAX_OWNER_LABEL_BYTES: usize = 128;

/// Returns the slice index of `focus` in `ids`, if present.
pub fn find_focused_surface_id(ids: &[u32], focus: u32) -> Option<usize> {
    ids.iter().position(|&id| id == focus)
}

/// Returns `""` iff `count == 1`, otherwise `"s"`.
pub fn plural_suffix(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Copies at most `out.len().min(MAX_OWNER_LABEL_BYTES)` non-control bytes from `bytes` into `out`.
pub fn sanitize_owner_label_bytes(bytes: &[u8], out: &mut [u8]) -> usize {
    let cap = out.len().min(MAX_OWNER_LABEL_BYTES);
    let mut written = 0usize;
    for &b in bytes {
        if written >= cap {
            break;
        }
        if b >= 0x20 && b != 0x7F {
            out[written] = b;
            written += 1;
        }
    }
    written
}

fn sanitize_owner_label(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_OWNER_LABEL_BYTES {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "—".into()
    } else {
        out
    }
}

/// A one-line session status: window count + the focused app. This is what the bar
/// renders into its reserved top-edge surface (printed today, drawn via Pergola
/// once the display path is up).
pub fn status_line(surfaces: &[WmSurfaceInfo], focus: u32) -> String {
    let n = surfaces.len();
    let focused = surfaces
        .iter()
        .find(|s| s.surface_id == focus)
        .map(|s| sanitize_owner_label(&s.owner_app))
        .unwrap_or_else(|| "—".into());
    let s = plural_suffix(n);
    format!("{n} window{s} · focus: {focused}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use forum_ctl::WmSurfaceInfo;
    use fresco_protocol::{WmRect, WmRole};

    fn surf(id: u32, app: &str) -> WmSurfaceInfo {
        WmSurfaceInfo {
            surface_id: id,
            owner_app: app.into(),
            owner_uid: 0,
            role: WmRole::Document,
            rect: WmRect { x: 0, y: 0, w: 0, h: 0 },
            min_size: (0, 0),
            full_screen_on: 0,
        }
    }

    #[test]
    fn summarises_count_and_focus() {
        let s = [surf(1, "editor"), surf(2, "terminal")];
        assert_eq!(status_line(&s, 2), "2 windows · focus: terminal");
    }

    #[test]
    fn singular_and_no_focus() {
        assert_eq!(status_line(&[surf(1, "editor")], 1), "1 window · focus: editor");
        assert_eq!(status_line(&[], 0), "0 windows · focus: —");
        // focus on a surface that's gone → no crash, dash.
        assert_eq!(status_line(&[surf(1, "editor")], 9), "1 window · focus: —");
    }
}

#[cfg(test)]
mod w20_tests {
    use super::*;
    use forum_ctl::WmSurfaceInfo;
    use fresco_protocol::{WmRect, WmRole};

    fn surf(id: u32, app: &str) -> WmSurfaceInfo {
        WmSurfaceInfo {
            surface_id: id,
            owner_app: app.into(),
            owner_uid: 0,
            role: WmRole::Document,
            rect: WmRect { x: 0, y: 0, w: 0, h: 0 },
            min_size: (0, 0),
            full_screen_on: 0,
        }
    }

    #[test]
    fn status_line_strips_controls_and_caps_len() {
        let s = [surf(1, "ed\nitor\x1b[31m")];
        assert_eq!(status_line(&s, 1), "1 window · focus: editor[31m");

        let huge = [surf(2, &"a".repeat(256))];
        let line = status_line(&huge, 2);
        let prefix = "1 window · focus: ";
        assert_eq!(line.len(), prefix.len() + MAX_OWNER_LABEL_BYTES);
    }

    #[test]
    fn sanitize_owner_label_bytes_respects_out_and_control_filter() {
        let mut out = [0u8; 4];
        let n = sanitize_owner_label_bytes(b"a\x00b\nc\x7Fd", &mut out);
        assert_eq!(&out[..n], b"abcd");
        assert_eq!(find_focused_surface_id(&[10, 20, 30], 20), Some(1));
        assert_eq!(find_focused_surface_id(&[10, 20, 30], 99), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_find_focused_surface_id_in_bounds() {
        let ids: [u32; 4] = kani::any();
        let focus: u32 = kani::any();
        match find_focused_surface_id(&ids, focus) {
            Some(i) => {
                assert!(i < ids.len());
                assert_eq!(ids[i], focus);
            }
            None => {
                assert!(ids[0] != focus && ids[1] != focus && ids[2] != focus && ids[3] != focus);
            }
        }
    }

    #[kani::proof]
    fn verify_plural_suffix_exact() {
        let count: usize = kani::any();
        let s = plural_suffix(count);
        if count == 1 {
            assert!(s.is_empty());
        } else {
            assert_eq!(s.len(), 1);
        }
    }

    #[kani::proof]
    fn verify_sanitize_owner_label_bounded_no_ctrl() {
        let input: [u8; 8] = kani::any();
        let out_cap: usize = kani::any();
        kani::assume(out_cap <= 8);
        let mut out = [0u8; 8];
        let n = sanitize_owner_label_bytes(&input, &mut out[..out_cap]);
        assert!(n <= out_cap);
        assert!(n <= MAX_OWNER_LABEL_BYTES);
        let mut i = 0;
        while i < n {
            assert!(out[i] >= 0x20 && out[i] != 0x7F);
            i += 1;
        }
    }
}
