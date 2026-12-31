// Deterministic `MockHwBackend` unit & hostile-input fuzz test suite for `atrium-gpu-fe`.
//
// Proves every Gate V1 invariant from docs/spec/atrium-gpu-abi-v3.md §§2–7, 9.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use atrium_gpu_fe::abi::*;
use atrium_gpu_fe::backend::*;
use atrium_gpu_fe::bo::SealState;
use atrium_gpu_fe::{CallerCred, DeviceDesc, Errno, GpuFrontEnd, GpuHwBackend};

#[derive(Debug, Clone)]
struct MockVm {
    id: u64,
    #[allow(dead_code)]
    blame_jail: i32,
}

#[derive(Debug, Clone)]
struct MockBo {
    id: u64,
    size: u64,
    heap: HeapKind,
}

#[derive(Debug, Clone)]
struct MockQueue {
    id: u64,
    family_id: u32,
}

#[derive(Debug, Clone)]
struct MockUQueue {
    id: u64,
}

#[derive(Debug, Default)]
struct MockLog {
    seal_revoked_bos: Vec<(u64, Vec<u64>)>,
    vm_maps: Vec<(u64, u64, u64, u64, VmProt)>,
    jail_sched_calls: Vec<(i32, u32, u32, bool)>,
    resp_lease_calls: Vec<bool>,
    ib_submits: Vec<(u64, u64, u64, u64)>,
    copy_submits: Vec<(u64, usize, u64)>,
    vcn_submits: Vec<(u64, bool, u32, u64)>,
    telemetry_reads: u32,
    watchdog_arms: u32,
}

struct MockHwBackend {
    desc: DeviceDesc,
    now_ns: AtomicU64,
    next_hw_id: AtomicU64,
    broker_uid: u32,
    compositor_uid: u32,
    compositor_jail: i32,
    reset_gen: AtomicU64,
    fail_seal_revoke: AtomicBool,
    telemetry: Mutex<HwTelemetry>,
    gpu_ts: AtomicU64,
    log: Mutex<MockLog>,
    active_xfer_pause: AtomicU32,
}

impl MockHwBackend {
    fn rdna4_full() -> Self {
        let mut isa_name = [0u8; 24];
        isa_name[..7].copy_from_slice(b"gfx1201");
        Self {
            desc: DeviceDesc {
                vendor: "AMD RDNA4 (Mock)",
                isa: AtriumGpuIsaInfo {
                    family: ATRIUM_GPU_ISA_AMD_RDNA4,
                    revision: 0x1201,
                    name: isa_name,
                },
                address_space: AtriumGpuCapAddressSpace {
                    va_base: 0x0010_0000,
                    va_size: 1 << 36,
                    va_align: 4096,
                },
                heaps: vec![
                    AtriumGpuHeapInfo {
                        kind: ATRIUM_GPU_HEAP_DEVICE,
                        flags: ATRIUM_GPU_HEAP_FLAG_LOST_ON_RESET,
                        size: 32u64 << 30,
                    },
                    AtriumGpuHeapInfo {
                        kind: ATRIUM_GPU_HEAP_SYSTEM,
                        flags: 0,
                        size: 0,
                    },
                ],
                queue_families: vec![
                    AtriumGpuQueueFamilyInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
                        engine: ATRIUM_GPU_ENGINE_COMPUTE,
                        flags: ATRIUM_GPU_QFAM_USER_MODE
                            | ATRIUM_GPU_QFAM_TIMESTAMPS
                            | ATRIUM_GPU_QFAM_PREEMPT_MID,
                        priority_levels: ATRIUM_GPU_PRIORITY_LEVELS,
                    },
                    AtriumGpuQueueFamilyInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                        engine: ATRIUM_GPU_ENGINE_GFX,
                        flags: ATRIUM_GPU_QFAM_USER_MODE | ATRIUM_GPU_QFAM_TIMESTAMPS,
                        priority_levels: ATRIUM_GPU_PRIORITY_LEVELS,
                    },
                    AtriumGpuQueueFamilyInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_COPY,
                        engine: ATRIUM_GPU_ENGINE_COPY,
                        flags: ATRIUM_GPU_QFAM_TIMESTAMPS,
                        priority_levels: ATRIUM_GPU_PRIORITY_LEVELS,
                    },
                    AtriumGpuQueueFamilyInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC,
                        engine: ATRIUM_GPU_ENGINE_VIDEO_DEC,
                        flags: 0,
                        priority_levels: 2,
                    },
                    AtriumGpuQueueFamilyInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC,
                        engine: ATRIUM_GPU_ENGINE_VIDEO_ENC,
                        flags: 0,
                        priority_levels: 2,
                    },
                ],
                bind_features: ATRIUM_GPU_BIND_FEAT_READ_ONLY
                    | ATRIUM_GPU_BIND_FEAT_EXEC
                    | ATRIUM_GPU_BIND_FEAT_UNBIND
                    | ATRIUM_GPU_BIND_FEAT_DCC
                    | ATRIUM_GPU_BIND_FEAT_BO_SEAL
                    | ATRIUM_GPU_BIND_FEAT_EXPORT_MAP,
                submit_features: ATRIUM_GPU_SUBMIT_FEAT_USER_QUEUE
                    | ATRIUM_GPU_SUBMIT_FEAT_GPU_WAIT
                    | ATRIUM_GPU_SUBMIT_FEAT_LONG_RUNNING
                    | ATRIUM_GPU_SUBMIT_FEAT_TIMELINE_ERROR,
                telemetry_features: ATRIUM_GPU_TELEM_FEAT_SMU_THERMAL
                    | ATRIUM_GPU_TELEM_FEAT_SMU_CLOCKS
                    | ATRIUM_GPU_TELEM_FEAT_SMU_POWER
                    | ATRIUM_GPU_TELEM_FEAT_GPU_BUSY,
                limits: AtriumGpuLimits {
                    max_blob: 16 << 20,
                    max_bind_ops: 64,
                    max_deps: 16,
                    quota: default_quota(),
                },
                clock: AtriumGpuClockInfo {
                    timestamp_hz: 100_000_000,
                    timestamp_valid_bits: 64,
                    _pad: 0,
                },
                preemption: vec![
                    AtriumGpuPreemptionInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
                        granularity: ATRIUM_GPU_PREEMPT_WAVE,
                        worst_case_ns: 50_000_000,
                    },
                    AtriumGpuPreemptionInfo {
                        family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                        granularity: ATRIUM_GPU_PREEMPT_DRAW,
                        worst_case_ns: 50_000_000,
                    },
                ],
                security_floor: ATRIUM_GPU_SEC_FLOOR_REQUIRED,
                hw_compute: AtriumGpuCapHwCompute {
                    feature_flags: ATRIUM_GPU_COMPUTE_FP16
                        | ATRIUM_GPU_COMPUTE_BF16
                        | ATRIUM_GPU_COMPUTE_FP8
                        | ATRIUM_GPU_COMPUTE_WMMA
                        | ATRIUM_GPU_COMPUTE_RT_BVH8
                        | ATRIUM_GPU_COMPUTE_WAVE32
                        | ATRIUM_GPU_COMPUTE_WAVE64
                        | ATRIUM_GPU_COMPUTE_SUBGROUP,
                    cu_count: 64,
                    lds_bytes_per_cu: 65536,
                    max_workgroup_size: 1024,
                    max_vgprs_per_thread: 256,
                    preferred_wave_size: 32,
                    _pad: 0,
                },
                vcn_codecs: vec![
                    AtriumGpuVcnCodecInfo {
                        codec: ATRIUM_GPU_VCN_CODEC_H264,
                        flags: 0,
                        max_width: 4096,
                        max_height: 2304,
                    },
                    AtriumGpuVcnCodecInfo {
                        codec: ATRIUM_GPU_VCN_CODEC_HEVC,
                        flags: ATRIUM_GPU_VCN_FLAG_10BIT,
                        max_width: 8192,
                        max_height: 4320,
                    },
                    AtriumGpuVcnCodecInfo {
                        codec: ATRIUM_GPU_VCN_CODEC_AV1,
                        flags: ATRIUM_GPU_VCN_FLAG_10BIT | ATRIUM_GPU_VCN_FLAG_ENCODE,
                        max_width: 8192,
                        max_height: 4320,
                    },
                ],
                features_v1: ATRIUM_GPU_FEAT_GRAPHICS
                    | ATRIUM_GPU_FEAT_COMPUTE
                    | ATRIUM_GPU_FEAT_USER_QUEUES
                    | ATRIUM_GPU_FEAT_SYNCOBJ
                    | ATRIUM_GPU_FEAT_VM_BIND
                    | ATRIUM_GPU_FEAT_RESET_CHARGED
                    | ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL
                    | ATRIUM_GPU_FEAT_CACHE_ISOLATED,
                cwsr_save_bytes: 256 * 1024,
            },
            now_ns: AtomicU64::new(10_000_000_000),
            next_hw_id: AtomicU64::new(1),
            broker_uid: 700,
            compositor_uid: 701,
            compositor_jail: 2,
            reset_gen: AtomicU64::new(0),
            fail_seal_revoke: AtomicBool::new(false),
            telemetry: Mutex::new(HwTelemetry {
                sample_ns: 0,
                device_busy_ns: 0,
                thermal_tier: ATRIUM_GPU_THERMAL_WARM,
                throttle_mask: ATRIUM_GPU_THROTTLE_POWER,
                gfx_mhz: 2450,
                mem_mhz: 1200,
                power_mw: 185_000,
                temp_edge_mc: 74_500,
            }),
            gpu_ts: AtomicU64::new(1_000_000),
            log: Mutex::new(MockLog::default()),
            active_xfer_pause: AtomicU32::new(0),
        }
    }

    fn rdna2_non_preemptible() -> Self {
        let mut hw = Self::rdna4_full();
        hw.desc.vendor = "AMD RDNA2 (Mock)";
        hw.desc.isa.family = ATRIUM_GPU_ISA_AMD_RDNA2;
        hw.desc.isa.revision = 0x1036;
        hw.desc.heaps = vec![AtriumGpuHeapInfo {
            kind: ATRIUM_GPU_HEAP_SYSTEM,
            flags: 0,
            size: 0,
        }];
        hw.desc.bind_features &= !ATRIUM_GPU_BIND_FEAT_DCC;
        hw.desc.submit_features &=
            !(ATRIUM_GPU_SUBMIT_FEAT_USER_QUEUE | ATRIUM_GPU_SUBMIT_FEAT_LONG_RUNNING);
        hw.desc.preemption = vec![AtriumGpuPreemptionInfo {
            family_id: ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
            granularity: ATRIUM_GPU_PREEMPT_NONE,
            worst_case_ns: 0,
        }];
        for qf in &mut hw.desc.queue_families {
            qf.flags &= !(ATRIUM_GPU_QFAM_USER_MODE | ATRIUM_GPU_QFAM_PREEMPT_MID);
        }
        hw
    }

    fn advance_ns(&self, delta: u64) -> u64 {
        self.now_ns.fetch_add(delta, Ordering::SeqCst) + delta
    }
}

