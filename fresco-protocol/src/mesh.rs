//! Retained solid meshes for bounded 3D viewports in a Fresco window.

use serde::{Deserialize, Serialize};

pub const MAX_VERTICES: usize = 256;
pub const MAX_TRIANGLES: usize = 128;
pub const MAX_VIEWS: usize = 32;
/// Maximum postcard wire size of [`MeshParams`]: 2-byte vertex count + 256*12
/// position bytes + 2-byte triangle count + 128*3 index bytes.
pub const MAX_MESH_WIRE: usize = 2 + MAX_VERTICES * 12 + 2 + MAX_TRIANGLES * 3;
/// Maximum postcard wire size of [`MeshViewParams`]: 5-byte varint `u32` +
/// 16 `f32` matrix entries + 4 `f32` viewport + 4 `f32` color.
pub const MAX_MESH_VIEW_WIRE: usize = 5 + 16 * 4 + 4 * 4 + 4 * 4;

/// A position-only, two-sided indexed triangle list. Material and camera
/// belong to each view so geometry can stay resident across changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshParams {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u8; 3]>,
}

impl MeshParams {
    /// Validate postcard sequence counts, exact payload length, index bounds,
    /// and coordinate finiteness before allocating either vector.
    pub fn from_wire(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_MESH_WIRE {
            return None;
        }
        let (vertices, rest) = postcard::take_from_bytes::<usize>(bytes).ok()?;
        if !(3..=MAX_VERTICES).contains(&vertices) {
            return None;
        }
        let pos_bytes = vertices.checked_mul(12)?;
        let pos_slice = rest.get(..pos_bytes)?;
        let (tris, indices) = postcard::take_from_bytes::<usize>(&rest[pos_bytes..]).ok()?;
        Self::decode_body(vertices, pos_slice, tris, indices)
    }

    fn validate_body(vertices: usize, pos_slice: &[u8], tris: usize, indices: &[u8]) -> Option<()> {
        if !(3..=MAX_VERTICES).contains(&vertices)
            || pos_slice.len() != vertices.checked_mul(12)?
            || !(1..=MAX_TRIANGLES).contains(&tris)
            || indices.len() != tris * 3
            || indices.iter().any(|&i| usize::from(i) >= vertices)
        {
            return None;
        }
        for chunk in pos_slice.chunks_exact(4) {
            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !v.is_finite() {
                return None;
            }
        }
        Some(())
    }

    fn decode_body(vertices: usize, pos_slice: &[u8], tris: usize, indices: &[u8]) -> Option<Self> {
        Self::validate_body(vertices, pos_slice, tris, indices)?;
        let mut positions = Vec::with_capacity(vertices);
        for chunk in pos_slice.chunks_exact(12) {
            positions.push([
                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                f32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
            ]);
        }
        let mut triangles = Vec::with_capacity(tris);
        for chunk in indices.chunks_exact(3) {
            triangles.push([chunk[0], chunk[1], chunk[2]]);
        }
        Some(Self { positions, triangles })
    }
}

/// Matrix rows map [mesh X,Y,Z,1] to homogeneous clip coordinates.
/// Visible clip volume: -w..w in X/Y, 0..w in Z. The viewport is
/// [left,top,width,height] in window pixels; positive clip Y is upward.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshViewParams {
    pub mesh: u32,
    pub clip_from_mesh: [[f32; 4]; 4],
    pub viewport: [f32; 4],
    pub color: [f32; 4],
}

impl MeshViewParams {
    /// Decode a `MeshViewParams` from exact wire bytes, enforcing the wire size
    /// bound, rejecting trailing bytes, and validating all fields.
    pub fn from_wire(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_MESH_VIEW_WIRE {
            return None;
        }
        let (view, rest) = postcard::take_from_bytes::<Self>(bytes).ok()?;
        (rest.is_empty() && view.valid()).then_some(view)
    }

