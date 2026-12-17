//! atrium-test-client — single-shot Fresco protocol smoke test on the
//! envelope-based wire format.
//!
//! Migrated to `fresco-client` (M2.7b). The legacy version built a
//! CAS-blob scene tree (vertex_data → index_data → mesh → material →
//! transform → renderable → scene_node → node_list → scene_root) and
//! committed via `set_root`. The new version uses a single
//! `OP_SCENE_NODE_SET` with `RectParams` — the per-node-delta model
//! makes the scene description ~30 lines shorter and the wire bytes
//! roughly 100× smaller for a one-rect scene.

#![deny(clippy::undocumented_unsafe_blocks)]

use fresco_client::Connection;
use fresco_protocol::{PathParams, RectParams};

const DEFAULT_SOCKET: &str = "/tmp/frescod.sock";
const MAX_SOCKET_PATH_LEN: usize = 104;

fn is_valid_socket_path_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_SOCKET_PATH_LEN {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7f {
            return false;
        }
        i += 1;
    }
    true
}

fn resolve_socket_path(arg: Option<&str>) -> &str {
    if let Some(s) = arg {
        if is_valid_socket_path_bytes(s.as_bytes()) {
            return s;
        }
    }
    DEFAULT_SOCKET
}

#[allow(dead_code)]
fn validate_rect_params(p: &RectParams) -> bool {
    p.x.is_finite()
        && p.y.is_finite()
        && p.w.is_finite()
        && p.h.is_finite()
        && p.radius.is_finite()
        && p.r.is_finite()
        && p.g.is_finite()
        && p.b.is_finite()
        && p.a.is_finite()
        && p.w > 0.0
        && p.h > 0.0
        && p.radius >= 0.0
        && (0.0..=1.0).contains(&p.r)
        && (0.0..=1.0).contains(&p.g)
        && (0.0..=1.0).contains(&p.b)
        && (0.0..=1.0).contains(&p.a)
}

#[allow(dead_code)]
fn validate_path_params(p: &PathParams) -> bool {
    p.cx.is_finite()
        && p.cy.is_finite()
        && p.length.is_finite()
        && p.width.is_finite()
        && p.angle.is_finite()
        && p.r.is_finite()
        && p.g.is_finite()
        && p.b.is_finite()
        && p.a.is_finite()
        && p.length > 0.0
        && p.width > 0.0
        && (0.0..=1.0).contains(&p.r)
        && (0.0..=1.0).contains(&p.g)
        && (0.0..=1.0).contains(&p.b)
        && (0.0..=1.0).contains(&p.a)
}

fn main() -> std::io::Result<()> {
    let arg = std::env::args().nth(1);
    let path = resolve_socket_path(arg.as_deref());
    let mut conn = Connection::connect(path)?;
    eprintln!("connected to {path}");

    /* Magenta rect + a yellow rotated bar above it (atrium-core PATH
     * op smoke). One frame; both nodes commit together. */
    conn.scene_frame_begin()?;
    conn.scene_node_rect(/*node_id=*/ 0, RectParams {
        x: 200.0, y: 200.0,
        w: 400.0, h: 300.0,
        r: 1.0, g: 0.2, b: 0.6, a: 1.0,
        radius: 0.0,
    })?;
    conn.scene_node_path(/*node_id=*/ 1, PathParams {
        cx: 400.0, cy: 150.0,
        length: 300.0, width: 20.0,
        angle: std::f32::consts::FRAC_PI_6,  /* 30° */
        r: 1.0, g: 0.85, b: 0.1, a: 1.0,
    })?;
    conn.scene_frame_end()?;

    eprintln!("rect + rotated path committed");
    eprintln!("holding socket open; ^C to exit");
    std::thread::sleep(std::time::Duration::from_secs(3600));
    Ok(())
}

#[cfg(test)]
mod w25_tests {
    use super::*;

    #[test]
    fn resolve_socket_path_rejects_empty_overlong_and_control_bytes() {
        assert_eq!(resolve_socket_path(None), DEFAULT_SOCKET);
        assert_eq!(resolve_socket_path(Some("")), DEFAULT_SOCKET);
        assert_eq!(resolve_socket_path(Some("bad\0sock")), DEFAULT_SOCKET);
        assert_eq!(
            resolve_socket_path(Some(&"a".repeat(MAX_SOCKET_PATH_LEN + 1))),
            DEFAULT_SOCKET
        );
        assert_eq!(resolve_socket_path(Some("/run/fresco.sock")), "/run/fresco.sock");
    }

    #[test]
    fn validate_rect_and_path_params_reject_invalid_dims_and_colors() {
        let valid_rect = RectParams {
            x: 200.0, y: 200.0, w: 400.0, h: 300.0,
            r: 1.0, g: 0.2, b: 0.6, a: 1.0, radius: 0.0,
        };
        assert!(validate_rect_params(&valid_rect));
        assert!(!validate_rect_params(&RectParams { w: 0.0, ..valid_rect.clone() }));
        assert!(!validate_rect_params(&RectParams { r: 1.5, ..valid_rect.clone() }));
        assert!(!validate_rect_params(&RectParams { x: f32::NAN, ..valid_rect }));

        let valid_path = PathParams {
            cx: 400.0, cy: 150.0, length: 300.0, width: 20.0,
            angle: 0.5, r: 1.0, g: 0.85, b: 0.1, a: 1.0,
        };
        assert!(validate_path_params(&valid_path));
        assert!(!validate_path_params(&PathParams { width: -1.0, ..valid_path.clone() }));
        assert!(!validate_path_params(&PathParams { angle: f32::INFINITY, ..valid_path }));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(20)]
    fn test_client_socket_path_bytes_bounded() {
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let slice = &raw[..len];
        if is_valid_socket_path_bytes(slice) {
            assert!(!slice.is_empty() && slice.len() <= MAX_SOCKET_PATH_LEN);
            let mut i = 0usize;
            while i < len {
                assert!(slice[i] >= 0x20 && slice[i] != 0x7f);
                i += 1;
            }
        }
        assert!(!is_valid_socket_path_bytes(&[]));
        assert!(is_valid_socket_path_bytes(DEFAULT_SOCKET.as_bytes()));
    }

    #[kani::proof]
    fn test_client_validate_rect_params_sound() {
        let p = RectParams {
            x: kani::any(), y: kani::any(), w: kani::any(), h: kani::any(),
            r: kani::any(), g: kani::any(), b: kani::any(), a: kani::any(),
            radius: kani::any(),
        };
        if validate_rect_params(&p) {
            assert!(p.w > 0.0 && p.h > 0.0 && p.radius >= 0.0);
            assert!(p.x.is_finite() && p.y.is_finite());
            assert!(0.0 <= p.r && p.r <= 1.0);
            assert!(0.0 <= p.a && p.a <= 1.0);
        }
    }

    #[kani::proof]
    fn test_client_validate_path_params_sound() {
        let p = PathParams {
            cx: kani::any(), cy: kani::any(), length: kani::any(), width: kani::any(),
            angle: kani::any(), r: kani::any(), g: kani::any(), b: kani::any(),
            a: kani::any(),
        };
        if validate_path_params(&p) {
            assert!(p.length > 0.0 && p.width > 0.0);
            assert!(p.cx.is_finite() && p.cy.is_finite() && p.angle.is_finite());
            assert!(0.0 <= p.g && p.g <= 1.0);
            assert!(0.0 <= p.b && p.b <= 1.0);
        }
    }
}