impl GpuHwBackend for MockHwBackend {
    type HwVm = MockVm;
    type HwBo = MockBo;
    type HwQueue = MockQueue;
    type HwUQueue = MockUQueue;

    fn describe(&self) -> DeviceDesc {
        self.desc.clone()
    }

    fn monotonic_ns(&self) -> u64 {
        self.now_ns.load(Ordering::SeqCst)
    }

    fn check_broker_lease(&self, cred: &CallerCred) -> Result<(), Errno> {
        if cred.uid == self.broker_uid && cred.ruid == self.broker_uid && cred.jail_id == 0 {
            Ok(())
        } else {
            Err(Errno::Eperm)
        }
    }

    fn check_compositor_lease(&self, cred: &CallerCred) -> Result<(), Errno> {
        if cred.uid == self.compositor_uid && cred.ruid == self.compositor_uid {
            Ok(())
        } else {
            Err(Errno::Eperm)
        }
    }

    fn verify_compositor_jail(&self, jail_id: i32, owner_uid: u32) -> Result<(), Errno> {
        if jail_id == self.compositor_jail && owner_uid == self.compositor_uid {
            Ok(())
        } else {
            Err(Errno::Eperm)
        }
    }

    fn is_compositor_jail(&self, jail_id: i32) -> bool {
        jail_id == self.compositor_jail
    }

    fn vm_create(&self, account_blame: i32) -> Result<Self::HwVm, Errno> {
        Ok(MockVm {
            id: self.next_hw_id.fetch_add(1, Ordering::Relaxed),
            blame_jail: account_blame,
        })
    }

    fn vm_map(
        &self,
        vm: &Self::HwVm,
        bo: &Self::HwBo,
        _bo_offset: u64,
        va: u64,
        len: u64,
        prot: VmProt,
    ) -> Result<(), Errno> {
        self.log
            .lock()
            .unwrap()
            .vm_maps
            .push((vm.id, bo.id, va, len, prot));
        Ok(())
    }

    fn vm_unmap(&self, _vm: &Self::HwVm, _va: u64, _len: u64) -> Result<(), Errno> {
        Ok(())
    }

    fn bo_alloc(&self, size: u64, heap: HeapKind, _flags: BoFlags) -> Result<Self::HwBo, Errno> {
        Ok(MockBo {
            id: self.next_hw_id.fetch_add(1, Ordering::Relaxed),
            size,
            heap,
        })
    }

    fn bo_xfer(
        &self,
        bo: &Self::HwBo,
        off: u64,
        _user_ptr: u64,
        len: u64,
        _write: bool,
    ) -> Result<(), Errno> {
        let _ = self.active_xfer_pause.load(Ordering::Relaxed);
        if off.checked_add(len).map_or(true, |end| end > bo.size) {
            return Err(Errno::Einval);
        }
        Ok(())
    }

    fn bo_seal_revoke_writes(
        &self,
        bo: &Self::HwBo,
        bound_vms: &[&Self::HwVm],
    ) -> Result<(), Errno> {
        if self.fail_seal_revoke.load(Ordering::SeqCst) {
            return Err(Errno::Eio);
        }
        let vm_ids: Vec<u64> = bound_vms.iter().map(|v| v.id).collect();
        self.log
            .lock()
            .unwrap()
            .seal_revoked_bos
            .push((bo.id, vm_ids));
        Ok(())
    }

    fn queue_create(&self, _vm: &Self::HwVm, spec: &QueueSpec) -> Result<Self::HwQueue, Errno> {
        Ok(MockQueue {
            id: self.next_hw_id.fetch_add(1, Ordering::Relaxed),
            family_id: spec.family_id,
        })
    }

    fn queue_submit_ib(
        &self,
        q: &Self::HwQueue,
        ib_va: u64,
        ib_bytes: u64,
        seqno: u64,
    ) -> Result<(), Errno> {
        self.log
            .lock()
            .unwrap()
            .ib_submits
            .push((q.id, ib_va, ib_bytes, seqno));
        Ok(())
    }

    fn queue_stop(&self, _q: &Self::HwQueue) -> QueueStopOutcome {
        QueueStopOutcome::Stopped
    }

    fn apply_jail_sched(
        &self,
        jail_id: i32,
        prio: u32,
        weight: u32,
        suspend_occluded: bool,
    ) -> Result<(), Errno> {
        self.log
            .lock()
            .unwrap()
            .jail_sched_calls
            .push((jail_id, prio, weight, suspend_occluded));
        Ok(())
    }

    fn set_resp_lease(&self, active: bool) -> Result<(), Errno> {
        self.log.lock().unwrap().resp_lease_calls.push(active);
        Ok(())
    }

    fn gpu_reset(&self) -> Result<u64, Errno> {
        Ok(self.reset_gen.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn arm_watchdog(&self) {
        self.log.lock().unwrap().watchdog_arms += 1;
    }

    fn bo_mmap_info(&self, bo: &Self::HwBo) -> Result<BoMmapInfo, Errno> {
        Ok(BoMmapInfo {
            offset: bo.id * 0x1000_0000,
            size: bo.size,
        })
    }

    fn bo_export_map_object(&self, bo: &Self::HwBo) -> Result<VmObjHandle, Errno> {
        Ok(VmObjHandle(bo.id))
    }

    fn bo_migrate_to_system(&self, bo: &Self::HwBo) -> Result<u64, Errno> {
        if bo.heap == HeapKind::Device {
            Ok(bo.size)
        } else {
            Ok(0)
        }
    }

    fn uqueue_create(&self, _vm: &Self::HwVm, _spec: &QueueSpec) -> Result<Self::HwUQueue, Errno> {
        Ok(MockUQueue {
            id: self.next_hw_id.fetch_add(1, Ordering::Relaxed),
        })
    }

    fn uqueue_map(&self, uq: &Self::HwUQueue) -> Result<UQueueMapLayout, Errno> {
        Ok(UQueueMapLayout {
            ring_offset: uq.id * 0x10000,
            ring_size: 4096,
            doorbell_offset: uq.id * 0x10000 + 4096,
            doorbell_size: 4096,
            wptr_offset: 0,
            fence_gpu_va: 0x0020_0000,
        })
    }

    fn queue_submit_copy(
        &self,
        q: &Self::HwQueue,
        ops: &[AtriumGpuCopyOp],
        seqno: u64,
    ) -> Result<(), Errno> {
        assert_eq!(q.family_id, ATRIUM_GPU_QUEUE_FAMILY_COPY);
        self.log
            .lock()
            .unwrap()
            .copy_submits
            .push((q.id, ops.len(), seqno));
        Ok(())
    }

    fn queue_submit_vcn(
        &self,
        q: &Self::HwQueue,
        cmd: &VcnCheckedCmd<Self::HwBo>,
        seqno: u64,
    ) -> Result<(), Errno> {
        self.log
            .lock()
            .unwrap()
            .vcn_submits
            .push((q.id, cmd.is_encode, cmd.codec, seqno));
        Ok(())
    }

    fn read_telemetry(&self) -> Result<HwTelemetry, Errno> {
        self.log.lock().unwrap().telemetry_reads += 1;
        Ok(*self.telemetry.lock().unwrap())
    }

    fn calibrate_clock(&self) -> Result<ClockSample, Errno> {
        let ts = self.gpu_ts.fetch_add(500, Ordering::SeqCst);
        Ok(ClockSample {
            gpu_timestamp: ts,
            cpu_ns: self.monotonic_ns(),
            max_deviation_ns: 250,
        })
    }
}

fn default_quota() -> AtriumGpuQuota {
    AtriumGpuQuota {
        vram_bytes: 64 << 20,
        system_bytes: 64 << 20,
        va_bytes: 256 << 20,
        max_vms: 4,
        max_queues: 8,
        max_syncobjs: 16,
        max_inflight: 16,
    }
}

fn broker_cred() -> CallerCred {
    CallerCred {
        jail_id: 0,
        uid: 700,
        ruid: 700,
        is_root: false,
    }
}

fn compositor_cred() -> CallerCred {
    CallerCred {
        jail_id: 2,
        uid: 701,
        ruid: 701,
        is_root: false,
    }
}

fn app_cred(jail_id: i32, uid: u32) -> CallerCred {
    CallerCred {
        jail_id,
        uid,
        ruid: uid,
        is_root: false,
    }
}

fn open_app(
    fe: &GpuFrontEnd<MockHwBackend>,
    jail_id: i32,
    uid: u32,
    flags: u32,
    quota: AtriumGpuQuota,
) -> atrium_gpu_fe::ClientHandle {
    let req = AtriumGpuClientOpen {
        struct_size: std::mem::size_of::<AtriumGpuClientOpen>() as u32,
        flags: flags | ATRIUM_GPU_CLIENT_OWNER_UID,
        jail_id,
        sched_weight: 100,
        quota,
        out_device_fd: -1,
        owner_uid: uid,
    };
    fe.ctl_client_open(&broker_cred(), &req).unwrap()
}

// ==========================================================================
// 1. QUERY_CAPS ('A', 15) & QUERY_CAPS_V3 ('A', 100) TLV alignment & schema
// ==========================================================================
#[test]
fn query_caps_v3_alignment_and_no_cap11() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());

