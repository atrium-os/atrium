//! Project a solid indexed mesh to a winding fill in the renderer. Each
//! visible polygon has the same orientation; overlaps have the same paint.

use fresco_compute::fill::{Fill, IDENTITY, VERB_CLOSE, VERB_LINE, VERB_MOVE};
use fresco_protocol::mesh::{MeshParams, MeshViewParams};

type ClipPoint = [f64; 4];

fn distance([x, y, z, w]: ClipPoint, plane: usize) -> f64 {
    match plane {
        0 => w + x,
        1 => w - x,
        2 => w + y,
        3 => w - y,
        4 => z,
        _ => w - z,
    }
}

/// Clip before the perspective divide. A convex triangle gains at most
/// one vertex per clipping plane; an eye-plane crossing cannot create an
/// unbounded screen-space edge.
fn clip_polygon(poly: &mut Vec<ClipPoint>, scratch: &mut Vec<ClipPoint>) {
    for plane in 0..6 {
        let Some(&last) = poly.last() else { return };
        let mut prev = last;
        let mut prev_d = distance(prev, plane);
        scratch.clear();
        for &curr in poly.iter() {
            let d = distance(curr, plane);
            if (prev_d < 0.0) != (d < 0.0) {
                let t = prev_d / (prev_d - d);
                scratch.push(std::array::from_fn(|i| prev[i] + t * (curr[i] - prev[i])));
            }
            if d >= 0.0 {
                scratch.push(curr);
            }
            prev = curr;
            prev_d = d;
        }
        std::mem::swap(poly, scratch);
    }
}

pub(crate) fn project(mesh: &MeshParams, view: &MeshViewParams) -> Fill {
    let mut fill = Fill {
        transform: IDENTITY,
        color: view.color,
        ..Fill::default()
    };
    let vertices: Vec<ClipPoint> = mesh
        .positions
        .iter()
        .map(|&[x, y, z]| {
            let pos = [f64::from(x), f64::from(y), f64::from(z), 1.0];
            view.clip_from_mesh
                .map(|row| row.iter().zip(pos).map(|(&a, b)| f64::from(a) * b).sum())
        })
        .collect();
    let [x, y, w, h] = view.viewport.map(f64::from);
    let mut poly = Vec::with_capacity(9);
    let mut scratch = Vec::with_capacity(9);
    for &[a, b, c] in &mesh.triangles {
        let (Some(a), Some(b), Some(c)) = (
            vertices.get(usize::from(a)),
            vertices.get(usize::from(b)),
            vertices.get(usize::from(c)),
        ) else {
            continue;
        };
        poly.clear();
        poly.extend([*a, *b, *c]);
        clip_polygon(&mut poly, &mut scratch);
        let start = fill.points.len();
        for &[cx, cy, _, cw] in &poly {
            if cw <= 0.0 {
                continue;
            }
            let sx = x + (1.0 + (cx / cw).clamp(-1.0, 1.0)) * w * 0.5;
            let sy = y + (1.0 - (cy / cw).clamp(-1.0, 1.0)) * h * 0.5;
            // The validated viewport bounds both coordinates to ±MAX_COORD.
            fill.points.push([sx as f32, sy as f32]);
        }
        let points = &mut fill.points[start..];
        if points.len() < 3 {
            fill.points.truncate(start);
            continue;
        }
        let twice_area: f64 = points
            .iter()
            .zip(points.iter().cycle().skip(1))
            .map(|(p, q)| f64::from(p[0]) * f64::from(q[1]) - f64::from(q[0]) * f64::from(p[1]))
            .sum();
        if twice_area == 0.0 {
            fill.points.truncate(start);
            continue;
        }
        if twice_area < 0.0 {
            points.reverse();
        }
        fill.verbs.push(VERB_MOVE);
        fill.verbs
            .extend(std::iter::repeat_n(VERB_LINE, points.len() - 1));
        fill.verbs.push(VERB_CLOSE);
    }
    fill
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_a_triangle_at_the_near_plane_before_dividing() {
        let mesh = MeshParams {
            positions: vec![[-0.5, 0.0, 0.5], [0.5, 0.0, 0.5], [0.0, 1.0, -0.5]],
            triangles: vec![[0, 1, 2]],
        };
        let mut view = MeshViewParams {
            mesh: 1,
            color: [1.; 4],
            viewport: [0., 0., 8., 8.],
            clip_from_mesh: [
                [1., 0., 0., 0.],
                [0., 1., 0., 0.],
                [0., 0., 1., 0.],
                [0., 0., 0., 1.],
            ],
        };
        let poly = project(&mesh, &view).points;
        assert_eq!(poly.len(), 4);
        for p in [[2., 4.], [6., 4.], [5., 2.], [3., 2.]] {
            assert!(poly.contains(&p));
        }
        view.clip_from_mesh[3] = [0., 0., 0., -1.];
        assert!(project(&mesh, &view).points.is_empty());
    }
}
