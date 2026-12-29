// Queue lifecycle, IB / COPY / VCN submission validation, CWSR LONG_RUNNING gating,
// and ISR/watchdog completion & fault upcalls.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.2, 4.4, 4.6, 4.7.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::abi::{
    AtriumGpuCopyOp, AtriumGpuQueueQueryFault, AtriumGpuVcnSubmit, Errno, ATRIUM_GPU_COPY_MAX_BYTES,
    ATRIUM_GPU_COPY_MAX_OPS, ATRIUM_GPU_COPY_OP_COPY, ATRIUM_GPU_COPY_OP_FILL,
    ATRIUM_GPU_ERR_CANCELLED, ATRIUM_GPU_ERR_DEPENDENCY, ATRIUM_GPU_ERR_NONE, ATRIUM_GPU_ERR_RESET,
    ATRIUM_GPU_PREEMPT_WAVE, ATRIUM_GPU_PRIORITY_CRITICAL, ATRIUM_GPU_PRIORITY_HIGH,
    ATRIUM_GPU_PRIORITY_LEVELS, ATRIUM_GPU_PRIORITY_NORMAL, ATRIUM_GPU_QFAM_USER_MODE,
    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE, ATRIUM_GPU_QUEUE_FAMILY_COPY,
    ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC, ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC,
    ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO, ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING,
    ATRIUM_GPU_QUEUE_FLAG_USER_MODE, ATRIUM_GPU_QUEUE_FLAG_VALID_MASK, ATRIUM_GPU_VCN_FLAG_10BIT,
    ATRIUM_GPU_VCN_MAX_PARAMS_BYTES, ATRIUM_GPU_VCN_MAX_REFS, ATRIUM_GPU_VCN_PITCH_ALIGN,
};
use super::account::{Account, Charge, ResourceKind};
use super::backend::{CallerCred, DeviceDesc, GpuHwBackend, QueueSpec, UQueueMapLayout, VcnCheckedCmd};
use super::bo::Bo;
use super::sync::FeMtx;
use super::syncobj::Syncobj;
use super::vm::Vm;

pub const VCN_MIN_DIM: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultRecord {
    pub error: u32,
    pub seqno: u64,
    pub fault_va: u64,
    pub fault_flags: u32,
}

impl Default for FaultRecord {
    fn default() -> Self {
        Self {
            error: ATRIUM_GPU_ERR_NONE,
            seqno: 0,
            fault_va: 0,
            fault_flags: 0,
        }
    }
}

struct PendingSubmission<B: GpuHwBackend> {
    seqno: u64,
    out_deps: Vec<(Arc<Syncobj>, u64)>,
    /// BOs pinned for the lifetime of this submission until fence completion or reset (§2.3).
    _pinned_bos: Vec<Arc<Bo<B>>>,
    submitted_ns: u64,
    _inflight_charge: Charge,
}

enum QueueHw<B: GpuHwBackend> {
    Kernel(B::HwQueue),
    User(B::HwUQueue),
}

struct QueueState<B: GpuHwBackend> {
    next_seqno: u64,
    faulted: bool,
    fault: FaultRecord,
    pending: VecDeque<PendingSubmission<B>>,
}

/// Kernel-mediated or user-mode GPU execution queue.
pub struct Queue<B: GpuHwBackend> {
    id: u64,
    device_id: u64,
    family_id: u32,
    engine: u32,
    priority: u32,
    long_running: bool,
    user_mode: bool,
    vm: Arc<Vm<B>>,
    account: Arc<Account>,
    _queue_charge: Charge,
    _cwsr_charge: Option<Charge>,
    hw: QueueHw<B>,
    state: FeMtx<QueueState<B>>,
}