    // Size probe (out_caps_size == 0)
    let mut probe = AtriumGpuCapsQueryV3 {
        struct_size: std::mem::size_of::<AtriumGpuCapsQueryV3>() as u32,
        flags: 0,
        out_caps_ptr: 0,
        out_caps_size: 0,
    };
    let empty = fe.query_caps_v3(&mut probe).unwrap();
    assert!(empty.is_empty());
    assert!(probe.out_caps_size > 0);
    assert_eq!(probe.out_caps_size % 8, 0);

    // Full fetch
    let mut req = AtriumGpuCapsQueryV3 {
        struct_size: std::mem::size_of::<AtriumGpuCapsQueryV3>() as u32,
        flags: 0,
        out_caps_ptr: 0x1000,
        out_caps_size: probe.out_caps_size,
    };
    let v3_bytes = fe.query_caps_v3(&mut req).unwrap();
    assert_eq!(v3_bytes.len() as u64, probe.out_caps_size);

    // Legacy 'A', 15 must return byte-for-byte identical TLV stream
    let (legacy_needed, legacy_bytes) = fe.query_caps_legacy(probe.out_caps_size).unwrap();
    assert_eq!(legacy_needed, probe.out_caps_size);
    assert_eq!(v3_bytes, legacy_bytes);

    // Walk every TLV record, verify 8-byte alignment, cap_size % 8 == 0 (H1 legacy 4-byte lockstep),
    // presence of v3 cap_ids, and NO cap_id=11
    let mut off = 0usize;
    let mut seen = Vec::new();
    let mut sec_floor = 0u64;
    let mut abi_ver = (0u32, 0u32);
    let mut limits_len = 0u32;
    let mut hw_compute_len = 0u32;
    while off < v3_bytes.len() {
        assert_eq!(off % 8, 0, "TLV record not 8-byte aligned at {off}");
        let cap_id = u32::from_le_bytes(v3_bytes[off..off + 4].try_into().unwrap());
        let cap_size = u32::from_le_bytes(v3_bytes[off + 4..off + 8].try_into().unwrap());
        assert_eq!(
            cap_size % 8,
            0,
            "cap_id {cap_id} cap_size {cap_size} must be 8-byte multiple for legacy 'A',15 compat"
        );
        assert_ne!(cap_id, 11, "retired CAP_VULKAN_EXTENSIONS must never be emitted");
        seen.push(cap_id);
        let payload = &v3_bytes[off + 8..off + 8 + cap_size as usize];
        match cap_id {
            ATRIUM_GPU_CAP_ABI_VERSION => {
                assert_eq!(cap_size, 8);
                abi_ver = (
                    u32::from_le_bytes(payload[0..4].try_into().unwrap()),
                    u32::from_le_bytes(payload[4..8].try_into().unwrap()),
                );
            }
            ATRIUM_GPU_CAP_SECURITY_FLOOR => {
                assert_eq!(cap_size, 8);
                sec_floor = u64::from_le_bytes(payload.try_into().unwrap());
            }
            ATRIUM_GPU_CAP_LIMITS => limits_len = cap_size,
            ATRIUM_GPU_CAP_HW_COMPUTE => hw_compute_len = cap_size,
            _ => {}
        }
        // Legacy 4-byte-stride advance must equal v3 8-byte-stride advance!
        let legacy_step = 8 + (((cap_size as usize) + 3) & !3);
        let v3_step = 8 + (((cap_size as usize) + 7) & !7);
        assert_eq!(legacy_step, v3_step);
        off += v3_step;
    }
    assert_eq!(abi_ver, (3, 0));
    assert_eq!(sec_floor, ATRIUM_GPU_SEC_FLOOR_REQUIRED);
    assert_eq!(limits_len, 56);
    assert_eq!(hw_compute_len, 32);
    for req_id in [
        ATRIUM_GPU_CAP_ABI_VERSION,
        ATRIUM_GPU_CAP_VENDOR,
        ATRIUM_GPU_CAP_HEAPS,
        ATRIUM_GPU_CAP_QUEUE_FAMILIES,
        ATRIUM_GPU_CAP_ADDRESS_SPACE,
        ATRIUM_GPU_CAP_BIND_FEATURES,
        ATRIUM_GPU_CAP_SUBMIT_FEATURES,
        ATRIUM_GPU_CAP_TELEMETRY,
        ATRIUM_GPU_CAP_LOST_GENERATION,
        ATRIUM_GPU_CAP_LIMITS,
        ATRIUM_GPU_CAP_CLOCK,
        ATRIUM_GPU_CAP_PREEMPTION,
        ATRIUM_GPU_CAP_ISA,
        ATRIUM_GPU_CAP_SECURITY_FLOOR,
        ATRIUM_GPU_CAP_HW_COMPUTE,
        ATRIUM_GPU_CAP_VCN_CODECS,
        ATRIUM_GPU_CAP_FEATURES_V1,
    ] {
        assert!(seen.contains(&req_id), "missing required cap_id {req_id}");
    }
}

