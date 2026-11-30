//! One compute queue and one explicitly budgeted Vulkan memory allocation for a
//! retained physical worker. Render-pass images and readback staging belong to
//! the general-purpose headless renderer.
//!
//! Device contexts, memory charges, and terminal-fence quarantine are tracked
//! per `(owner_token, generation)` inside a `DeviceBudgetLedger` so exhausting
//! or faulting one owner never poisons a live sibling sharing the same service.
use crate::headless::{create_device, create_instance, pick_physical_device};
use crate::physical::{validate, EffectError, TraceKernel, TraceTriangle, TraceView};
use anyhow::{ensure, Context, Result};
use ash::vk;
use fresco_bundle::physical::PhysicalBundle;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::File,
    io::Write,
    sync::{Arc, Mutex, OnceLock},
};

pub const MAX_PHYSICAL_EXTENT: u32 = 1024;
/// Byte offset where the first RGBA32F plane starts inside the physical storage
/// buffer: 6 header rows + 128 triangles × 4 rows × 16 bytes.
pub const PHYSICAL_PIXEL_OFFSET: u64 = (6 + 4 * 128) * 16;

/// Unique identity of one admitted physical device context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OwnerContextId {
    pub owner_token: [u8; 16],
    pub generation: u64,
    pub context_serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetScope {
    Owner,
    Aggregate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetirementOutcome {
    Retired,
    DeviceLostRecovered,
    Quarantined,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnerBudgetSnapshot {
    pub limit_bytes: u64,
    pub charged_bytes: u64,
    pub quarantined_bytes: u64,
    pub active_contexts: usize,
    pub quarantined_generations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationError {
    InvalidGeneration,
    InvalidExtent { width: u32, height: u32 },
    InvalidAlignment(u64),
    InvalidGrant,
    QuarantinedGeneration { owner_token: [u8; 16], generation: u64 },
    BudgetExceeded {
        scope: BudgetScope,
        requested: u64,
        available: u64,
    },
    UnknownContext(OwnerContextId),
    DeviceLost(OwnerContextId),
    PendingFence(OwnerContextId),
    Validation(String),
}

impl fmt::Display for IsolationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGeneration => f.write_str("owner generation must be non-zero"),
            Self::InvalidExtent { width, height } => {
                write!(f, "trace extent {width}x{height} outside 1..={MAX_PHYSICAL_EXTENT}")
            }
            Self::InvalidAlignment(a) => write!(f, "invalid buffer alignment {a}"),
            Self::InvalidGrant => f.write_str("storage grant must be non-zero"),
            Self::QuarantinedGeneration { generation, .. } => {
                write!(f, "owner generation {generation} has an unretired quarantined device")
            }
            Self::BudgetExceeded {
                scope,
                requested,
                available,
            } => write!(
                f,
                "{scope:?} GPU storage budget exceeded: requested {requested} bytes, {available} available"
            ),
            Self::UnknownContext(id) => {
                write!(f, "unknown or already-retired device context {}", id.context_serial)
            }
            Self::DeviceLost(id) => {
                write!(f, "device context {} lost while fence was pending", id.context_serial)
            }
            Self::PendingFence(id) => {
                write!(f, "device context {} already has a pending fence", id.context_serial)
            }
            Self::Validation(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for IsolationError {}

/// Exact logical storage buffer size required for the retained physical scene
/// plus one (integrator-only) or two (extension post-pass) RGBA32F planes.
pub fn required_storage_bytes(
    width: u32,
    height: u32,
    with_bundle: bool,
) -> std::result::Result<u64, IsolationError> {
    if !(1..=MAX_PHYSICAL_EXTENT).contains(&width) || !(1..=MAX_PHYSICAL_EXTENT).contains(&height) {
        return Err(IsolationError::InvalidExtent { width, height });
    }
    let planes = if with_bundle { 2u64 } else { 1u64 };
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(16))
        .and_then(|n| n.checked_mul(planes))
        .ok_or(IsolationError::InvalidExtent { width, height })?;
    PHYSICAL_PIXEL_OFFSET
        .checked_add(pixels)
        .ok_or(IsolationError::InvalidExtent { width, height })
}

/// Page- or driver-aligned allocation size for a retained physical scene.
pub fn aligned_storage_bytes(
    width: u32,
    height: u32,
    with_bundle: bool,
    alignment: u64,
) -> std::result::Result<u64, IsolationError> {
    if alignment == 0 || !alignment.is_power_of_two() {
        return Err(IsolationError::InvalidAlignment(alignment));
    }
    let raw = required_storage_bytes(width, height, with_bundle)?;
    let mask = alignment - 1;
    raw.checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(IsolationError::InvalidAlignment(alignment))
}

struct ContextRecord {
    generation: u64,
    bytes: u64,
    quarantined: bool,
}

struct OwnerLedger {
    limit: u64,
    charged: u64,
    quarantined_bytes: u64,
    contexts: HashMap<u64, ContextRecord>,
    quarantined_generations: HashSet<u64>,
}

struct LedgerState {
    aggregate_limit: u64,
    aggregate_charged: u64,
    next_serial: u64,
    owners: HashMap<[u8; 16], OwnerLedger>,
}

/// Per-owner and aggregate GPU memory accounting plus per-context retirement
/// quarantine. Sibling owners share the aggregate ceiling while maintaining
/// independent grants, context serials, and quarantine boundaries.
pub struct DeviceBudgetLedger {
    state: Mutex<LedgerState>,
}

impl DeviceBudgetLedger {
    pub fn new(aggregate_limit: u64) -> std::result::Result<Self, IsolationError> {
        if aggregate_limit == 0 {
            return Err(IsolationError::InvalidGrant);
        }
        Ok(Self {
            state: Mutex::new(LedgerState {
                aggregate_limit,
                aggregate_charged: 0,
                next_serial: 0,
                owners: HashMap::new(),
            }),
        })
    }

    pub fn aggregate_limit(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).aggregate_limit
    }

    pub fn aggregate_charged(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).aggregate_charged
    }

    pub fn is_generation_quarantined(&self, owner_token: &[u8; 16], generation: u64) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .owners
            .get(owner_token)
            .is_some_and(|o| o.quarantined_generations.contains(&generation))
    }

    pub fn owner_snapshot(&self, owner_token: &[u8; 16]) -> OwnerBudgetSnapshot {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.owners.get(owner_token).map_or_else(
            OwnerBudgetSnapshot::default,
            |o| OwnerBudgetSnapshot {
                limit_bytes: o.limit,
                charged_bytes: o.charged,
                quarantined_bytes: o.quarantined_bytes,
                active_contexts: o.contexts.values().filter(|c| !c.quarantined).count(),
                quarantined_generations: o.quarantined_generations.len(),
            },
        )
    }

    /// Admit a new context for `(owner_token, generation)` charging
    /// `allocation_bytes` against both the owner's grant and the aggregate ceiling.
    pub fn admit_context(
        &self,
        owner_token: [u8; 16],
        generation: u64,
        owner_limit: u64,
        allocation_bytes: u64,
    ) -> std::result::Result<OwnerContextId, IsolationError> {
        if generation == 0 {
            return Err(IsolationError::InvalidGeneration);
        }
        if owner_limit == 0 || allocation_bytes == 0 {
            return Err(IsolationError::InvalidGrant);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(owner) = state.owners.get(&owner_token) {
            if owner.quarantined_generations.contains(&generation) {
                return Err(IsolationError::QuarantinedGeneration {
                    owner_token,
                    generation,
                });
            }
            let effective_limit = owner.limit.min(owner_limit);
            let available = effective_limit.saturating_sub(owner.charged);
            if allocation_bytes > available {
                return Err(IsolationError::BudgetExceeded {
                    scope: BudgetScope::Owner,
                    requested: allocation_bytes,
                    available,
                });
            }
        } else if allocation_bytes > owner_limit {
            return Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: allocation_bytes,
                available: owner_limit,
            });
        }

        let aggregate_available = state.aggregate_limit.saturating_sub(state.aggregate_charged);
        if allocation_bytes > aggregate_available {
            return Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Aggregate,
                requested: allocation_bytes,
                available: aggregate_available,
            });
        }

        state.next_serial = state
            .next_serial
            .checked_add(1)
            .ok_or(IsolationError::InvalidGeneration)?;
        let serial = state.next_serial;
        state.aggregate_charged = state
            .aggregate_charged
            .checked_add(allocation_bytes)
            .ok_or(IsolationError::BudgetExceeded {
                scope: BudgetScope::Aggregate,
                requested: allocation_bytes,
                available: aggregate_available,
            })?;

        let owner = state.owners.entry(owner_token).or_insert_with(|| OwnerLedger {
            limit: owner_limit,
            charged: 0,
            quarantined_bytes: 0,
            contexts: HashMap::new(),
            quarantined_generations: HashSet::new(),
        });
        owner.charged += allocation_bytes;
        owner.contexts.insert(
            serial,
            ContextRecord {
                generation,
                bytes: allocation_bytes,
                quarantined: false,
            },
        );
        Ok(OwnerContextId {
            owner_token,
            generation,
            context_serial: serial,
        })
    }

    /// Charge additional buffer bytes to an active context, enforcing both
    /// per-owner and aggregate ceilings atomically.
    pub fn charge_additional(
        &self,
        ctx: OwnerContextId,
        additional_bytes: u64,
    ) -> std::result::Result<u64, IsolationError> {
        if additional_bytes == 0 {
            return Err(IsolationError::InvalidGrant);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let aggregate_available = state.aggregate_limit.saturating_sub(state.aggregate_charged);
        let owner = state
            .owners
            .get(&ctx.owner_token)
            .ok_or(IsolationError::UnknownContext(ctx))?;
        let record = owner
            .contexts
            .get(&ctx.context_serial)
            .filter(|r| r.generation == ctx.generation && !r.quarantined)
            .ok_or(IsolationError::UnknownContext(ctx))?;
        let owner_available = owner.limit.saturating_sub(owner.charged);
        if additional_bytes > owner_available {
            return Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: additional_bytes,
                available: owner_available,
            });
        }
        if additional_bytes > aggregate_available {
            return Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Aggregate,
                requested: additional_bytes,
                available: aggregate_available,
            });
        }
        let new_ctx_bytes = record
            .bytes
            .checked_add(additional_bytes)
            .ok_or(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: additional_bytes,
                available: owner_available,
            })?;
        state.aggregate_charged += additional_bytes;
        let owner = state
            .owners
            .get_mut(&ctx.owner_token)
            .ok_or(IsolationError::UnknownContext(ctx))?;
        owner.charged += additional_bytes;
        if let Some(rec) = owner.contexts.get_mut(&ctx.context_serial) {
            rec.bytes = new_ctx_bytes;
        }
        Ok(new_ctx_bytes)
    }

    /// Retire one context according to its terminal fence wait result.
    ///
    /// - `Ok(())`: clean release of the context and its charged bytes.
    /// - `Err(vk::Result::ERROR_DEVICE_LOST)`: device loss releases this context's
    ///   budget so a replacement generation can recover cleanly.
    /// - Any other wait failure (e.g. `vk::Result::TIMEOUT`): quarantines ONLY
    ///   this `(owner_token, generation)` and retains its charged bytes so the
    ///   faulting owner cannot reclaim unretired resources while sibling owners
    ///   remain unaffected.
    pub fn retire_context(
        &self,
        ctx: OwnerContextId,
        wait: std::result::Result<(), vk::Result>,
    ) -> std::result::Result<RetirementOutcome, IsolationError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(owner) = state.owners.get_mut(&ctx.owner_token) else {
            return Err(IsolationError::UnknownContext(ctx));
        };
        let Some(record) = owner.contexts.get(&ctx.context_serial) else {
            return Err(IsolationError::UnknownContext(ctx));
        };
        if record.generation != ctx.generation || record.quarantined {
            return Err(IsolationError::UnknownContext(ctx));
        }
        match wait {
            Ok(()) => {
                if let Some(removed) = owner.contexts.remove(&ctx.context_serial) {
                    owner.charged = owner.charged.saturating_sub(removed.bytes);
                    state.aggregate_charged = state.aggregate_charged.saturating_sub(removed.bytes);
                }
                Ok(RetirementOutcome::Retired)
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => {
                if let Some(removed) = owner.contexts.remove(&ctx.context_serial) {
                    owner.charged = owner.charged.saturating_sub(removed.bytes);
                    state.aggregate_charged = state.aggregate_charged.saturating_sub(removed.bytes);
                }
                Ok(RetirementOutcome::DeviceLostRecovered)
            }
            Err(_) => {
                if let Some(rec) = owner.contexts.get_mut(&ctx.context_serial) {
                    rec.quarantined = true;
                    owner.quarantined_bytes = owner.quarantined_bytes.saturating_add(rec.bytes);
                }
                owner.quarantined_generations.insert(ctx.generation);
                Ok(RetirementOutcome::Quarantined)
            }
        }
    }
}

