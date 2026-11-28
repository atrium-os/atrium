//! Retained solid meshes for bounded 3D viewports in a Fresco window.

use serde::{Deserialize, Serialize};

pub const MAX_VERTICES: usize = 256;
pub const MAX_TRIANGLES: usize = 128;
pub const MAX_VIEWS: usize = 32;

/// A position-only, two-sided indexed triangle list. Material and camera
/// belong to each view so geometry can stay resident across changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshParams {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u8; 3]>,
}

impl MeshParams {
    /// Check both postcard sequence counts and the exact payload length
    /// before allowing serde to allocate either vector.
    pub fn from_wire(bytes: &[u8]) -> Option<Self> {
        let (vertices, rest) = postcard::take_from_bytes::<usize>(bytes).ok()?;
        if !(3..=MAX_VERTICES).contains(&vertices) {
            return None;
        }
        let (tris, indices) =
            postcard::take_from_bytes::<usize>(rest.get(vertices * 12..)?).ok()?;
        if !(1..=MAX_TRIANGLES).contains(&tris)
            || indices.len() != tris * 3
            || indices.iter().any(|&i| usize::from(i) >= vertices)
        {
            return None;
        }
        let mesh: Self = postcard::from_bytes(bytes).ok()?;
        mesh.positions
            .iter()
            .flatten()
            .all(|v| v.is_finite())
            .then_some(mesh)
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
    pub fn valid(&self) -> bool {
        let [x, y, w, h] = self.viewport;
        self.clip_from_mesh.iter().flatten().all(|v| v.is_finite())
            && self.color.iter().all(|v| (0.0..=1.0).contains(v))
            && w > 0.0
            && h > 0.0
            && [x, y, x + w, y + h]
                .iter()
                .all(|v| v.abs() <= crate::FILL_MAX_COORD)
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
        assert!(MeshParams::from_wire(&wire(&m)).is_some());
        m.positions.pop();
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.push([f32::INFINITY; 3]);
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.push([0.; 3]);
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.positions.truncate(3);
        m.triangles = vec![[0, 1, 2]; MAX_TRIANGLES + 1];
        assert!(MeshParams::from_wire(&wire(&m)).is_none());
        m.triangles.truncate(1);
        let b = wire(&m);
        assert!(MeshParams::from_wire(&b[..b.len() - 1]).is_none());
        assert!(MeshParams::from_wire(&[0xff; 16]).is_none());
    }
}