// ==========================================================================
// 2. 3-state BO_SEAL, BO_EXPORT_MAP exclusion, W^X, GPU PTE downgrade
// ==========================================================================
#[test]
fn bo_seal_three_state_and_export_map_and_wx() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 10, 1000, 0, default_quota());
    let vm = fe.vm_create(&app).unwrap();

    let bo = fe
        .bo_alloc(
            &app,
            &AtriumGpuBoAlloc {
                size: 64 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM | ATRIUM_GPU_BO_CPU_ACCESS | ATRIUM_GPU_BO_EXPORTABLE,
            },
        )
        .unwrap();

    // W^X: EXEC without READ_ONLY must fail EINVAL.
    let mut bad_wx = AtriumGpuVmBind2 {
        va: 0,
        vm_fd: 0,
        bo_fd: 0,
        flags: ATRIUM_GPU_BIND_EXEC,
        pad: 0,
    };
    assert_eq!(fe.vm_bind2(&vm, &bo, &mut bad_wx), Err(Errno::Einval));

    // RW bind succeeds while Mutable.
    let mut bind_rw = AtriumGpuVmBind2 {
        va: 0,
        vm_fd: 0,
        bo_fd: 0,
        flags: 0,
        pad: 0,
    };
    fe.vm_bind2(&vm, &bo, &mut bind_rw).unwrap();
    assert!(vm.binding_prot(bo.id()).unwrap().write);

    // Open BO_EXPORT_MAP handle -> BO_SEAL must fail EBUSY until map_fd closes!
    let map_handle = fe
        .bo_export_map(
            &bo,
            &AtriumGpuBoExportMap {
                struct_size: std::mem::size_of::<AtriumGpuBoExportMap>() as u32,
                flags: 0,
                out_map_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    assert_eq!(bo.active_map_fds(), 1);
    let seal_req = AtriumGpuBoSeal {
        struct_size: std::mem::size_of::<AtriumGpuBoSeal>() as u32,
        flags: 0,
        wait_syncobj_fd: -1,
        _pad: 0,
        wait_value: 0,
    };
    assert_eq!(fe.bo_seal(&bo, &seal_req, None), Err(Errno::Ebusy));
    assert_eq!(bo.seal_state(), SealState::Mutable);
    drop(map_handle);
    assert_eq!(bo.active_map_fds(), 0);

    // Unsignalled wait_syncobj -> Sealing reverts cleanly to Mutable!
    let so = fe.syncobj_create(&app).unwrap();
    let seal_wait = AtriumGpuBoSeal {
        struct_size: std::mem::size_of::<AtriumGpuBoSeal>() as u32,
        flags: 0,
        wait_syncobj_fd: 5,
        _pad: 0,
        wait_value: 42,
    };
    assert_eq!(fe.bo_seal(&bo, &seal_wait, Some(&so)), Err(Errno::Etimedout));
    assert_eq!(bo.seal_state(), SealState::Mutable);

    // Errored wait_syncobj -> fails EIO and reverts to Mutable (never seals corrupt bytes).
    so.mark_error(ATRIUM_GPU_ERR_FAULT, 10);
    assert_eq!(fe.bo_seal(&bo, &seal_wait, Some(&so)), Err(Errno::Eio));
    assert_eq!(bo.seal_state(), SealState::Mutable);

    // Simulate concurrent BO_WRITE blocking BO_SEAL with EBUSY while active.
    let write_guard = bo.begin_write().unwrap();
    assert_eq!(fe.bo_seal(&bo, &seal_req, None), Err(Errno::Ebusy));
    drop(write_guard);

    // Simulate concurrent BO_WRITE while in Sealing state -> EBUSY.
    assert!(matches!(
        bo.seal_begin().unwrap(),
        atrium_gpu_fe::bo::SealBegin::EnteredSealing
    ));
    assert_eq!(
        fe.bo_xfer(
            &bo,
            &AtriumGpuBoXfer {
                offset: 0,
                len: 16,
                user_ptr: 0x1000,
                bo_fd: 0,
                pad: 0,
            },
            true
        ),
        Err(Errno::Ebusy)
    );
    assert_eq!(
        fe.bo_export_map(
            &bo,
            &AtriumGpuBoExportMap {
                struct_size: std::mem::size_of::<AtriumGpuBoExportMap>() as u32,
                flags: 0,
                out_map_fd: -1,
                _pad: 0,
            },
        )
        .err(),
        Some(Errno::Ebusy)
    );
    bo.seal_abort();

    // Now seal with a signalled syncobj!
    let ok_so = fe.syncobj_create(&app).unwrap();
    ok_so.signal(7).unwrap();
    let seal_ok = AtriumGpuBoSeal {
        struct_size: std::mem::size_of::<AtriumGpuBoSeal>() as u32,
        flags: 0,
        wait_syncobj_fd: 6,
        _pad: 0,
        wait_value: 7,
    };
    fe.bo_seal(&bo, &seal_ok, Some(&ok_so)).unwrap();
    assert_eq!(bo.seal_state(), SealState::Sealed);

    // Verify GPU PTE downgrade occurred in bound VM AND hw.bo_seal_revoke_writes saw the VM!
    assert!(!vm.binding_prot(bo.id()).unwrap().write);
    {
        let log = fe.hw().log.lock().unwrap();
        assert_eq!(log.seal_revoked_bos.len(), 1);
        assert_eq!(log.seal_revoked_bos[0].1, vec![vm.hw().id]);
    }

    // BO_QUERY reports ATRIUM_GPU_BOQ_SEALED
    let mut bq = AtriumGpuBoQuery {
        struct_size: std::mem::size_of::<AtriumGpuBoQuery>() as u32,
        ..Default::default()
    };
    fe.bo_query(&bo, &mut bq).unwrap();
    assert_ne!(bq.out_flags & ATRIUM_GPU_BOQ_SEALED, 0);

    // Post-seal BO_WRITE and BO_EXPORT_MAP both fail EACCES
    assert_eq!(
        fe.bo_xfer(
            &bo,
            &AtriumGpuBoXfer {
                offset: 0,
                len: 16,
                user_ptr: 0x1000,
                bo_fd: 0,
                pad: 0,
            },
            true
        ),
        Err(Errno::Eacces)
    );
    assert_eq!(
        fe.bo_export_map(
            &bo,
            &AtriumGpuBoExportMap {
                struct_size: std::mem::size_of::<AtriumGpuBoExportMap>() as u32,
                flags: 0,
                out_map_fd: -1,
                _pad: 0,
            },
        )
        .err(),
        Some(Errno::Eacces)
    );
    // Idempotent second seal succeeds
    fe.bo_seal(&bo, &seal_req, None).unwrap();

    // Share + import to another jail: imported BO cannot be sealed (EPERM) or bound RW (EACCES)
    let share = fe
        .bo_export_share(
            &bo,
            &AtriumGpuBoExportShare {
                struct_size: std::mem::size_of::<AtriumGpuBoExportShare>() as u32,
                flags: 0,
                out_share_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    let app2 = open_app(&fe, 11, 1001, 0, default_quota());
    let vm2 = fe.vm_create(&app2).unwrap();
    let imported = fe
        .bo_import_share(
            &app2,
            &AtriumGpuBoImportShare {
                struct_size: std::mem::size_of::<AtriumGpuBoImportShare>() as u32,
                flags: 0,
                share_fd: 9,
                out_bo_fd: -1,
            },
            &share,
        )
        .unwrap();
    assert_eq!(fe.bo_seal(&imported, &seal_req, None), Err(Errno::Eperm));
    let mut imp_rw = AtriumGpuVmBind2 {
        va: 0,
        vm_fd: 0,
        bo_fd: 0,
        flags: 0,
        pad: 0,
    };
    assert_eq!(fe.vm_bind2(&vm2, &imported, &mut imp_rw), Err(Errno::Eacces));
    // Read-only bind of imported sealed BO succeeds
    let mut imp_ro = AtriumGpuVmBind2 {
        va: 0,
        vm_fd: 0,
        bo_fd: 0,
        flags: ATRIUM_GPU_BIND_READ_ONLY,
        pad: 0,
    };
    fe.vm_bind2(&vm2, &imported, &mut imp_ro).unwrap();
}

// ==========================================================================
// 3. Per-jail quotas (EDQUOT), 3-reset/60 s ban, ENUM_USAGE, broker_lease
// ==========================================================================
#[test]
fn quota_enforcement_ban_ladder_and_leases() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());

    // Non-broker cannot open clients or call control ioctls
    assert_eq!(
        fe.ctl_client_open(
            &app_cred(10, 1000),
            &AtriumGpuClientOpen {
                struct_size: std::mem::size_of::<AtriumGpuClientOpen>() as u32,
                flags: 0,
                jail_id: 10,
                sched_weight: 100,
                quota: default_quota(),
                out_device_fd: -1,
                owner_uid: 1000,
            }
        )
        .err(),
        Some(Errno::Eperm)
    );

    let tight_quota = AtriumGpuQuota {
        vram_bytes: 128 * 1024,
        system_bytes: 128 * 1024,
        va_bytes: 1024 * 1024,
        max_vms: 2,
        max_queues: 4,
        max_syncobjs: 4,
        max_inflight: 4,
    };
    let app_a = open_app(&fe, 20, 2000, 0, tight_quota);
    // Second fd for same jail shares the same Account!
    let app_b = open_app(&fe, 20, 2000, 0, tight_quota);

    let bo1 = fe
        .bo_alloc(
            &app_a,
            &AtriumGpuBoAlloc {
                size: 96 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .unwrap();
    // Allocating 64 KiB on app_b exceeds shared 128 KiB VRAM quota -> EDQUOT!
    assert_eq!(
        fe.bo_alloc(
            &app_b,
            &AtriumGpuBoAlloc {
                size: 64 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .err(),
        Some(Errno::Edquot)
    );
    // Dropping bo1 refunds quota cleanly
    fe.bo_release(bo1.id());
    drop(bo1);
    let _bo2 = fe
        .bo_alloc(
            &app_b,
            &AtriumGpuBoAlloc {
                size: 64 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .unwrap();

    // 3 resets within 60 s -> 60 s ban
    let vm = fe.vm_create(&app_a).unwrap();
    let q = fe
        .queue_create(
            &app_cred(20, 2000),
            &app_a,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: 0,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();

    for i in 1..=3u64 {
        let banned = fe.on_queue_fault(q.id(), i, ATRIUM_GPU_ERR_HANG, 0, 0);
        assert_eq!(banned, i == 3);
        fe.queue_reset(
            &q,
            &AtriumGpuQueueReset {
                struct_size: std::mem::size_of::<AtriumGpuQueueReset>() as u32,
                flags: 0,
            },
        )
        .unwrap();
        fe.hw().advance_ns(5_000_000_000); // 5 s between faults
    }

    // Now banned -> submission refused EPERM
    let mut sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        flags: 0,
        blob_va: 0x0010_0000,
        blob_size: 64,
        ..Default::default()
    };
    assert_eq!(
        fe.queue_submit_ib(&app_cred(20, 2000), &q, &mut sub, &[], vec![]),
        Err(Errno::Eperm)
    );

    // ENUM_USAGE reports non-zero ban_until_monotonic_ns
    let mut eu = AtriumGpuEnumUsage {
        struct_size: std::mem::size_of::<AtriumGpuEnumUsage>() as u32,
        flags: 0,
        entries_ptr: 0x2000,
        capacity: 16,
        out_count: 0,
    };
    let entries = fe.ctl_enum_usage(&broker_cred(), &mut eu).unwrap();
    assert_eq!(eu.out_count, 1);
    assert_eq!(entries[0].jail_id, 20);
    assert!(entries[0].ban_until_monotonic_ns > fe.hw().monotonic_ns());

    // Advance past 60 s ban -> submission succeeds again
    fe.hw().advance_ns(65_000_000_000);
    fe.queue_submit_ib(&app_cred(20, 2000), &q, &mut sub, &[], vec![])
        .unwrap();
    assert_eq!(sub.out_seqno, 1);
}

// ==========================================================================
// 4. LONG_RUNNING CWSR gating, per-jail cap 2, SCHED_JAIL & RESP_LEASE expiry
// ==========================================================================
#[test]
fn cwsr_long_running_and_sched_jail_and_resp_lease() {
    // RDNA2 (PREEMPT_NONE) MUST refuse LONG_RUNNING with EOPNOTSUPP
    let fe_rdna2 = GpuFrontEnd::new(2, MockHwBackend::rdna2_non_preemptible());
    let app2 = open_app(&fe_rdna2, 30, 3000, 0, default_quota());
    let vm2 = fe_rdna2.vm_create(&app2).unwrap();
    assert_eq!(
        fe_rdna2
            .queue_create(
                &app_cred(30, 3000),
                &app2,
                &vm2,
                &AtriumGpuQueueCreate {
                    struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                    family_id: ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
                    priority: ATRIUM_GPU_PRIORITY_LOW,
                    flags: ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING,
                    out_queue_fd: -1,
                    _pad: 0,
                },
            )
            .err(),
        Some(Errno::Eopnotsupp)
    );

    // RDNA4 (PREEMPT_WAVE): allows up to 2 LONG_RUNNING COMPUTE queues per jail
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 40, 4000, 0, default_quota());
    let vm = fe.vm_create(&app).unwrap();

    // LONG_RUNNING on GFX fails EINVAL
    assert_eq!(
        fe.queue_create(
            &app_cred(40, 4000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .err(),
        Some(Errno::Einval)
    );

    let lr_req = AtriumGpuQueueCreate {
        struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
        family_id: ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
        priority: ATRIUM_GPU_PRIORITY_LOW,
        flags: ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING,
        out_queue_fd: -1,
        _pad: 0,
    };
    let q1 = fe.queue_create(&app_cred(40, 4000), &app, &vm, &lr_req).unwrap();
    let _q2 = fe.queue_create(&app_cred(40, 4000), &app, &vm, &lr_req).unwrap();
    // 3rd LONG_RUNNING queue hits per-jail cap of 2 -> EDQUOT
    assert_eq!(
        fe.queue_create(&app_cred(40, 4000), &app, &vm, &lr_req).err(),
        Some(Errno::Edquot)
    );

    // HIGH and CRITICAL priority refused for non-compositor (H2)
    assert_eq!(
        fe.queue_create(
            &app_cred(40, 4000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_HIGH,
                flags: ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .err(),
        Some(Errno::Eperm)
    );
    assert_eq!(
        fe.queue_create(
            &app_cred(40, 4000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_CRITICAL,
                flags: ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .err(),
        Some(Errno::Eperm)
    );

    // Compositor with compositor_lease succeeds with CRITICAL, and submit_ib re-checks lease (H2)
    let comp = open_app(
        &fe,
        2,
        701,
        ATRIUM_GPU_CLIENT_COMPOSITOR | ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES,
        default_quota(),
    );
    let comp_vm = fe.vm_create(&comp).unwrap();
    let comp_q = fe
        .queue_create(
            &compositor_cred(),
            &comp,
            &comp_vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_CRITICAL,
                flags: ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    let mut comp_sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        blob_va: 0x0010_0000,
        blob_size: 64,
        ..Default::default()
    };
    assert_eq!(
        fe.queue_submit_ib(&app_cred(40, 4000), &comp_q, &mut comp_sub, &[], vec![]),
        Err(Errno::Eperm)
    );
    fe.queue_submit_ib(&compositor_cred(), &comp_q, &mut comp_sub, &[], vec![])
        .unwrap();

    let ctl_owner = fe.open_control();

    // SCHED_JAIL refuses targeting compositor jail (H5)
    assert_eq!(
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_owner,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED,
                jail_id: 2,
                priority: ATRIUM_GPU_PRIORITY_LOW,
                weight: 10,
                ttl_ms: 6000,
            }
        ),
        Err(Errno::Eperm)
    );

    // SCHED_JAIL rejects CRITICAL priority and out-of-range TTL
    assert_eq!(
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_owner,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: 0,
                jail_id: 40,
                priority: ATRIUM_GPU_PRIORITY_CRITICAL,
                weight: 100,
                ttl_ms: 5000,
            }
        ),
        Err(Errno::Einval)
    );
    assert_eq!(
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_owner,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: 0,
                jail_id: 40,
                priority: ATRIUM_GPU_PRIORITY_LOW,
                weight: 50,
                ttl_ms: 4999,
            }
        ),
        Err(Errno::Einval)
    );

    // Apply SCHED_JAIL_SUSPEND_OCCLUDED (6 s TTL) -> U2 LONG_RUNNING submission refused EAGAIN
    fe.ctl_sched_jail(
        &broker_cred(),
        ctl_owner,
        &AtriumGpuSchedJail {
            struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
            flags: ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED,
            jail_id: 40,
            priority: ATRIUM_GPU_PRIORITY_LOW,
            weight: 10,
            ttl_ms: 6000,
        },
    )
    .unwrap();
    let mut sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        blob_va: 0x0010_0000,
        blob_size: 64,
        ..Default::default()
    };
    assert_eq!(
        fe.queue_submit_ib(&app_cred(40, 4000), &q1, &mut sub, &[], vec![]),
        Err(Errno::Eagain)
    );

    // Also acquire RESP_LEASE (8 s TTL), advance 3 s with no activity -> RESP_LEASE auto-reverts at 2 s!
    fe.ctl_resp_lease(
        &compositor_cred(),
        ctl_owner,
        &AtriumGpuRespLease {
            struct_size: std::mem::size_of::<AtriumGpuRespLease>() as u32,
            flags: 0,
            ttl_ms: 8000,
            _pad: 0,
        },
    )
    .unwrap();
    assert!(fe.is_resp_lease_active());
    fe.hw().advance_ns(3_000_000_000);
    assert!(fe.on_watchdog_tick()); // SCHED_JAIL still active (3s < 6s), RESP_LEASE reverted!
    assert!(!fe.is_resp_lease_active());
    assert!(fe.is_jail_occluded_suspended(40));

    // Advance another 4 s (total 7 s > 6 s TTL) -> SCHED_JAIL expires and U2 LONG_RUNNING resumes!
    fe.hw().advance_ns(4_000_000_000);
    assert!(!fe.on_watchdog_tick()); // no active leases left
    assert!(!fe.is_jail_occluded_suspended(40));
    fe.queue_submit_ib(&app_cred(40, 4000), &q1, &mut sub, &[], vec![])
        .unwrap();
}

// ==========================================================================
// 5. SDMA COPY queue validation
// ==========================================================================
#[test]
fn copy_queue_validation() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 50, 5000, 0, default_quota());
    let vm = fe.vm_create(&app).unwrap();
    let q = fe
        .queue_create(
            &app_cred(50, 5000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_COPY,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: 0,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();

    let mut sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        blob_va: 0x0010_0000,
        blob_size: 64,
        ..Default::default()
    };
    // Raw IB submit on COPY queue refused
    assert_eq!(
        fe.queue_submit_ib(&app_cred(50, 5000), &q, &mut sub, &[], vec![]),
        Err(Errno::Einval)
    );

    // Valid COPY + 4-byte aligned FILL
    let ops = [
        AtriumGpuCopyOp {
            op: ATRIUM_GPU_COPY_OP_COPY,
            value: 0,
            src_va: 0x0010_0000,
            dst_va: 0x0020_0000,
            size: 4096,
        },
        AtriumGpuCopyOp {
            op: ATRIUM_GPU_COPY_OP_FILL,
            value: 0xdead_beef,
            src_va: 0,
            dst_va: 0x0030_0000,
            size: 1024,
        },
    ];
    fe.queue_submit_copy(&q, &mut sub, &ops, &[], vec![]).unwrap();
    assert_eq!(sub.out_seqno, 1);

    // Unaligned FILL fails EINVAL
    let bad_fill = [AtriumGpuCopyOp {
        op: ATRIUM_GPU_COPY_OP_FILL,
        value: 1,
        src_va: 0,
        dst_va: 0x0030_0002,
        size: 1024,
    }];
    assert_eq!(
        fe.queue_submit_copy(&q, &mut sub, &bad_fill, &[], vec![]),
        Err(Errno::Einval)
    );

    // > 256 MiB total fails EINVAL
    let huge = [AtriumGpuCopyOp {
        op: ATRIUM_GPU_COPY_OP_COPY,
        value: 0,
        src_va: 0x0010_0000,
        dst_va: 0x4000_0000,
        size: ATRIUM_GPU_COPY_MAX_BYTES + 4096,
    }];
    assert_eq!(
        fe.queue_submit_copy(&q, &mut sub, &huge, &[], vec![]),
        Err(Errno::Einval)
    );
}

// ==========================================================================
// 6. Typed VCN_SUBMIT ('A', 101) validation (NV12/P010, feedback, seal, TOCTOU)
// ==========================================================================
#[test]
fn vcn_submit_validation_dec_and_enc() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 60, 6000, 0, default_quota());
    let vm = fe.vm_create(&app).unwrap();

    let dec_q = fe
        .queue_create(
            &app_cred(60, 6000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: 0,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    let enc_q = fe
        .queue_create(
            &app_cred(60, 6000),
            &app,
            &vm,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: 0,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();

    // Raw QUEUE_SUBMIT on VCN queue refused EOPNOTSUPP
    let mut raw_sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        blob_va: 0x0010_0000,
        blob_size: 64,
        ..Default::default()
    };
    assert_eq!(
        fe.queue_submit_ib(&app_cred(60, 6000), &dec_q, &mut raw_sub, &[], vec![]),
        Err(Errno::Eopnotsupp)
    );

    // Allocate & bind bitstream, NV12/P010 surface, and encoder feedback BOs
    let bs_bo = fe
        .bo_alloc(
            &app,
            &AtriumGpuBoAlloc {
                size: 1 << 20,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .unwrap();
    // 1920x1080 P010: pitch = 4096 (256-aligned >= 1920*2=3840); luma = 4096*1080 = 4,423,680; chroma = 4096*540 = 2,211,840; total = 6,635,520
    let surf_bo = fe
        .bo_alloc(
            &app,
            &AtriumGpuBoAlloc {
                size: 8 << 20,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM | ATRIUM_GPU_BO_EXPORTABLE,
            },
        )
        .unwrap();
    let fb_bo = fe
        .bo_alloc(
            &app,
            &AtriumGpuBoAlloc {
                size: 4096,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_SYSTEM_FLAG_ZERO(),
            },
        )
        .unwrap();

    for bo in [&bs_bo, &surf_bo, &fb_bo] {
        let mut b = AtriumGpuVmBind2 {
            va: 0,
            vm_fd: 0,
            bo_fd: 0,
            flags: 0,
            pad: 0,
        };
        fe.vm_bind2(&vm, bo, &mut b).unwrap();
    }

    // Valid HEVC 10-bit decode (P010)
    let mut dec_req = AtriumGpuVcnSubmit {
        struct_size: std::mem::size_of::<AtriumGpuVcnSubmit>() as u32,
        flags: 0,
        codec: ATRIUM_GPU_VCN_CODEC_HEVC,
        profile: ATRIUM_GPU_VCN_FLAG_10BIT,
        width: 1920,
        height: 1080,
        bitstream_bo_fd: 1,
        bitstream_offset: 0,
        bitstream_size: 65536,
        surface_bo_fd: 2,
        surface_luma_offset: 0,
        surface_chroma_offset: 4096 * 1080,
        surface_pitch: 4096,
        ref_count: 0,
        ref_bo_fds_ptr: 0,
        params_ptr: 0x3000,
        params_size: 64,
        feedback_bo_fd: -1,
        feedback_offset: 0,
        in_fence_fd: -1,
        out_fence_fd: -1,
        _pad: 0,
        in_fence_value: 0,
        out_fence_value: 0,
        out_seqno: 0,
    };
    let bs_rc_before = Arc::strong_count(&bs_bo);
    let surf_rc_before = Arc::strong_count(&surf_bo);
    fe.queue_submit_vcn(
        &dec_q,
        &mut dec_req,
        &bs_bo,
        &surf_bo,
        &[],
        vec![0u8; 64],
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(dec_req.out_seqno, 1);
    assert!(
        Arc::strong_count(&bs_bo) > bs_rc_before && Arc::strong_count(&surf_bo) > surf_rc_before,
        "M1: VCN BOs must stay pinned while submission is in flight"
    );
    fe.on_fence_complete(dec_q.id(), 1);
    assert_eq!(Arc::strong_count(&bs_bo), bs_rc_before);
    assert_eq!(Arc::strong_count(&surf_bo), surf_rc_before);

    // DEC with non-zero feedback_offset or feedback_bo_fd != -1 MUST fail EINVAL
    let mut bad_dec_fb = dec_req;
    bad_dec_fb.feedback_offset = 8;
    assert_eq!(
        fe.queue_submit_vcn(
            &dec_q,
            &mut bad_dec_fb,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; 64],
            None,
            None,
            None,
        ),
        Err(Errno::Einval)
    );

    // Bad P010 pitch (< 1920 * 2) MUST fail EINVAL
    let mut bad_pitch = dec_req;
    bad_pitch.surface_pitch = 2048;
    assert_eq!(
        fe.queue_submit_vcn(
            &dec_q,
            &mut bad_pitch,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; 64],
            None,
            None,
            None,
        ),
        Err(Errno::Einval)
    );

    // Chroma overflow beyond surface_bo.size MUST fail EINVAL
    let mut bad_chroma = dec_req;
    bad_chroma.surface_chroma_offset = (8 << 20) - 4096;
    assert_eq!(
        fe.queue_submit_vcn(
            &dec_q,
            &mut bad_chroma,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; 64],
            None,
            None,
            None,
        ),
        Err(Errno::Einval)
    );

    // params_size > 16 KiB MUST fail EINVAL
    let mut bad_params = dec_req;
    bad_params.params_size = (ATRIUM_GPU_VCN_MAX_PARAMS_BYTES + 1) as u32;
    assert_eq!(
        fe.queue_submit_vcn(
            &dec_q,
            &mut bad_params,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; ATRIUM_GPU_VCN_MAX_PARAMS_BYTES + 1],
            None,
            None,
            None,
        ),
        Err(Errno::Einval)
    );

    // Seal surface_bo -> DEC writing into sealed surface_bo MUST fail EACCES
    fe.bo_seal(
        &surf_bo,
        &AtriumGpuBoSeal {
            struct_size: std::mem::size_of::<AtriumGpuBoSeal>() as u32,
            flags: 0,
            wait_syncobj_fd: -1,
            _pad: 0,
            wait_value: 0,
        },
        None,
    )
    .unwrap();
    assert_eq!(
        fe.queue_submit_vcn(
            &dec_q,
            &mut dec_req,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; 64],
            None,
            None,
            None,
        ),
        Err(Errno::Eacces)
    );

    // Valid AV1 10-bit ENCODE reading from sealed surf_bo and writing to bs_bo + fb_bo!
    let mut enc_req = AtriumGpuVcnSubmit {
        struct_size: std::mem::size_of::<AtriumGpuVcnSubmit>() as u32,
        flags: 0,
        codec: ATRIUM_GPU_VCN_CODEC_AV1,
        profile: ATRIUM_GPU_VCN_FLAG_10BIT,
        width: 1920,
        height: 1080,
        bitstream_bo_fd: 1,
        bitstream_offset: 0,
        bitstream_size: 262_144,
        surface_bo_fd: 2,
        surface_luma_offset: 0,
        surface_chroma_offset: 4096 * 1080,
        surface_pitch: 4096,
        ref_count: 0,
        ref_bo_fds_ptr: 0,
        params_ptr: 0x4000,
        params_size: 32,
        feedback_bo_fd: 3,
        feedback_offset: 16,
        in_fence_fd: -1,
        out_fence_fd: -1,
        _pad: 0,
        in_fence_value: 0,
        out_fence_value: 0,
        out_seqno: 0,
    };
    fe.queue_submit_vcn(
        &enc_q,
        &mut enc_req,
        &bs_bo,
        &surf_bo,
        &[],
        vec![0u8; 32],
        Some(&fb_bo),
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc_req.out_seqno, 1);

    // ENC with misaligned feedback_offset (not % 8 == 0) MUST fail EINVAL
    let mut bad_enc_fb = enc_req;
    bad_enc_fb.feedback_offset = 4;
    assert_eq!(
        fe.queue_submit_vcn(
            &enc_q,
            &mut bad_enc_fb,
            &bs_bo,
            &surf_bo,
            &[],
            vec![0u8; 32],
            Some(&fb_bo),
            None,
            None,
        ),
        Err(Errno::Einval)
    );
}

#[allow(non_snake_case)]
fn ATRIUM_GPU_BO_SYSTEM_FLAG_ZERO() -> u32 {
    ATRIUM_GPU_BO_CPU_ACCESS
}

// ==========================================================================
// 7. QUERY_TELEMETRY ('A', 88) 1 Hz app scrubbing vs broker full read & CLOCK_CALIBRATE
// ==========================================================================
#[test]
fn telemetry_app_scrubbing_and_clock_calibrate() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 70, 7000, 0, default_quota());
    app.account.add_busy_ns(123_456_789);

    // Broker control_fd gets full SMU fields
    let mut ctl_t = AtriumGpuTelemetryV3 {
        struct_size: std::mem::size_of::<AtriumGpuTelemetryV3>() as u32,
        ..Default::default()
    };
    fe.query_telemetry(&mut ctl_t, &broker_cred(), None).unwrap();
    assert_eq!(ctl_t.out_thermal_tier, ATRIUM_GPU_THERMAL_WARM);
    assert_eq!(ctl_t.out_gfx_mhz, 2450);
    assert_eq!(ctl_t.out_mem_mhz, 1200);
    assert_eq!(ctl_t.out_power_mw, 185_000);
    assert_eq!(ctl_t.out_temp_edge_mc, 74_500);
    assert_eq!(ctl_t.out_throttle_mask, ATRIUM_GPU_THROTTLE_POWER);

    // Control SMU cache holds within 100 ms (no second hw read)
    fe.hw().advance_ns(50_000_000);
    fe.query_telemetry(&mut ctl_t, &broker_cred(), None).unwrap();
    assert_eq!(fe.hw().log.lock().unwrap().telemetry_reads, 1);

    // Standard app device_fd gets ONLY quantized >= 1 s sample_ns, own busy_ns, and coarse tier
    let mut app_t = AtriumGpuTelemetryV3 {
        struct_size: std::mem::size_of::<AtriumGpuTelemetryV3>() as u32,
        ..Default::default()
    };
    fe.query_telemetry(&mut app_t, &app_cred(70, 7000), Some(&app))
        .unwrap();
    assert_eq!(app_t.out_thermal_tier, ATRIUM_GPU_THERMAL_WARM);
    assert_eq!(app_t.out_busy_ns, 123_456_789);
    assert_eq!(app_t.out_sample_ns % 1_000_000_000, 0);
    assert_eq!(app_t.out_throttle_mask, 0);
    assert_eq!(app_t.out_gfx_mhz, 0);
    assert_eq!(app_t.out_mem_mhz, 0);
    assert_eq!(app_t.out_power_mw, 0);
    assert_eq!(app_t.out_temp_edge_mc, 0);

    // Within same 1 s bucket, app busy_ns stays cached (<= 1 Hz side-channel floor)
    app.account.add_busy_ns(999_000);
    fe.hw().advance_ns(200_000_000);
    let mut app_t2 = AtriumGpuTelemetryV3 {
        struct_size: std::mem::size_of::<AtriumGpuTelemetryV3>() as u32,
        ..Default::default()
    };
    fe.query_telemetry(&mut app_t2, &app_cred(70, 7000), Some(&app))
        .unwrap();
    assert_eq!(app_t2.out_busy_ns, 123_456_789);
    assert_eq!(app_t2.out_sample_ns, app_t.out_sample_ns);

    // After >= 1 s, app bucket advances
    fe.hw().advance_ns(1_000_000_000);
    fe.query_telemetry(&mut app_t2, &app_cred(70, 7000), Some(&app))
        .unwrap();
    assert_eq!(app_t2.out_busy_ns, 123_456_789 + 999_000);
    assert!(app_t2.out_sample_ns > app_t.out_sample_ns);

    // CLOCK_CALIBRATE returns monotonic GPU/CPU calibration bracket
    let mut cal1 = AtriumGpuClockCalibrate {
        struct_size: std::mem::size_of::<AtriumGpuClockCalibrate>() as u32,
        ..Default::default()
    };
    fe.clock_calibrate(&mut cal1).unwrap();
    fe.hw().advance_ns(10_000);
    let mut cal2 = AtriumGpuClockCalibrate {
        struct_size: std::mem::size_of::<AtriumGpuClockCalibrate>() as u32,
        ..Default::default()
    };
    fe.clock_calibrate(&mut cal2).unwrap();
    assert!(cal2.out_gpu_timestamp > cal1.out_gpu_timestamp);
    assert!(cal2.out_cpu_ns > cal1.out_cpu_ns);
}

