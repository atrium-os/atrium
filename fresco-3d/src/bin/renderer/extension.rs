#[cfg(feature = "vulkan-extension")]
use super::err;
use super::Config;
use fresco_3d::Snapshot;
#[cfg(feature = "vulkan-extension")]
use std::io;

#[cfg(feature = "vulkan-extension")]
use {
    fresco_bundle::physical::PhysicalBundle,
    fresco_vulkan::{
        physical::{TraceTriangle, TraceView},
        HeadlessRenderer,
    },
    std::{fs::File, io::Write, path::Path},
};

#[derive(Default)]
pub(super) struct Extensions {
    #[cfg(feature = "vulkan-extension")]
    loaded: Option<Loaded>,
}

#[cfg(feature = "vulkan-extension")]
struct Loaded {
    bundle: PhysicalBundle,
    renderer: HeadlessRenderer,
    receipt: File,
    // Keep the verified revision inode alive until the device and its fence retire.
    _artifact: File,
}

impl Extensions {
    #[cfg(feature = "vulkan-extension")]
    pub fn install(
        &mut self,
        file: File,
        digest: [u8; 32],
        storage_limit: u64,
        evidence: &Path,
        namespace: Option<&str>,
    ) -> io::Result<()> {
        if self.loaded.is_some() {
            return Err(err("ambiguous physical operation"));
        }
        use std::os::fd::AsRawFd;
        // SAFETY: the file owns its live descriptor, and F_GETFL takes no pointer.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY || !file.metadata()?.is_file() {
            return Err(err("bundle descriptor must be a read-only regular file"));
        }
        let bundle = PhysicalBundle::read(&file, digest, aqueduct::cas::hash)?;
        if namespace.is_some_and(|name| name != bundle.name) {
            return Err(err("bundle namespace differs from signed dependency"));
        }
        let mut renderer = HeadlessRenderer::new(fresco_3d::WIDTH as u32, fresco_3d::HEIGHT as u32)
            .map_err(io::Error::other)?;
        let bytes = renderer
            .activate_physical_bundle(&bundle, storage_limit)
            .map_err(io::Error::other)?;
        let mut receipt = super::private(&evidence.join("device.tsv"))?;
        writeln!(
            receipt,
            "device={} artifact={} sha256={} storage_grant={} allocation={}",
            renderer.physical_device_name(),
            bundle.name,
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            storage_limit,
            bytes
        )?;
        self.loaded = Some(Loaded {
            bundle,
            renderer,
            receipt,
            _artifact: file,
        });
        Ok(())
    }

    pub fn negotiate(&self, config: &Config, request: &[u8]) -> Result<[u8; 32], &'static str> {
        #[cfg(feature = "vulkan-extension")]
        if let Some(loaded) = &self.loaded {
            let bundle = &loaded.bundle;
            let schema = [
                bundle.digest.as_slice(),
                &bundle.operation.to_le_bytes(),
                &bundle.schema.to_le_bytes(),
            ]
            .concat();
            if request == schema {
                return Ok(aqueduct::cas::hash(
                    &[
                        b"Fresco physical binding 1",
                        config.token.as_slice(),
                        &config.generation.to_le_bytes(),
                        request,
                    ]
                    .concat(),
                ));
            }
        }
        let _ = (config, request);
        Err("unavailable")
    }

    pub fn render(
        &mut self,
        scene: &Snapshot,
        gain: f32,
        version: u64,
    ) -> Result<Vec<[f32; 4]>, &'static str> {
        #[cfg(feature = "vulkan-extension")]
        if let Some(loaded) = &mut self.loaded {
            let mut triangles = Vec::new();
            for (mesh, surface) in &scene.surfaces {
                for face in &mesh.triangles {
                    let [Some(a), Some(b), Some(c)] =
                        face.map(|index| mesh.positions.get(usize::from(index)).copied())
                    else {
                        return Err("invalid");
                    };
                    triangles.push(TraceTriangle {
                        vertices: [a, b, c],
                        albedo: surface.reflectance,
                    });
                }
            }
            let camera = &scene.camera;
            let view = TraceView {
                origin: camera.origin,
                lower_left: camera.lower_left,
                horizontal: camera.horizontal,
                vertical: camera.vertical,
                environment: scene.environment.radiance,
            };
            let frame = loaded
                .renderer
                .trace_with_gain(&triangles, &view, gain)
                .map_err(|e| match e {
                    fresco_vulkan::physical::EffectError::Capacity => "capacity",
                    fresco_vulkan::physical::EffectError::Invalid => "invalid",
                    fresco_vulkan::physical::EffectError::Device(source) => {
                        eprintln!("physical Vulkan submission: {source}");
                        "device"
                    }
                })?;
            writeln!(loaded.receipt, "completed={version} gain={gain}").map_err(|_| "output")?;
            return Ok(frame);
        }
        let _ = (scene, gain, version);
        Err("unsupported")
    }
}
