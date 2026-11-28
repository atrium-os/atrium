//! Bounded physical scenes for the headless Fresco renderer.
//!
//! Materials are diffuse linear reflectances. The constant environment is
//! incoming linear radiance from every direction. The camera and light can
//! change independently of the window's retained indexed meshes.

use std::error::Error;

use fresco_protocol::mesh::{MeshParams, MAX_TRIANGLES, MAX_VERTICES};
use fresco_vulkan::physical::{TraceTriangle, TraceView};
use fresco_vulkan::HeadlessRenderer;

#[derive(Clone, Debug)]
pub struct DiffuseMaterial {
    pub reflectance: [f32; 3],
}

#[derive(Clone, Debug)]
pub struct Surface {
    pub mesh: MeshParams,
    pub material: DiffuseMaterial,
}

#[derive(Clone, Debug)]
pub struct EnvironmentLight {
    pub radiance: [f32; 3],
}

#[derive(Clone, Debug)]
pub struct PinholeCamera {
    pub origin: [f32; 3],
    /// World-space lower-left image-plane corner.
    pub lower_left: [f32; 3],
    /// Full width and height vectors of the image plane, in metres.
    pub horizontal: [f32; 3],
    pub vertical: [f32; 3],
}

#[derive(Clone, Debug)]
pub struct PhysicalScene {
    pub surfaces: Vec<Surface>,
    pub camera: PinholeCamera,
    pub light: EnvironmentLight,
}

impl PhysicalScene {
    /// Return top-down scene-linear RGBA, with opaque alpha.
    pub fn render(
        &self,
        renderer: &mut HeadlessRenderer,
        samples: u32,
        max_bounces: u32,
    ) -> Result<Vec<[f32; 4]>, Box<dyn Error + Send + Sync>> {
        let triangles = self.triangles()?;
        let view = TraceView {
            origin: self.camera.origin,
            lower_left: self.camera.lower_left,
            horizontal: self.camera.horizontal,
            vertical: self.camera.vertical,
            environment: self.light.radiance,
        };
        Ok(renderer.trace_physical(&triangles, &view, samples, max_bounces)?)
    }

    fn triangles(&self) -> Result<Vec<TraceTriangle>, &'static str> {
        // Each surface contains at least one triangle, so the same limit
        // bounds both the surface walk and the flattened GPU allocation.
        if self.surfaces.is_empty() || self.surfaces.len() > MAX_TRIANGLES {
            return Err("invalid physical surface count");
        }
        let mut triangles = Vec::new();
        for surface in &self.surfaces {
            let mesh = &surface.mesh;
            if !(3..=MAX_VERTICES).contains(&mesh.positions.len())
                || mesh.triangles.is_empty()
                || mesh.triangles.len() > MAX_TRIANGLES - triangles.len()
            {
                return Err("physical mesh exceeds scene geometry limits");
            }
            for indices in &mesh.triangles {
                let [a, b, c] = indices.map(|i| mesh.positions.get(usize::from(i)).copied());
                let (Some(a), Some(b), Some(c)) = (a, b, c) else {
                    return Err("physical mesh index exceeds vertex count");
                };
                triangles.push(TraceTriangle {
                    vertices: [a, b, c],
                    albedo: surface.material.reflectance,
                });
            }
        }
        Ok(triangles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> PhysicalScene {
        PhysicalScene {
            surfaces: vec![Surface {
                mesh: MeshParams {
                    positions: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]],
                    triangles: vec![[2, 0, 1]],
                },
                material: DiffuseMaterial {
                    reflectance: [0.1, 0.2, 0.3],
                },
            }],
            camera: PinholeCamera {
                origin: [0., 0., 1.],
                lower_left: [0.; 3],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
            light: EnvironmentLight { radiance: [1.; 3] },
        }
    }

    #[test]
    fn indexed_surface_preserves_material_and_vertex_order() {
        let scene = scene();
        let triangles = scene.triangles().unwrap();
        assert_eq!(triangles.len(), 1);
        assert_eq!(
            triangles[0].vertices,
            [[0., 1., 0.], [0., 0., 0.], [1., 0., 0.]]
        );
        assert_eq!(triangles[0].albedo, scene.surfaces[0].material.reflectance);
    }

    #[test]
    fn rejects_bad_index_and_cumulative_triangle_overflow() {
        let mut scene = scene();
        let surface = &mut scene.surfaces[0];
        surface.mesh.triangles[0][1] = 3;
        assert!(scene.triangles().is_err());
        scene.surfaces[0].mesh.triangles = vec![[0, 1, 2]; MAX_TRIANGLES];
        assert_eq!(scene.triangles().unwrap().len(), MAX_TRIANGLES);
        scene.surfaces.push(scene.surfaces[0].clone());
        assert!(scene.triangles().is_err());
    }
}