// ==========================================================================
// 8. Hostile malformed-struct fuzz test across every ABI v3 entry point
// ==========================================================================
#[test]
fn hostile_malformed_inputs_never_panic_and_fail_closed() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app = open_app(&fe, 80, 8000, 0, default_quota());
    let vm = fe.vm_create(&app).unwrap();
    let bo = fe
        .bo_alloc(
            &app,
            &AtriumGpuBoAlloc {
                size: 4096,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM | ATRIUM_GPU_BO_EXPORTABLE,
            },
        )
        .unwrap();

    // Wrong struct_size & non-zero flags across v3 structs
    for bad_sz in [0u32, 1, 7, 15, 25, 1024, u32::MAX] {
        let mut c = AtriumGpuCapsQueryV3 {
            struct_size: bad_sz,
            flags: 0,
            out_caps_ptr: 0,
            out_caps_size: 64,
        };
        assert_eq!(fe.query_caps_v3(&mut c).err(), Some(Errno::Einval));

        let mut t = AtriumGpuTelemetryV3 {
            struct_size: bad_sz,
            ..Default::default()
        };
        assert_eq!(
            fe.query_telemetry(&mut t, &broker_cred(), None),
            Err(Errno::Einval)
        );

        let mut cal = AtriumGpuClockCalibrate {
            struct_size: bad_sz,
            ..Default::default()
        };
        assert_eq!(fe.clock_calibrate(&mut cal), Err(Errno::Einval));

        let s = AtriumGpuBoSeal {
            struct_size: bad_sz,
            flags: 0,
            wait_syncobj_fd: -1,
            _pad: 0,
            wait_value: 0,
        };
        assert_eq!(fe.bo_seal(&bo, &s, None), Err(Errno::Einval));

        let mut eu = AtriumGpuEnumUsage {
            struct_size: bad_sz,
            flags: 0,
            entries_ptr: 0,
            capacity: 4,
            out_count: 0,
        };
        assert_eq!(
            fe.ctl_enum_usage(&broker_cred(), &mut eu).err(),
            Some(Errno::Einval)
        );
    }

    // Overflowing offsets/lengths in BO_XFER and VM_BIND2
    assert_eq!(
        fe.bo_xfer(
            &bo,
            &AtriumGpuBoXfer {
                offset: u64::MAX - 8,
                len: 16,
                user_ptr: 0x1000,
                bo_fd: 0,
                pad: 0,
            },
            true
        ),
        Err(Errno::Einval)
    );
    let mut ovf_bind = AtriumGpuVmBind2 {
        va: u64::MAX - 4095,
        vm_fd: 0,
        bo_fd: 0,
        flags: 0,
        pad: 0,
    };
    assert_eq!(fe.vm_bind2(&vm, &bo, &mut ovf_bind), Err(Errno::Einval));

    // Over-cap ENUM_USAGE (> 256) and QUERY_CAPS_V3 (> 64 KiB)
    let mut big_eu = AtriumGpuEnumUsage {
        struct_size: std::mem::size_of::<AtriumGpuEnumUsage>() as u32,
        flags: 0,
        entries_ptr: 0x1000,
        capacity: (ATRIUM_GPU_ENUM_USAGE_MAX + 1) as u32,
        out_count: 0,
    };
    assert_eq!(
        fe.ctl_enum_usage(&broker_cred(), &mut big_eu).err(),
        Some(Errno::Einval)
    );
    let mut big_caps = AtriumGpuCapsQueryV3 {
        struct_size: std::mem::size_of::<AtriumGpuCapsQueryV3>() as u32,
        flags: 0,
        out_caps_ptr: 0x1000,
        out_caps_size: (ATRIUM_GPU_CAPS_MAX_BYTES + 8) as u64,
    };
    assert_eq!(fe.query_caps_v3(&mut big_caps).err(), Some(Errno::Einval));

    // Cross-device BO bind returns EXDEV
    let fe2 = GpuFrontEnd::new(99, MockHwBackend::rdna4_full());
    let app_other = open_app(&fe2, 80, 8000, 0, default_quota());
    let bo_other = fe2
        .bo_alloc(
            &app_other,
            &AtriumGpuBoAlloc {
                size: 4096,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .unwrap();
    let mut xdev_bind = AtriumGpuVmBind2 {
        va: 0,
        vm_fd: 0,
        bo_fd: 0,
        flags: ATRIUM_GPU_BIND_READ_ONLY,
        pad: 0,
    };
    assert_eq!(fe.vm_bind2(&vm, &bo_other, &mut xdev_bind), Err(Errno::Exdev));
    let _ = Arc::strong_count(&bo);
}

// ==========================================================================
// 9. Adversarial review regressions (B2, H4, M1, M2)
// ==========================================================================
#[test]
fn review_regressions_live_import_evict_vcn_pin_and_gpu_reset() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let app1 = open_app(&fe, 91, 9100, 0, default_quota());
    let app2 = open_app(&fe, 92, 9200, 0, default_quota());
    let comp = open_app(&fe, 2, 701, ATRIUM_GPU_CLIENT_COMPOSITOR, default_quota());

    // B2: Export & import BEFORE sealing -> sealing original MUST immediately propagate to importer!
    let bo = fe
        .bo_alloc(
            &app1,
            &AtriumGpuBoAlloc {
                size: 64 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM | ATRIUM_GPU_BO_EXPORTABLE,
            },
        )
        .unwrap();
    let share = fe
        .bo_export_share(
            &bo,
            &AtriumGpuBoExportShare {
                struct_size: std::mem::size_of::<AtriumGpuBoExportShare>() as u32,
                flags: 0,
                out_share_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    let imported = fe
        .bo_import_share(
            &app2,
            &AtriumGpuBoImportShare {
                struct_size: std::mem::size_of::<AtriumGpuBoImportShare>() as u32,
                flags: 0,
                share_fd: 1,
                out_bo_fd: -1,
            },
            &share,
        )
        .unwrap();
    assert!(!imported.is_sealed());
    fe.bo_seal(
        &bo,
        &AtriumGpuBoSeal {
            struct_size: std::mem::size_of::<AtriumGpuBoSeal>() as u32,
            flags: 0,
            wait_syncobj_fd: -1,
            _pad: 0,
            wait_value: 0,
        },
        None,
    )
    .unwrap();
    assert!(imported.is_sealed(), "B2: imported BO must see live BOQ_SEALED");

    // B2: Pinning/unpinning imported VRAM BO must never corrupt app2 reclaimable_bytes
    assert_eq!(app2.account.usage_entry().reclaimable_bytes, 0);
    let pin = imported.pin_scanout().unwrap();
    assert_eq!(app2.account.usage_entry().reclaimable_bytes, 0);
    drop(pin);
    assert_eq!(app2.account.usage_entry().reclaimable_bytes, 0);

    // H4: VRAM_EVICT_JAIL must reject max_priority >= CRITICAL, reject compositor target_jail,
    // and skip compositor VRAM & scanout-pinned app BOs on target_jail == -1!
    let _comp_bo = fe
        .bo_alloc(
            &comp,
            &AtriumGpuBoAlloc {
                size: 128 * 1024,
                bo_fd: 0,
                flags: ATRIUM_GPU_BO_VRAM,
            },
        )
        .unwrap();
    let app_pin = bo.pin_scanout().unwrap();
    let mut bad_evict = AtriumGpuVramEvictJail {
        struct_size: std::mem::size_of::<AtriumGpuVramEvictJail>() as u32,
        max_priority: ATRIUM_GPU_PRIORITY_CRITICAL,
        target_bytes: 1 << 20,
        target_jail: -1,
        ..Default::default()
    };
    assert_eq!(
        fe.ctl_vram_evict_jail(&broker_cred(), &mut bad_evict),
        Err(Errno::Einval)
    );
    let mut comp_evict = AtriumGpuVramEvictJail {
        struct_size: std::mem::size_of::<AtriumGpuVramEvictJail>() as u32,
        max_priority: ATRIUM_GPU_PRIORITY_NORMAL,
        target_bytes: 1 << 20,
        target_jail: 2,
        ..Default::default()
    };
    assert_eq!(
        fe.ctl_vram_evict_jail(&broker_cred(), &mut comp_evict),
        Err(Errno::Eperm)
    );
    let mut all_evict = AtriumGpuVramEvictJail {
        struct_size: std::mem::size_of::<AtriumGpuVramEvictJail>() as u32,
        max_priority: ATRIUM_GPU_PRIORITY_NORMAL,
        target_bytes: 1 << 20,
        target_jail: -1,
        ..Default::default()
    };
    fe.ctl_vram_evict_jail(&broker_cred(), &mut all_evict).unwrap();
    assert_eq!(
        all_evict.out_evicted_bos, 0,
        "H4: compositor BO and scanout-pinned BO must never be evicted"
    );
    drop(app_pin);

    // M1 & M2: In-flight submission pins VCN BOs until retirement, and GPU_RESET fails pending
    // out-syncobjs with ATRIUM_GPU_ERR_RESET while propagating BOQ_LOST to imported handles!
    let vm1 = fe.vm_create(&app1).unwrap();
    let q = fe
        .queue_create(
            &app_cred(91, 9100),
            &app1,
            &vm1,
            &AtriumGpuQueueCreate {
                struct_size: std::mem::size_of::<AtriumGpuQueueCreate>() as u32,
                family_id: ATRIUM_GPU_QUEUE_FAMILY_GFX,
                priority: ATRIUM_GPU_PRIORITY_NORMAL,
                flags: 0,
                out_queue_fd: -1,
                _pad: 0,
            },
        )
        .unwrap();
    let out_so = fe.syncobj_create(&app1).unwrap();
    let mut sub = AtriumGpuQueueSubmit {
        struct_size: std::mem::size_of::<AtriumGpuQueueSubmit>() as u32,
        blob_va: 0x0010_0000,
        blob_size: 64,
        out_dep_count: 1,
        ..Default::default()
    };
    fe.queue_submit_ib(&app_cred(91, 9100), &q, &mut sub, &[], vec![(Arc::clone(&out_so), 1)])
        .unwrap();

    let gen = fe.ctl_gpu_reset(&broker_cred()).unwrap();
    assert_eq!(gen, 1);
    assert_eq!(out_so.snapshot().error, ATRIUM_GPU_ERR_RESET);
    assert_eq!(app1.account.ban_until_ns(), 0, "M2: innocent account not blamed on device reset");
    assert!(imported.is_lost(), "B2: imported BO must see live BOQ_LOST after GPU reset");
}

// ==========================================================================
// 10. Finding 12 parity: pre-mint compositor protection, 128-slot lease cap,
//     control-fd owner revert-on-close, and host jail_id == 0 refusal
// ==========================================================================
#[test]
fn sched_jail_parity_compositor_pre_mint_cap_owner_revert_and_host_refused() {
    let fe = GpuFrontEnd::new(1, MockHwBackend::rdna4_full());
    let ctl_a = fe.open_control();
    let ctl_b = fe.open_control();

    // (a) Compositor jail (jail_id = 2) MUST be refused EPERM BEFORE frescod ever mints a client.
    assert_eq!(
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_a,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: 0,
                jail_id: 2,
                priority: ATRIUM_GPU_PRIORITY_LOW,
                weight: 10,
                ttl_ms: 6000,
            }
        ),
        Err(Errno::Eperm)
    );
    let mut comp_evict = AtriumGpuVramEvictJail {
        struct_size: std::mem::size_of::<AtriumGpuVramEvictJail>() as u32,
        target_jail: 2,
        max_priority: ATRIUM_GPU_PRIORITY_HIGH,
        ..Default::default()
    };
    assert_eq!(
        fe.ctl_vram_evict_jail(&broker_cred(), &mut comp_evict),
        Err(Errno::Eperm)
    );

    // (d) Host jail_id == 0 and negative jail_ids MUST be refused EINVAL on set and release.
    for bad_jid in [0i32, -1] {
        assert_eq!(
            fe.ctl_sched_jail(
                &broker_cred(),
                ctl_a,
                &AtriumGpuSchedJail {
                    struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                    flags: 0,
                    jail_id: bad_jid,
                    priority: ATRIUM_GPU_PRIORITY_LOW,
                    weight: 50,
                    ttl_ms: 6000,
                }
            ),
            Err(Errno::Einval)
        );
        assert_eq!(
            fe.ctl_sched_jail(
                &broker_cred(),
                ctl_a,
                &AtriumGpuSchedJail {
                    struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                    flags: ATRIUM_GPU_SCHED_JAIL_RELEASE,
                    jail_id: bad_jid,
                    priority: 0,
                    weight: 0,
                    ttl_ms: 0,
                }
            ),
            Err(Errno::Einval)
        );
    }

    // (c) Control-fd close reverts all SCHED_JAIL and RESP_LEASE entries owned by ctl_a,
    // leaving ctl_b's leases untouched.
    fe.ctl_sched_jail(
        &broker_cred(),
        ctl_a,
        &AtriumGpuSchedJail {
            struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
            flags: ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED,
            jail_id: 100,
            priority: ATRIUM_GPU_PRIORITY_LOW,
            weight: 10,
            ttl_ms: 8000,
        },
    )
    .unwrap();
    fe.ctl_sched_jail(
        &broker_cred(),
        ctl_b,
        &AtriumGpuSchedJail {
            struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
            flags: ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED,
            jail_id: 101,
            priority: ATRIUM_GPU_PRIORITY_LOW,
            weight: 20,
            ttl_ms: 8000,
        },
    )
    .unwrap();
    fe.ctl_resp_lease(
        &broker_cred(),
        ctl_a,
        &AtriumGpuRespLease {
            struct_size: std::mem::size_of::<AtriumGpuRespLease>() as u32,
            flags: 0,
            ttl_ms: 8000,
            _pad: 0,
        },
    )
    .unwrap();
    assert!(fe.is_jail_occluded_suspended(100));
    assert!(fe.is_jail_occluded_suspended(101));
    assert!(fe.is_resp_lease_active());

    fe.on_control_close(ctl_a);
    assert!(!fe.is_jail_occluded_suspended(100));
    assert!(!fe.is_resp_lease_active());
    assert!(fe.is_jail_occluded_suspended(101));
    fe.on_control_close(ctl_b);
    assert!(!fe.is_jail_occluded_suspended(101));

    // (b) 128-slot SCHED_JAIL cap: 128 distinct jails succeed, 129th fails ENOSPC,
    // updating an existing slot succeeds, and expired slots are reclaimed on demand.
    let ctl_cap = fe.open_control();
    for i in 0..128i32 {
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_cap,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: 0,
                jail_id: 200 + i,
                priority: ATRIUM_GPU_PRIORITY_LOW,
                weight: 50,
                ttl_ms: 5000,
            },
        )
        .unwrap();
    }
    assert_eq!(
        fe.ctl_sched_jail(
            &broker_cred(),
            ctl_cap,
            &AtriumGpuSchedJail {
                struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
                flags: 0,
                jail_id: 999,
                priority: ATRIUM_GPU_PRIORITY_LOW,
                weight: 50,
                ttl_ms: 5000,
            }
        ),
        Err(Errno::Enospc)
    );
    // Refreshing an existing jail still succeeds at capacity.
    fe.ctl_sched_jail(
        &broker_cred(),
        ctl_cap,
        &AtriumGpuSchedJail {
            struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
            flags: 0,
            jail_id: 200,
            priority: ATRIUM_GPU_PRIORITY_HIGH,
            weight: 200,
            ttl_ms: 6000,
        },
    )
    .unwrap();
    // Advance past 5000 ms TTL -> expired slots reclaimed so jail 999 now succeeds.
    fe.hw().advance_ns(5_500_000_000);
    fe.ctl_sched_jail(
        &broker_cred(),
        ctl_cap,
        &AtriumGpuSchedJail {
            struct_size: std::mem::size_of::<AtriumGpuSchedJail>() as u32,
            flags: 0,
            jail_id: 999,
            priority: ATRIUM_GPU_PRIORITY_LOW,
            weight: 50,
            ttl_ms: 5000,
        },
    )
    .unwrap();
    fe.on_control_close(ctl_cap);
}