impl<B: GpuHwBackend> Queue<B> {
    /// Validate `QUEUE_CREATE` policy, capabilities, quotas, and create the queue.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        id: u64,
        device_id: u64,
        hw_backend: &B,
        desc: &DeviceDesc,
        cred: &CallerCred,
        allow_user_queues: bool,
        vm: Arc<Vm<B>>,
        family_id: u32,
        priority: u32,
        flags: u32,
    ) -> Result<Arc<Self>, Errno> {
        if (flags & !ATRIUM_GPU_QUEUE_FLAG_VALID_MASK) != 0 {
            return Err(Errno::Einval);
        }
        let qfam = desc.queue_family(family_id).ok_or(Errno::Eopnotsupp)?;

        let user_mode = (flags & ATRIUM_GPU_QUEUE_FLAG_USER_MODE) != 0;
        let explicit_prio = (flags & ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO) != 0;
        let long_running = (flags & ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING) != 0;

        let effective_prio = if explicit_prio {
            if priority >= ATRIUM_GPU_PRIORITY_LEVELS {
                return Err(Errno::Einval);
            }
            priority
        } else {
            ATRIUM_GPU_PRIORITY_NORMAL
        };

        let account = Arc::clone(vm.account());

        // HIGH priority is reserved for compositor or broker-assigned SCHED_JAIL overrides;
        // CRITICAL priority requires BOTH compositor account AND active compositor_lease.
        if effective_prio == ATRIUM_GPU_PRIORITY_HIGH && !account.is_compositor() {
            return Err(Errno::Eperm);
        }
        if effective_prio == ATRIUM_GPU_PRIORITY_CRITICAL {
            if !account.is_compositor() {
                return Err(Errno::Eperm);
            }
            hw_backend.check_compositor_lease(cred)?;
        }

        // User-mode queues require hardware support and CLIENT_ALLOW_USER_QUEUES.
        if user_mode {
            if (qfam.flags & ATRIUM_GPU_QFAM_USER_MODE) == 0 {
                return Err(Errno::Eopnotsupp);
            }
            if !allow_user_queues {
                return Err(Errno::Eperm);
            }
            if long_running {
                return Err(Errno::Einval);
            }
        }

        // LONG_RUNNING compute queues require COMPUTE + PREEMPT_WAVE (CWSR) + <= 2/jail + CWSR VRAM charge.
        let cwsr_charge = if long_running {
            if family_id != ATRIUM_GPU_QUEUE_FAMILY_COMPUTE {
                return Err(Errno::Einval);
            }
            let preempt = desc
                .preemption_for(family_id)
                .ok_or(Errno::Eopnotsupp)?;
            if preempt.granularity < ATRIUM_GPU_PREEMPT_WAVE {
                return Err(Errno::Eopnotsupp);
            }
            if desc.cwsr_save_bytes > 0 {
                Some(account.try_charge(ResourceKind::VramBytes(desc.cwsr_save_bytes))?)
            } else {
                None
            }
        } else {
            None
        };

        let queue_charge = account.try_charge(ResourceKind::Queue { long_running })?;

        let spec = QueueSpec {
            family_id,
            engine: qfam.engine,
            priority: effective_prio,
            user_mode,
            long_running,
            jail_id: account.jail_id(),
            owner_uid: account.owner_uid(),
            sched_weight: account.sched_weight(),
        };

        let hw = if user_mode {
            QueueHw::User(hw_backend.uqueue_create(vm.hw(), &spec)?)
        } else {
            QueueHw::Kernel(hw_backend.queue_create(vm.hw(), &spec)?)
        };

        Ok(Arc::new(Self {
            id,
            device_id,
            family_id,
            engine: qfam.engine,
            priority: effective_prio,
            long_running,
            user_mode,
            vm,
            account,
            _queue_charge: queue_charge,
            _cwsr_charge: cwsr_charge,
            hw,
            state: FeMtx::new(QueueState {
                next_seqno: 1,
                faulted: false,
                fault: FaultRecord::default(),
                pending: VecDeque::new(),
            }),
        }))
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn device_id(&self) -> u64 {
        self.device_id
    }

    pub fn family_id(&self) -> u32 {
        self.family_id
    }

    pub fn engine(&self) -> u32 {
        self.engine
    }

    pub fn priority(&self) -> u32 {
        self.priority
    }

    pub fn is_long_running(&self) -> bool {
        self.long_running
    }

    pub fn is_user_mode(&self) -> bool {
        self.user_mode
    }

    pub fn vm(&self) -> &Arc<Vm<B>> {
        &self.vm
    }

    pub fn account(&self) -> &Arc<Account> {
        &self.account
    }

    pub fn map_user_queue(&self, hw_backend: &B) -> Result<UQueueMapLayout, Errno> {
        match &self.hw {
            QueueHw::User(uq) => hw_backend.uqueue_map(uq),
            QueueHw::Kernel(_) => Err(Errno::Eopnotsupp),
        }
    }

    /// Submit an indirect buffer on GFX / COMPUTE queues.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_ib(
        &self,
        hw_backend: &B,
        desc: &DeviceDesc,
        cred: &CallerCred,
        ib_va: u64,
        ib_bytes: u64,
        in_deps: &[(Arc<Syncobj>, u64)],
        out_deps: Vec<(Arc<Syncobj>, u64)>,
        now_ns: u64,
        occluded_suspended: bool,
    ) -> Result<u64, Errno> {
        // VCN queues strictly refuse raw QUEUE_SUBMIT.
        if self.family_id == ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC
            || self.family_id == ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC
        {
            return Err(Errno::Eopnotsupp);
        }
        // COPY queues must use validated copy_op submission (`submit_copy`).
        if self.family_id == ATRIUM_GPU_QUEUE_FAMILY_COPY {
            return Err(Errno::Einval);
        }
        // Revoking compositor_lease must immediately block submissions on open CRITICAL queues.
        if self.priority == ATRIUM_GPU_PRIORITY_CRITICAL {
            hw_backend.check_compositor_lease(cred)?;
        }
        let hw_q = match &self.hw {
            QueueHw::Kernel(q) => q,
            QueueHw::User(_) => return Err(Errno::Eopnotsupp),
        };

        self.check_submission_preconditions(now_ns, occluded_suspended, in_deps, &out_deps)?;

        if ib_bytes == 0 || ib_bytes % 4 != 0 || ib_bytes > desc.limits.max_blob {
            return Err(Errno::Einval);
        }
        self.vm.validate_va_range(ib_va, ib_bytes)?;

        let inflight_charge = self.account.try_charge(ResourceKind::Inflight)?;
        let seqno = self.reserve_seqno()?;

        if let Err(e) = hw_backend.queue_submit_ib(hw_q, ib_va, ib_bytes, seqno) {
            return Err(e);
        }

        self.push_pending(PendingSubmission {
            seqno,
            out_deps,
            _pinned_bos: Vec::new(),
            submitted_ns: now_ns,
            _inflight_charge: inflight_charge,
        });
        hw_backend.arm_watchdog();
        Ok(seqno)
    }

    /// Validate and submit checked `AtriumGpuCopyOp` operations on a `COPY` queue.
    pub fn submit_copy(
        &self,
        hw_backend: &B,
        ops: &[AtriumGpuCopyOp],
        in_deps: &[(Arc<Syncobj>, u64)],
        out_deps: Vec<(Arc<Syncobj>, u64)>,
        now_ns: u64,
    ) -> Result<u64, Errno> {
        if self.family_id != ATRIUM_GPU_QUEUE_FAMILY_COPY {
            return Err(Errno::Einval);
        }
        let hw_q = match &self.hw {
            QueueHw::Kernel(q) => q,
            QueueHw::User(_) => return Err(Errno::Eopnotsupp),
        };
        if ops.is_empty() || ops.len() > ATRIUM_GPU_COPY_MAX_OPS {
            return Err(Errno::Einval);
        }

        self.check_submission_preconditions(now_ns, false, in_deps, &out_deps)?;

        let mut total_bytes = 0u64;
        for op in ops {
            if op.size == 0 {
                return Err(Errno::Einval);
            }
            total_bytes = total_bytes
                .checked_add(op.size)
                .ok_or(Errno::Einval)?;
            if total_bytes > ATRIUM_GPU_COPY_MAX_BYTES {
                return Err(Errno::Einval);
            }
            match op.op {
                ATRIUM_GPU_COPY_OP_COPY => {
                    if op.value != 0 {
                        return Err(Errno::Einval);
                    }
                    self.vm.validate_va_range(op.src_va, op.size)?;
                    self.vm.validate_va_range(op.dst_va, op.size)?;
                }
                ATRIUM_GPU_COPY_OP_FILL => {
                    if op.src_va != 0 || op.dst_va % 4 != 0 || op.size % 4 != 0 {
                        return Err(Errno::Einval);
                    }
                    self.vm.validate_va_range(op.dst_va, op.size)?;
                }
                _ => return Err(Errno::Einval),
            }
        }

        let inflight_charge = self.account.try_charge(ResourceKind::Inflight)?;
        let seqno = self.reserve_seqno()?;

        if let Err(e) = hw_backend.queue_submit_copy(hw_q, ops, seqno) {
            return Err(e);
        }

        self.push_pending(PendingSubmission {
            seqno,
            out_deps,
            _pinned_bos: Vec::new(),
            submitted_ns: now_ns,
            _inflight_charge: inflight_charge,
        });
        hw_backend.arm_watchdog();
        Ok(seqno)
    }

    /// Validate and submit a typed kernel-checked `VCN_SUBMIT` ('A', 101) command.
    /// Caller has already performed single-copyin of `params` and resolved BO/syncobj fds
    /// lock-free before entering here.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_vcn(
        &self,
        hw_backend: &B,
        desc: &DeviceDesc,
        req: &AtriumGpuVcnSubmit,
        bitstream_bo: &Arc<Bo<B>>,
        surface_bo: &Arc<Bo<B>>,
        ref_bos: &[Arc<Bo<B>>],
        params: Vec<u8>,
        feedback_bo: Option<&Arc<Bo<B>>>,
        in_fence: Option<(Arc<Syncobj>, u64)>,
        out_fence: Option<(Arc<Syncobj>, u64)>,
        now_ns: u64,
    ) -> Result<u64, Errno> {
        let is_encode = match self.family_id {
            ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC => false,
            ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC => true,
            _ => return Err(Errno::Eopnotsupp),
        };
        let hw_q = match &self.hw {
            QueueHw::Kernel(q) => q,
            QueueHw::User(_) => return Err(Errno::Eopnotsupp),
        };

        if req.flags != 0 || req._pad != 0 {
            return Err(Errno::Einval);
        }
        if ref_bos.len() > ATRIUM_GPU_VCN_MAX_REFS || ref_bos.len() != req.ref_count as usize {
            return Err(Errno::Einval);
        }
        if params.len() > ATRIUM_GPU_VCN_MAX_PARAMS_BYTES
            || params.len() != req.params_size as usize
        {
            return Err(Errno::Einval);
        }

        let codec_info = desc
            .find_vcn_codec(req.codec, is_encode)
            .ok_or(Errno::Eopnotsupp)?;

        if req.width < VCN_MIN_DIM
            || req.width > codec_info.max_width
            || req.height < VCN_MIN_DIM
            || req.height > codec_info.max_height
        {
            return Err(Errno::Einval);
        }

        // Enforce feedback_bo_fd / feedback_offset contract strictly per DEC vs ENC.
        if !is_encode {
            if req.feedback_bo_fd != -1 || req.feedback_offset != 0 || feedback_bo.is_some() {
                return Err(Errno::Einval);
            }
        } else {
            let fb = feedback_bo.ok_or(Errno::Einval)?;
            if req.feedback_bo_fd < 0 || req.feedback_offset % 8 != 0 {
                return Err(Errno::Einval);
            }
            if fb.device_id() != self.device_id {
                return Err(Errno::Exdev);
            }
            if !self.vm.contains_bo(fb.id()) {
                return Err(Errno::Einval);
            }
            fb.check_writable()?;
            let fb_end = (req.feedback_offset as u64)
                .checked_add(16)
                .ok_or(Errno::Einval)?;
            if fb_end > fb.size() {
                return Err(Errno::Einval);
            }
        }

        // Same-device and VM-ownership checks for every referenced BO.
        if bitstream_bo.device_id() != self.device_id || surface_bo.device_id() != self.device_id {
            return Err(Errno::Exdev);
        }
        if !self.vm.contains_bo(bitstream_bo.id()) || !self.vm.contains_bo(surface_bo.id()) {
            return Err(Errno::Einval);
        }
        for rbo in ref_bos {
            if rbo.device_id() != self.device_id {
                return Err(Errno::Exdev);
            }
            if !self.vm.contains_bo(rbo.id()) {
                return Err(Errno::Einval);
            }
        }

        // Write targets must be neither BOQ_SEALED nor BOQ_IMPORTED.
        if is_encode {
            bitstream_bo.check_writable()?;
        } else {
            surface_bo.check_writable()?;
        }

        // Bitstream bounds check.
        if req.bitstream_size == 0 {
            return Err(Errno::Einval);
        }
        let bs_end = (req.bitstream_offset as u64)
            .checked_add(req.bitstream_size as u64)
            .ok_or(Errno::Einval)?;
        if bs_end > bitstream_bo.size() {
            return Err(Errno::Einval);
        }

        // Full NV12 / P010 luma + chroma + pitch bounds check.
        let is_10bit = (req.profile & ATRIUM_GPU_VCN_FLAG_10BIT) != 0;
        if is_10bit && (codec_info.flags & ATRIUM_GPU_VCN_FLAG_10BIT) == 0 {
            return Err(Errno::Eopnotsupp);
        }
        let bytes_per_sample: u64 = if is_10bit { 2 } else { 1 };
        let min_pitch = (req.width as u64)
            .checked_mul(bytes_per_sample)
            .ok_or(Errno::Einval)?;
        if (req.surface_pitch as u64) < min_pitch
            || req.surface_pitch == 0
            || req.surface_pitch % ATRIUM_GPU_VCN_PITCH_ALIGN != 0
        {
            return Err(Errno::Einval);
        }
        let luma_bytes = (req.surface_pitch as u64)
            .checked_mul(req.height as u64)
            .ok_or(Errno::Einval)?;
        let luma_end = (req.surface_luma_offset as u64)
            .checked_add(luma_bytes)
            .ok_or(Errno::Einval)?;
        if luma_end > surface_bo.size() {
            return Err(Errno::Einval);
        }
        let chroma_rows = ((req.height as u64).checked_add(1).ok_or(Errno::Einval)?) / 2;
        let chroma_bytes = (req.surface_pitch as u64)
            .checked_mul(chroma_rows)
            .ok_or(Errno::Einval)?;
        let chroma_end = (req.surface_chroma_offset as u64)
            .checked_add(chroma_bytes)
            .ok_or(Errno::Einval)?;
        if chroma_end > surface_bo.size() {
            return Err(Errno::Einval);
        }

        let in_deps: Vec<(Arc<Syncobj>, u64)> = in_fence.into_iter().collect();
        let out_deps: Vec<(Arc<Syncobj>, u64)> = out_fence.into_iter().collect();
        self.check_submission_preconditions(now_ns, false, &in_deps, &out_deps)?;

        let checked = VcnCheckedCmd {
            is_encode,
            codec: req.codec,
            profile: req.profile,
            width: req.width,
            height: req.height,
            bitstream_bo: bitstream_bo.hw().clone(),
            bitstream_offset: req.bitstream_offset,
            bitstream_size: req.bitstream_size,
            surface_bo: surface_bo.hw().clone(),
            surface_luma_offset: req.surface_luma_offset,
            surface_chroma_offset: req.surface_chroma_offset,
            surface_pitch: req.surface_pitch,
            ref_bos: ref_bos.iter().map(|b| b.hw().clone()).collect(),
            params,
            feedback_bo: feedback_bo.map(|b| b.hw().clone()),
            feedback_offset: req.feedback_offset,
        };

        let inflight_charge = self.account.try_charge(ResourceKind::Inflight)?;
        let seqno = self.reserve_seqno()?;

        if let Err(e) = hw_backend.queue_submit_vcn(hw_q, &checked, seqno) {
            return Err(e);
        }

        let mut pinned_bos = Vec::with_capacity(2 + ref_bos.len() + usize::from(feedback_bo.is_some()));
        pinned_bos.push(Arc::clone(bitstream_bo));
        pinned_bos.push(Arc::clone(surface_bo));
        for rbo in ref_bos {
            pinned_bos.push(Arc::clone(rbo));
        }
        if let Some(fb) = feedback_bo {
            pinned_bos.push(Arc::clone(fb));
        }

        self.push_pending(PendingSubmission {
            seqno,
            out_deps,
            _pinned_bos: pinned_bos,
            submitted_ns: now_ns,
            _inflight_charge: inflight_charge,
        });
        hw_backend.arm_watchdog();
        Ok(seqno)
    }

    /// `QUEUE_RESET` ('A', 80): stop hardware queue, cancel pending out_deps, clear fault state.
    pub fn reset(&self, hw_backend: &B) -> Result<(), Errno> {
        if let QueueHw::Kernel(ref q) = self.hw {
            let _ = hw_backend.queue_stop(q);
        }
        let cancelled = {
            let mut s = self.state.lock();
            s.faulted = false;
            s.fault = FaultRecord::default();
            core::mem::take(&mut s.pending)
        };
        for sub in cancelled {
            for (so, val) in sub.out_deps {
                so.mark_error(ATRIUM_GPU_ERR_CANCELLED, val);
            }
        }
        Ok(())
    }

    /// Device-wide GPU reset upcall: fail all in-flight submissions with
    /// `ATRIUM_GPU_ERR_RESET` without charging the innocent jail's `Account`.
    pub fn on_device_reset(&self) {
        let failed = {
            let mut s = self.state.lock();
            core::mem::take(&mut s.pending)
        };
        for sub in failed {
            for (so, val) in sub.out_deps {
                so.mark_error(ATRIUM_GPU_ERR_RESET, val);
            }
        }
    }

    pub fn query_fault(&self) -> AtriumGpuQueueQueryFault {
        let s = self.state.lock();
        AtriumGpuQueueQueryFault {
            struct_size: core::mem::size_of::<AtriumGpuQueueQueryFault>() as u32,
            out_error: s.fault.error,
            out_seqno: s.fault.seqno,
            out_fault_va: s.fault.fault_va,
            out_fault_flags: s.fault.fault_flags,
            out_engine: self.engine,
        }
    }

    /// ISR / completion upcall: retire all pending submissions with `sub.seqno <= seqno`.
    pub fn on_fence_complete(&self, seqno: u64, now_ns: u64) {
        let mut retired = Vec::new();
        {
            let mut s = self.state.lock();
            while let Some(front) = s.pending.front() {
                if front.seqno <= seqno {
                    if let Some(sub) = s.pending.pop_front() {
                        retired.push(sub);
                    }
                } else {
                    break;
                }
            }
        }
        for sub in retired {
            let dur = now_ns.saturating_sub(sub.submitted_ns);
            self.account.add_busy_ns(dur);
            for (so, val) in sub.out_deps {
                let _ = so.signal(val);
            }
        }
    }

    /// Fault / watchdog-hang upcall: mark queue faulted, propagate error to out-syncobjs,
    /// and record a reset charge against the owning jail's `Account`.
    pub fn on_queue_fault(
        &self,
        seqno: u64,
        err: u32,
        fault_va: u64,
        fault_flags: u32,
        now_ns: u64,
    ) -> bool {
        let failed = {
            let mut s = self.state.lock();
            s.faulted = true;
            s.fault = FaultRecord {
                error: err,
                seqno,
                fault_va,
                fault_flags,
            };
            core::mem::take(&mut s.pending)
        };
        for sub in failed {
            for (so, val) in sub.out_deps {
                so.mark_error(err, val);
            }
        }
        self.account.record_reset(now_ns)
    }

    fn check_submission_preconditions(
        &self,
        now_ns: u64,
        occluded_suspended: bool,
        in_deps: &[(Arc<Syncobj>, u64)],
        out_deps: &[(Arc<Syncobj>, u64)],
    ) -> Result<(), Errno> {
        if self.account.is_banned(now_ns) {
            return Err(Errno::Eperm);
        }
        // Suspended U2 LONG_RUNNING queues must not resume during an active FocusLease.
        if self.long_running && occluded_suspended {
            return Err(Errno::Eagain);
        }
        {
            let s = self.state.lock();
            if s.faulted {
                return Err(Errno::Enotrecoverable);
            }
        }
        for (so, val) in in_deps {
            if so.device_id() != self.device_id {
                return Err(Errno::Exdev);
            }
            let snap = so.snapshot();
            if snap.error != ATRIUM_GPU_ERR_NONE && (snap.error_value == 0 || snap.error_value <= *val) {
                for (out_so, out_val) in out_deps {
                    out_so.mark_error(ATRIUM_GPU_ERR_DEPENDENCY, *out_val);
                }
                return Err(Errno::Eio);
            }
        }
        for (so, _) in out_deps {
            if so.device_id() != self.device_id {
                return Err(Errno::Exdev);
            }
        }
        Ok(())
    }

    fn reserve_seqno(&self) -> Result<u64, Errno> {
        let mut s = self.state.lock();
        let seqno = s.next_seqno;
        s.next_seqno = seqno.checked_add(1).ok_or(Errno::Eio)?;
        Ok(seqno)
    }

    fn push_pending(&self, sub: PendingSubmission<B>) {
        self.state.lock().pending.push_back(sub);
    }
}