    pub fn valid(&self) -> bool {
        let [x, y, w, h] = self.viewport;
        self.clip_from_mesh.iter().flatten().all(|v| v.is_finite())
            && self.color.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0
            && [x, y, x + w, y + h]
                .iter()
                .all(|v| v.is_finite() && v.abs() <= crate::FILL_MAX_COORD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_checks_lengths_coordinates_and_indices_before_accepting() {
        let mut m = MeshParams {
            positions: vec![[0.; 3]; MAX_VERTICES],
            triangles: vec![[0, 1, 255]; MAX_TRIANGLES],
        };
        let wire = |m: &MeshParams| crate::encode(m).unwrap();
        let max_wire = wire(&m);
        assert_eq!(max_wire.len(), MAX_MESH_WIRE);
        assert!(MeshParams::from_wire(&max_wire).is_some());
        let mut with_trailing = max_wire.clone();
        with_trailing.push(0);
        assert!(MeshParams::from_wire(&with_trailing).is_none());
        m.positions.pop();
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.push([f32::INFINITY; 3]);
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.pop();
        m.positions.push([f32::NAN; 3]);
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.pop();
        m.positions.push([0.; 3]);
        m.positions.push([0.; 3]); // 257 vertices > MAX_VERTICES
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.truncate(3);
        m.triangles = vec![[0, 1, 2]; MAX_TRIANGLES + 1];
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.triangles.truncate(1);
        let b = wire(&m);
        assert!(MeshParams::from_wire(&b[..b.len() - 1]).is_none());
        assert!(MeshParams::from_wire(&[0xff; 16]).is_none());
        assert!(MeshParams::from_wire(&[0u8; MAX_MESH_WIRE + 1]).is_none());
    }

    #[test]
    fn mesh_view_checks_wire_bounds_trailing_bytes_and_values() {
        let valid = MeshViewParams {
            mesh: u32::MAX,
            clip_from_mesh: [
                [1., 0., 0., 0.],
                [0., 1., 0., 0.],
                [0., 0., 1., 0.],
                [0., 0., 0., 1.],
            ],
            viewport: [0., 0., 192., 128.],
            color: [1., 0., 0., 1.],
        };
        let b = crate::encode(&valid).unwrap();
        assert_eq!(b.len(), MAX_MESH_VIEW_WIRE);
        assert!(MeshViewParams::from_wire(&b).is_some());
        let mut trailing = b.clone();
        trailing.push(0);
        assert!(MeshViewParams::from_wire(&trailing).is_none());
        assert!(MeshViewParams::from_wire(&b[..b.len() - 1]).is_none());
        assert!(MeshViewParams::from_wire(&[0u8; MAX_MESH_VIEW_WIRE + 1]).is_none());

        for mut bad in [
            valid.clone(),
            MeshViewParams { color: [1.1, 0., 0., 1.], ..valid.clone() },
            MeshViewParams { color: [-0.1, 0., 0., 1.], ..valid.clone() },
            MeshViewParams { color: [f32::NAN, 0., 0., 1.], ..valid.clone() },
            MeshViewParams { viewport: [0., 0., 0., 10.], ..valid.clone() },
            MeshViewParams { viewport: [0., 0., 10., -1.], ..valid.clone() },
            MeshViewParams { viewport: [0., 0., f32::INFINITY, 10.], ..valid.clone() },
            MeshViewParams { viewport: [crate::FILL_MAX_COORD, 0., 10., 10.], ..valid.clone() },
        ] {
            if bad.color == valid.color && bad.viewport == valid.viewport {
                bad.clip_from_mesh[0][0] = f32::NAN;
            }
            assert!(MeshViewParams::from_wire(&crate::encode(&bad).unwrap()).is_none());
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_mesh_params_from_wire_count_and_truncation_bounds() {
        let buf: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());

        // Fewer than 41 bytes cannot encode 3 vertices + 1 triangle + counts.
        assert!(MeshParams::from_wire(&buf[..len]).is_none());
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_mesh_params_validate_body_bounds() {
        let vertices: usize = kani::any();
        let tris: usize = kani::any();
        let mut pos_buf = [0u8; 36];
        // Make one full vertex position (3 f32s) symbolic so non-finite floats and valid coords are exercised.
        let v0: [u8; 12] = kani::any();
        pos_buf[..12].copy_from_slice(&v0);
        let pos_len: usize = kani::any();
        kani::assume(pos_len <= pos_buf.len());
        let idx_buf: [u8; 6] = kani::any();
        let idx_len: usize = kani::any();
        kani::assume(idx_len <= idx_buf.len());

        if MeshParams::validate_body(vertices, &pos_buf[..pos_len], tris, &idx_buf[..idx_len]).is_some() {
            assert!((3..=MAX_VERTICES).contains(&vertices));
            assert!((1..=MAX_TRIANGLES).contains(&tris));
            assert_eq!(pos_len, vertices * 12);
            assert_eq!(idx_len, tris * 3);
            for chunk in pos_buf[..pos_len].chunks_exact(4) {
                assert!(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]).is_finite());
            }
            for &idx in &idx_buf[..idx_len] {
                assert!(usize::from(idx) < vertices);
            }
        }
    }

    #[kani::proof]
    fn prove_mesh_params_rejects_over_wire_cap() {
        let head: u8 = kani::any();
        let mut buf = [0u8; MAX_MESH_WIRE + 1];
        buf[0] = head;
        assert!(MeshParams::from_wire(&buf).is_none());
    }

    #[kani::proof]
    fn prove_mesh_view_valid_enforces_bounds() {
        let view = MeshViewParams {
            mesh: kani::any(),
            clip_from_mesh: kani::any(),
            viewport: kani::any(),
            color: kani::any(),
        };
        if view.valid() {
            let [x, y, w, h] = view.viewport;
            assert!(w > 0.0 && h > 0.0);
            assert!(x.is_finite() && x.abs() <= crate::FILL_MAX_COORD);
            assert!(y.is_finite() && y.abs() <= crate::FILL_MAX_COORD);
            assert!((x + w).is_finite() && (x + w).abs() <= crate::FILL_MAX_COORD);
            assert!((y + h).is_finite() && (y + h).abs() <= crate::FILL_MAX_COORD);
            for c in view.color {
                assert!(c.is_finite() && (0.0..=1.0).contains(&c));
            }
            for row in view.clip_from_mesh {
                for v in row {
                    assert!(v.is_finite());
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_mesh_view_from_wire_no_panic_and_bounds() {
        let buf: [u8; MAX_MESH_VIEW_WIRE + 2] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());

        let res = MeshViewParams::from_wire(&buf[..len]);
        if len > MAX_MESH_VIEW_WIRE {
            assert!(res.is_none());
        } else if let Some(view) = res {
            assert!(view.valid());
        }
    }
}
