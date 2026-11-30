#[cfg(feature = "vulkan-extension")]
use super::err;
#[cfg(any(test, feature = "vulkan-extension"))]
use fresco_3d::AuthorizedOperation;
#[cfg(feature = "vulkan-extension")]
use fresco_3d::OperationScope;
use fresco_3d::{NegotiatedBinding, OperationTable, Snapshot};
#[cfg(feature = "vulkan-extension")]
use std::io;

#[cfg(feature = "vulkan-extension")]
use {
    fresco_bundle::physical::PhysicalBundle,
    fresco_vulkan::{
        physical::{TraceTriangle, TraceView},
        DeviceBudgetLedger, PhysicalRenderer,
    },
    std::{fs::File, io::Write, path::Path, sync::Arc},
};

#[cfg(test)]
type TestEffectFn = Box<dyn FnMut(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str> + Send>;

#[derive(Default)]
pub(super) struct Extensions {
    table: Option<OperationTable>,
    #[cfg(feature = "vulkan-extension")]
    loaded: Option<Loaded>,
    #[cfg(test)]
    test_effect: Option<TestEffectFn>,
}

#[cfg(feature = "vulkan-extension")]
struct Loaded {
    renderer: PhysicalRenderer,
    receipt: File,
}

impl Extensions {
    #[cfg(test)]
    pub fn with_test_table(
        table: OperationTable,
        effect: impl FnMut(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str> + Send + 'static,
    ) -> Self {
        Self {
            table: Some(table),
            #[cfg(feature = "vulkan-extension")]
            loaded: None,
            test_effect: Some(Box::new(effect)),
        }
    }

    #[cfg(test)]
    pub fn discover(&self) -> &[AuthorizedOperation] {
        self.table.as_ref().map_or(&[], OperationTable::discover)
    }

    #[cfg(feature = "vulkan-extension")]
    #[allow(clippy::too_many_arguments)]
    pub fn install(
        &mut self,
        file: File,
        digest: [u8; 32],
        storage_limit: u64,
        evidence: &Path,
        namespace: Option<&str>,
        owner_token: [u8; 16],
        generation: u64,
        scope: OperationScope,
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
        let descriptor = AuthorizedOperation::new(
            bundle.digest,
            bundle.name.clone(),
            bundle.operation,
            bundle.schema,
            scope,
        )
        .map_err(|_| err("invalid physical operation descriptor"))?;
        let mut table = match self.table.take() {
            Some(existing)
                if existing.owner_token() == owner_token && existing.generation() == generation =>
            {
                existing
            }
            Some(_) => return Err(err("extension table identity mismatch")),
            None => OperationTable::new(owner_token, generation)
                .map_err(|_| err("invalid worker generation"))?,
        };
        if let Err(conflict) = table.register(descriptor) {
            self.table = Some(table);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                conflict.to_string(),
            ));
        }
        let ledger = match DeviceBudgetLedger::new(storage_limit) {
            Ok(ledger) => Arc::new(ledger),
            Err(e) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
            }
        };
        let renderer = PhysicalRenderer::new_for_owner(
            fresco_3d::WIDTH as u32,
            fresco_3d::HEIGHT as u32,
            &bundle,
            file,
            storage_limit,
            owner_token,
            generation,
            ledger,
        )
        .map_err(io::Error::other)?;
        let bytes = renderer.allocation_bytes();
        let mut receipt = super::private(&evidence.join("device.tsv"))?;
        writeln!(
            receipt,
            "device={} artifact={} sha256={} storage_grant={} allocation={} queue_family={}",
            renderer.device_name,
            bundle.name,
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            storage_limit,
            bytes,
            renderer.queue_family
        )?;
        self.table = Some(table);
        self.loaded = Some(Loaded { renderer, receipt });
        Ok(())
    }

    pub fn negotiate(
        &mut self,
        token: &[u8; 16],
        generation: u64,
        request: &[u8],
    ) -> Result<NegotiatedBinding, &'static str> {
        let Some(table) = &mut self.table else {
            return Err("unavailable");
        };
        if &table.owner_token() != token || table.generation() != generation {
            return Err("unavailable");
        }
        table.negotiate(request).map_err(|_| "unavailable")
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
        #[cfg(test)]
        if let Some(effect) = &mut self.test_effect {
            return effect(scene, gain, version);
        }
        let _ = (scene, gain, version);
        Err("unsupported")
    }
}
