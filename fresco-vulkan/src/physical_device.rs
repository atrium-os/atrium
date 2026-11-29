//! One compute queue and one explicitly budgeted Vulkan memory allocation for a
//! retained physical worker. Render-pass images and readback staging belong to
//! the general-purpose headless renderer.
use crate::headless::{create_device, create_instance, pick_physical_device};
use crate::physical::{EffectError, TraceKernel, TraceTriangle, TraceView};
use anyhow::{ensure, Context, Result};
use ash::vk;
use fresco_bundle::physical::PhysicalBundle;
use std::{
    fs::File,
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
};

static UNRETIRED_DEVICE: AtomicBool = AtomicBool::new(false);

struct ContextDevice {
    device: ash::Device,
    instance: ash::Instance,
    _loader: ash::Entry,
}

impl Drop for ContextDevice {
    fn drop(&mut self) {
        // SAFETY: the kernel drops before its owning context. All submissions
        // have completed or the entire device has been lost.
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

struct Resources {
    kernel: TraceKernel,
    _context: ContextDevice,
    _artifact: File,
}

pub struct PhysicalRenderer {
    resources: Option<Resources>,
    allocation: u64,
    queue: vk::Queue,
    pub queue_family: u32,
    pub device_name: String,
}

impl PhysicalRenderer {
    pub fn new(
        width: u32,
        height: u32,
        bundle: &PhysicalBundle,
        artifact: File,
        grant: u64,
    ) -> Result<Self> {
        ensure!(
            (1..=1024).contains(&width) && (1..=1024).contains(&height),
            "trace extent outside 1..=1024"
        );
        ensure!(
            !UNRETIRED_DEVICE.load(Ordering::Acquire),
            "worker has an unretired device"
        );
        // SAFETY: the loader is kept alive until after the instance is destroyed.
        let loader = unsafe { ash::Entry::load() }.context("load Vulkan")?;
        let instance = create_instance(&loader)?;
        let selected =
            pick_physical_device(&instance, vk::QueueFlags::COMPUTE, vk::API_VERSION_1_1).and_then(
                |(physical, family)| {
                    Ok((
                        physical,
                        family,
                        create_device(&instance, physical, family)?,
                    ))
                },
            );
        let (physical, queue_family, device) = selected.inspect_err(|_| {
            // SAFETY: device creation has not succeeded and the instance has no live children.
            unsafe { instance.destroy_instance(None) };
        })?;
        let context = ContextDevice {
            device,
            instance,
            _loader: loader,
        };
        // SAFETY: the selected physical device and requested queue zero belong
        // to the live instance and device. No optional device features are enabled.
        let (properties, memory, queue) = unsafe {
            (
                context.instance.get_physical_device_properties(physical),
                context
                    .instance
                    .get_physical_device_memory_properties(physical),
                context.device.get_device_queue(queue_family, 0),
            )
        };
        let device_name = properties
            .device_name_as_c_str()?
            .to_string_lossy()
            .into_owned();
        let kernel = TraceKernel::new(
            &context.device,
            &memory,
            queue_family,
            properties.api_version,
            vk::Extent2D { width, height },
            Some(bundle),
            grant,
        )?;
        Ok(Self {
            allocation: kernel.storage_bytes,
            resources: Some(Resources {
                kernel,
                _context: context,
                _artifact: artifact,
            }),
            queue,
            queue_family,
            device_name,
        })
    }

    pub fn allocation_bytes(&self) -> u64 {
        self.allocation
    }

    pub fn submit_with_gain(
        &mut self,
        triangles: &[TraceTriangle],
        view: &TraceView,
        gain: f32,
    ) -> Result<Submission<'_>, EffectError> {
        let resources = self.resources.as_mut().ok_or(EffectError::Invalid)?;
        resources
            .kernel
            .submit_with_gain(self.queue, triangles, view, gain)?;
        Ok(Submission {
            kernel: &mut resources.kernel,
        })
    }

    pub fn trace_with_gain(
        &mut self,
        triangles: &[TraceTriangle],
        view: &TraceView,
        gain: f32,
    ) -> Result<Vec<[f32; 4]>, EffectError> {
        self.submit_with_gain(triangles, view, gain)?
            .readback()
            .map_err(EffectError::Device)
    }
}

/// A failed terminal wait leaves Vulkan objects in use. Retain the package
/// and device through process exit, even if reporting the failure also fails.
fn retire<T>(resources: T, wait: Result<()>, quarantine: &AtomicBool, mut diagnostic: impl Write) {
    if let Err(error) = wait {
        if error.downcast_ref::<vk::Result>() != Some(&vk::Result::ERROR_DEVICE_LOST) {
            quarantine.store(true, Ordering::Release);
            std::mem::forget(resources);
            let _ = writeln!(
                diagnostic,
                "physical fence did not retire, preserving worker resources: {error}"
            );
        }
    }
}

impl Drop for PhysicalRenderer {
    fn drop(&mut self) {
        if let Some(mut resources) = self.resources.take() {
            let wait = resources.kernel.wait();
            retire(resources, wait, &UNRETIRED_DEVICE, std::io::stderr());
        }
    }
}

/// A queue submission borrows the kernel and its storage until the caller
/// finishes readback or releases the borrow. Reuse waits on the same fence.
pub struct Submission<'a> {
    kernel: &'a mut TraceKernel,
}
impl Submission<'_> {
    pub fn is_complete(&self) -> Result<bool> {
        self.kernel.is_complete()
    }
    pub fn readback(self) -> Result<Vec<[f32; 4]>> {
        self.kernel.readback()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    struct Watch<'a>(&'a Cell<bool>);
    impl Drop for Watch<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    struct ClosedLog;
    impl Write for ClosedLog {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn terminal_fence_disposition_survives_a_closed_log() {
        for (result, expected_drop) in [
            (Ok(()), true),
            (Err(vk::Result::ERROR_DEVICE_LOST), true),
            (Err(vk::Result::TIMEOUT), false),
        ] {
            let dropped = Cell::new(false);
            let quarantined = AtomicBool::new(false);
            retire(
                Watch(&dropped),
                result.map_err(anyhow::Error::from),
                &quarantined,
                ClosedLog,
            );
            assert_eq!(dropped.get(), expected_drop);
            assert_eq!(quarantined.load(Ordering::Acquire), !expected_drop);
        }
    }
}