fn default_ledger() -> Arc<DeviceBudgetLedger> {
    static DEFAULT: OnceLock<Arc<DeviceBudgetLedger>> = OnceLock::new();
    Arc::clone(DEFAULT.get_or_init(|| {
        Arc::new(
            DeviceBudgetLedger::new(u64::MAX)
                .expect("u64::MAX is a valid default aggregate budget"),
        )
    }))
}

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
    context_id: OwnerContextId,
    ledger: Arc<DeviceBudgetLedger>,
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
        Self::new_for_owner(
            width,
            height,
            bundle,
            artifact,
            grant,
            [0u8; 16],
            1,
            default_ledger(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_for_owner(
        width: u32,
        height: u32,
        bundle: &PhysicalBundle,
        artifact: File,
        grant: u64,
        owner_token: [u8; 16],
        generation: u64,
        ledger: Arc<DeviceBudgetLedger>,
    ) -> Result<Self> {
        required_storage_bytes(width, height, true)?;
        ensure!(generation != 0, "owner generation must be non-zero");
        ensure!(
            !ledger.is_generation_quarantined(&owner_token, generation),
            "owner generation {generation} has an unretired device"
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
        let allocation = kernel.storage_bytes;
        let context_id = ledger.admit_context(owner_token, generation, grant, allocation)?;
        Ok(Self {
            context_id,
            ledger,
            allocation,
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

    pub fn context_id(&self) -> OwnerContextId {
        self.context_id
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

/// A failed terminal wait other than `ERROR_DEVICE_LOST` leaves Vulkan objects
/// in use. Quarantine ONLY this context's `(owner_token, generation)` in the
/// ledger and preserve its resources through process exit without poisoning
/// sibling owners.
fn retire_with_ledger<T>(
    resources: T,
    wait: Result<()>,
    ctx: OwnerContextId,
    ledger: &DeviceBudgetLedger,
    mut diagnostic: impl Write,
) -> RetirementOutcome {
    let vk_wait = match &wait {
        Ok(()) => Ok(()),
        Err(error) => Err(error
            .downcast_ref::<vk::Result>()
            .copied()
            .unwrap_or(vk::Result::ERROR_UNKNOWN)),
    };
    let outcome = ledger
        .retire_context(ctx, vk_wait)
        .unwrap_or(RetirementOutcome::Quarantined);
    if outcome == RetirementOutcome::Quarantined {
        std::mem::forget(resources);
        if let Err(error) = wait {
            let _ = writeln!(
                diagnostic,
                "physical fence did not retire for context {}, preserving owner resources: {error}",
                ctx.context_serial
            );
        }
    }
    outcome
}

impl Drop for PhysicalRenderer {
    fn drop(&mut self) {
        if let Some(mut resources) = self.resources.take() {
            let wait = resources.kernel.wait();
            retire_with_ledger(
                resources,
                wait,
                self.context_id,
                &self.ledger,
                std::io::stderr(),
            );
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

/// Deterministic host/simulator fence disposition for testing pending-fence
/// isolation and recovery without requiring physical GPU hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimulatedFenceOutcome {
    Signaled,
    DeviceLost,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimulatedColourMode {
    Swizzle,
    Preserve,
}

struct PendingSimulatedFence {
    outcome: SimulatedFenceOutcome,
    pixels: Vec<[f32; 4]>,
}

struct SimulatedResources {
    _plane: Vec<[f32; 4]>,
}

/// Host/simulator physical device context sharing `DeviceBudgetLedger`,
/// `OwnerContextId`, `validate`, `aligned_storage_bytes`, and `retire_with_ledger`
/// with `PhysicalRenderer`.
pub struct SimulatedPhysicalContext {
    width: u32,
    height: u32,
    mode: SimulatedColourMode,
    context_id: OwnerContextId,
    ledger: Arc<DeviceBudgetLedger>,
    allocation: u64,
    resources: Option<SimulatedResources>,
    pending: Option<PendingSimulatedFence>,
    retired: bool,
    lost: bool,
    quarantined: bool,
}

impl SimulatedPhysicalContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u32,
        height: u32,
        with_bundle: bool,
        mode: SimulatedColourMode,
        owner_token: [u8; 16],
        generation: u64,
        owner_limit: u64,
        alignment: u64,
        ledger: Arc<DeviceBudgetLedger>,
    ) -> std::result::Result<Self, IsolationError> {
        let allocation = aligned_storage_bytes(width, height, with_bundle, alignment)?;
        let context_id = ledger.admit_context(owner_token, generation, owner_limit, allocation)?;
        let pixel_count = usize::try_from(u64::from(width) * u64::from(height))
            .map_err(|_| IsolationError::InvalidExtent { width, height })?;
        Ok(Self {
            width,
            height,
            mode,
            context_id,
            ledger,
            allocation,
            resources: Some(SimulatedResources {
                _plane: vec![[0.0; 4]; pixel_count],
            }),
            pending: None,
            retired: false,
            lost: false,
            quarantined: false,
        })
    }

    pub fn context_id(&self) -> OwnerContextId {
        self.context_id
    }

    pub fn allocation_bytes(&self) -> u64 {
        self.allocation
    }

    /// Attempt to admit additional device buffer bytes on this live context.
    pub fn allocate_extra(&mut self, bytes: u64) -> std::result::Result<u64, IsolationError> {
        if self.quarantined {
            return Err(IsolationError::QuarantinedGeneration {
                owner_token: self.context_id.owner_token,
                generation: self.context_id.generation,
            });
        }
        if self.lost || self.retired {
            return Err(IsolationError::DeviceLost(self.context_id));
        }
        let updated = self.ledger.charge_additional(self.context_id, bytes)?;
        self.allocation = updated;
        Ok(updated)
    }

    /// Validate scene bounds and submit work with an explicit pending fence.
    pub fn submit_with_gain(
        &mut self,
        triangles: &[TraceTriangle],
        view: &TraceView,
        gain: f32,
        fence_outcome: SimulatedFenceOutcome,
    ) -> std::result::Result<SimulatedSubmission<'_>, IsolationError> {
        if self.quarantined {
            return Err(IsolationError::QuarantinedGeneration {
                owner_token: self.context_id.owner_token,
                generation: self.context_id.generation,
            });
        }
        if self.lost || self.retired {
            return Err(IsolationError::DeviceLost(self.context_id));
        }
        if self.pending.is_some() {
            return Err(IsolationError::PendingFence(self.context_id));
        }
        if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
            return Err(IsolationError::Validation("invalid colour gain".into()));
        }
        validate(
            vk::Extent2D {
                width: self.width,
                height: self.height,
            },
            triangles,
            view,
            64,
            2,
        )
        .map_err(|e| IsolationError::Validation(e.to_string()))?;

        let albedo = triangles.first().map_or([1.0; 3], |t| t.albedo);
        let [r, g, b] = [0, 1, 2].map(|i| view.environment[i] * albedo[i] * gain);
        let pixel = match self.mode {
            SimulatedColourMode::Swizzle => [b, g, r, 1.0],
            SimulatedColourMode::Preserve => [r, g, b, 1.0],
        };
        let count = (self.width as usize) * (self.height as usize);
        self.pending = Some(PendingSimulatedFence {
            outcome: fence_outcome,
            pixels: vec![pixel; count],
        });
        Ok(SimulatedSubmission { ctx: self })
    }

    fn finish_pending(&mut self) -> std::result::Result<Vec<[f32; 4]>, IsolationError> {
        let Some(pending) = self.pending.take() else {
            return Err(IsolationError::Validation("no pending submission".into()));
        };
        match pending.outcome {
            SimulatedFenceOutcome::Signaled => Ok(pending.pixels),
            SimulatedFenceOutcome::DeviceLost => {
                self.lost = true;
                self.retired = true;
                if let Some(resources) = self.resources.take() {
                    retire_with_ledger(
                        resources,
                        Err(anyhow::Error::from(vk::Result::ERROR_DEVICE_LOST)),
                        self.context_id,
                        &self.ledger,
                        std::io::sink(),
                    );
                }
                Err(IsolationError::DeviceLost(self.context_id))
            }
            SimulatedFenceOutcome::Timeout => {
                self.quarantined = true;
                self.retired = true;
                if let Some(resources) = self.resources.take() {
                    retire_with_ledger(
                        resources,
                        Err(anyhow::Error::from(vk::Result::TIMEOUT)),
                        self.context_id,
                        &self.ledger,
                        std::io::sink(),
                    );
                }
                Err(IsolationError::QuarantinedGeneration {
                    owner_token: self.context_id.owner_token,
                    generation: self.context_id.generation,
                })
            }
        }
    }
}

impl Drop for SimulatedPhysicalContext {
    fn drop(&mut self) {
        if self.retired {
            return;
        }
        self.retired = true;
        let wait = match self.pending.take().map(|p| p.outcome) {
            None | Some(SimulatedFenceOutcome::Signaled) => Ok(()),
            Some(SimulatedFenceOutcome::DeviceLost) => {
                Err(anyhow::Error::from(vk::Result::ERROR_DEVICE_LOST))
            }
            Some(SimulatedFenceOutcome::Timeout) => Err(anyhow::Error::from(vk::Result::TIMEOUT)),
        };
        if let Some(resources) = self.resources.take() {
            retire_with_ledger(resources, wait, self.context_id, &self.ledger, std::io::sink());
        }
    }
}

pub struct SimulatedSubmission<'a> {
    ctx: &'a mut SimulatedPhysicalContext,
}

impl SimulatedSubmission<'_> {
    pub fn context_id(&self) -> OwnerContextId {
        self.ctx.context_id
    }

    pub fn is_complete(&self) -> bool {
        self.ctx
            .pending
            .as_ref()
            .is_some_and(|p| p.outcome == SimulatedFenceOutcome::Signaled)
    }

    pub fn wait_and_readback(self) -> std::result::Result<Vec<[f32; 4]>, IsolationError> {
        self.ctx.finish_pending()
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

    fn sample_triangle(albedo: [f32; 3]) -> TraceTriangle {
        TraceTriangle {
            vertices: [[0.0, -1.0, 0.0], [1.0, -1.0, 0.0], [1.0, 1.0, 0.0]],
            albedo,
        }
    }

    fn sample_view(environment: [f32; 3]) -> TraceView {
        TraceView {
            origin: [0.0, 0.0, 1.0],
            lower_left: [-1.0, -1.0, 0.0],
            horizontal: [2.0, 0.0, 0.0],
            vertical: [0.0, 2.0, 0.0],
            environment,
        }
    }

    #[test]
    fn terminal_fence_disposition_survives_a_closed_log_and_quarantines_only_faulting_owner() {
        for (result, expected_drop, expected_outcome) in [
            (Ok(()), true, RetirementOutcome::Retired),
            (
                Err(vk::Result::ERROR_DEVICE_LOST),
                true,
                RetirementOutcome::DeviceLostRecovered,
            ),
            (
                Err(vk::Result::TIMEOUT),
                false,
                RetirementOutcome::Quarantined,
            ),
        ] {
            let ledger = Arc::new(DeviceBudgetLedger::new(1 << 20).unwrap());
            let owner_a = [0xaa; 16];
            let owner_b = [0xbb; 16];
            let ctx_a = ledger.admit_context(owner_a, 1, 200_000, 161_888).unwrap();
            let ctx_b = ledger.admit_context(owner_b, 1, 200_000, 161_888).unwrap();
            assert_ne!(ctx_a.context_serial, ctx_b.context_serial);

            let dropped = Cell::new(false);
            let outcome = retire_with_ledger(
                Watch(&dropped),
                result.map_err(anyhow::Error::from),
                ctx_a,
                &ledger,
                ClosedLog,
            );
            assert_eq!(outcome, expected_outcome);
            assert_eq!(dropped.get(), expected_drop);
            assert_eq!(
                ledger.is_generation_quarantined(&owner_a, 1),
                !expected_drop
            );
            // Sibling B is NEVER quarantined regardless of A's terminal fence error.
            assert!(!ledger.is_generation_quarantined(&owner_b, 1));
            assert_eq!(ledger.owner_snapshot(&owner_b).charged_bytes, 161_888);
            assert_eq!(
                ledger.retire_context(ctx_b, Ok(())),
                Ok(RetirementOutcome::Retired)
            );
            assert_eq!(ledger.owner_snapshot(&owner_b).charged_bytes, 0);
        }
    }

    #[test]
    fn admitted_buffer_and_scene_bounds_enforced_before_submission() {
        let ledger = Arc::new(DeviceBudgetLedger::new(1 << 20).unwrap());
        let owner = [0x11; 16];
        let exact = aligned_storage_bytes(80, 60, true, 32).unwrap();
        assert_eq!(exact, 161_888);

        // One byte short of required storage must be refused.
        assert_eq!(
            SimulatedPhysicalContext::new(
                80,
                60,
                true,
                SimulatedColourMode::Swizzle,
                owner,
                1,
                exact - 1,
                32,
                Arc::clone(&ledger),
            )
            .err(),
            Some(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: exact,
                available: exact - 1,
            })
        );
        assert_eq!(ledger.aggregate_charged(), 0);

        // Extent above 1024 refused.
        assert_eq!(
            required_storage_bytes(1025, 60, true),
            Err(IsolationError::InvalidExtent {
                width: 1025,
                height: 60
            })
        );

        // Exact grant admitted; invalid scene inputs rejected without retiring context.
        let mut ctx = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Swizzle,
            owner,
            1,
            exact,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        let too_many_tris = vec![sample_triangle([0.5; 3]); 129];
        assert!(matches!(
            ctx.submit_with_gain(
                &too_many_tris,
                &sample_view([0.5; 3]),
                1.0,
                SimulatedFenceOutcome::Signaled,
            ),
            Err(IsolationError::Validation(_))
        ));
        assert!(matches!(
            ctx.submit_with_gain(
                &[sample_triangle([0.5; 3])],
                &sample_view([0.5; 3]),
                f32::NAN,
                SimulatedFenceOutcome::Signaled,
            ),
            Err(IsolationError::Validation(_))
        ));
    }

    #[test]
    fn sibling_budget_exhaustion_refuses_owner_a_while_owner_b_continues_cleanly() {
        let ledger = Arc::new(DeviceBudgetLedger::new(400_000).unwrap());
        let owner_a = [0xa1; 16];
        let owner_b = [0xb2; 16];

        let mut ctx_a = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Swizzle,
            owner_a,
            1,
            200_000,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        let mut ctx_b = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Preserve,
            owner_b,
            1,
            200_000,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        assert_ne!(ctx_a.context_id(), ctx_b.context_id());
        assert_eq!(ctx_a.allocation_bytes(), 161_888);
        assert_eq!(ctx_b.allocation_bytes(), 161_888);
        assert_eq!(ledger.aggregate_charged(), 323_776);

        // Exhaust A's per-owner remaining headroom (38_112 bytes left in A's 200_000 grant).
        assert_eq!(
            ctx_a.allocate_extra(38_113),
            Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: 38_113,
                available: 38_112,
            })
        );
        // A fills its exact remaining owner grant cleanly.
        assert_eq!(ctx_a.allocate_extra(38_112), Ok(200_000));
        // Any further allocation by A (either extra buffer or second context) is refused.
        assert_eq!(
            ctx_a.allocate_extra(1),
            Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                requested: 1,
                available: 0,
            })
        );
        assert!(matches!(
            SimulatedPhysicalContext::new(
                80,
                60,
                true,
                SimulatedColourMode::Swizzle,
                owner_a,
                2,
                200_000,
                32,
                Arc::clone(&ledger),
            ),
            Err(IsolationError::BudgetExceeded {
                scope: BudgetScope::Owner,
                ..
            })
        ));

        // Sibling B's allocation and rendering remain completely intact.
        assert_eq!(ledger.owner_snapshot(&owner_b).charged_bytes, 161_888);
        let tri_b = [sample_triangle([0.5, 0.25, 0.75])];
        let view_b = sample_view([0.25, 0.75, 0.5]);
        let frame_b = ctx_b
            .submit_with_gain(&tri_b, &view_b, 0.5, SimulatedFenceOutcome::Signaled)
            .unwrap()
            .wait_and_readback()
            .unwrap();
        assert_eq!(frame_b.len(), 80 * 60);
        // Preserve mode: [R, G, B, 1.0]
        assert_eq!(frame_b[0], [0.25 * 0.5 * 0.5, 0.75 * 0.25 * 0.5, 0.5 * 0.75 * 0.5, 1.0]);
    }

    #[test]
    fn pending_fence_device_loss_and_timeout_isolate_sibling_and_allow_clean_recovery() {
        let ledger = Arc::new(DeviceBudgetLedger::new(500_000).unwrap());
        let owner_a = [0xaa; 16];
        let owner_b = [0xbb; 16];

        // Phase 1: A hits ERROR_DEVICE_LOST while both A and B have pending fences.
        let mut ctx_a1 = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Swizzle,
            owner_a,
            1,
            200_000,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        let mut ctx_b = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Preserve,
            owner_b,
            1,
            200_000,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        let id_a1 = ctx_a1.context_id();
        let id_b = ctx_b.context_id();
        assert_ne!(id_a1.context_serial, id_b.context_serial);

        let tri_a = [sample_triangle([0.5, 0.25, 0.75])];
        let view_a = sample_view([0.75, 0.5, 0.25]);
        let tri_b = [sample_triangle([0.5, 0.25, 0.75])];
        let view_b = sample_view([0.25, 0.75, 0.5]);

        let sub_a = ctx_a1
            .submit_with_gain(&tri_a, &view_a, 0.5, SimulatedFenceOutcome::DeviceLost)
            .unwrap();
        assert!(!sub_a.is_complete());
        let sub_b = ctx_b
            .submit_with_gain(&tri_b, &view_b, 0.75, SimulatedFenceOutcome::Signaled)
            .unwrap();
        assert!(sub_b.is_complete());

        // A's pending fence fails with DeviceLost; A's budget is released cleanly.
        assert_eq!(sub_a.wait_and_readback(), Err(IsolationError::DeviceLost(id_a1)));
        assert_eq!(ledger.owner_snapshot(&owner_a).charged_bytes, 0);
        assert_eq!(ledger.owner_snapshot(&owner_a).active_contexts, 0);
        // Stale lost context cannot submit again.
        assert_eq!(
            ctx_a1
                .submit_with_gain(&tri_a, &view_a, 0.5, SimulatedFenceOutcome::Signaled)
                .err(),
            Some(IsolationError::DeviceLost(id_a1))
        );

        // Sibling B's in-flight submission completes cleanly with exact pixels.
        let frame_b1 = sub_b.wait_and_readback().unwrap();
        assert_eq!(
            frame_b1[0],
            [0.25 * 0.5 * 0.75, 0.75 * 0.25 * 0.75, 0.5 * 0.75 * 0.75, 1.0]
        );
        assert_eq!(ctx_b.context_id(), id_b);
        assert_eq!(ledger.owner_snapshot(&owner_b).charged_bytes, 161_888);

        // A recovers on generation 2 with a distinct context_serial and renders cleanly.
        let mut ctx_a2 = SimulatedPhysicalContext::new(
            80,
            60,
            true,
            SimulatedColourMode::Swizzle,
            owner_a,
            2,
            200_000,
            32,
            Arc::clone(&ledger),
        )
        .unwrap();
        let id_a2 = ctx_a2.context_id();
        assert_ne!(id_a2.context_serial, id_a1.context_serial);
        assert_ne!(id_a2.context_serial, id_b.context_serial);
        let frame_a2 = ctx_a2
            .submit_with_gain(&tri_a, &view_a, 0.5, SimulatedFenceOutcome::Signaled)
            .unwrap()
            .wait_and_readback()
            .unwrap();
        // Swizzle mode: [B, G, R, 1.0]
        assert_eq!(
            frame_a2[0],
            [0.25 * 0.75 * 0.5, 0.5 * 0.25 * 0.5, 0.75 * 0.5 * 0.5, 1.0]
        );

        // Phase 2: A gen 2 hits a pending-fence TIMEOUT -> ONLY (owner_a, gen 2)
        // is quarantined and retains its charged bytes; sibling B continues cleanly!
        let sub_a2_timeout = ctx_a2
            .submit_with_gain(&tri_a, &view_a, 0.5, SimulatedFenceOutcome::Timeout)
            .unwrap();
        assert_eq!(
            sub_a2_timeout.wait_and_readback(),
            Err(IsolationError::QuarantinedGeneration {
                owner_token: owner_a,
                generation: 2,
            })
        );
        assert!(ledger.is_generation_quarantined(&owner_a, 2));
        assert_eq!(ledger.owner_snapshot(&owner_a).quarantined_bytes, 161_888);
        assert_eq!(ledger.owner_snapshot(&owner_a).charged_bytes, 161_888);

        // Re-admitting A's quarantined generation 2 is refused.
        assert_eq!(
            SimulatedPhysicalContext::new(
                80,
                60,
                true,
                SimulatedColourMode::Swizzle,
                owner_a,
                2,
                200_000,
                32,
                Arc::clone(&ledger),
            )
            .err(),
            Some(IsolationError::QuarantinedGeneration {
                owner_token: owner_a,
                generation: 2,
            })
        );

        // Sibling B is completely unaffected by A's quarantine and completes frame 2.
        assert!(!ledger.is_generation_quarantined(&owner_b, 1));
        let frame_b2 = ctx_b
            .submit_with_gain(&tri_b, &view_b, 0.75, SimulatedFenceOutcome::Signaled)
            .unwrap()
            .wait_and_readback()
            .unwrap();
        assert_eq!(frame_b2, frame_b1);
        drop(ctx_b);
        assert_eq!(ledger.owner_snapshot(&owner_b).charged_bytes, 0);
        // Only A's quarantined context charge remains on the aggregate ledger.
        assert_eq!(ledger.aggregate_charged(), 161_888);
    }
}
