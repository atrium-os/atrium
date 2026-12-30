/*
 * Atrium GPU ABI v3.0 — canonical kernel/userspace header.
 *
 * Normative spec: docs/spec/atrium-gpu-abi-v3.md (Stage 2b, Rev. 2).
 * Single source of truth for all Atrium GPU kernel modules (`atrium_gpu_amd.ko`,
 * `atrium_gpu_amd_rdna2.ko`, future backends) and userspace consumers
 * (`atrium-gpu-rs`, `gpu-brokerd`, `atrium-gpu-native-executor`, `frescod`).
 *
 * Layout & versioning rules:
 *  - Every v3 argument struct begins with `uint32_t struct_size;` and is an
 *    exact multiple of 8 bytes with zero implicit padding.
 *  - Unknown flag bits and non-zero `_pad`/`_reserved` fields fail `EINVAL`.
 *  - Every fd field is `int32_t` (`-1` = none).
 *  - All multi-byte fields are little-endian.
 *  - Active live ioctls in `'A', 0..28` and `'A', 65..99` retain their exact
 *    ABI numbers and binary sizes (`atrium-gpu-amd/atrium_gpu_amd_abi.h` is a
 *    thin `#include "../include/atrium/gpu_abi_v3.h"` compatibility shim).
 *
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#ifndef _ATRIUM_GPU_ABI_V3_H_
#define _ATRIUM_GPU_ABI_V3_H_

#ifdef _KERNEL
#include <sys/types.h>
#else
#include <stdint.h>
#include <sys/types.h>
#endif

#if defined(_KERNEL) || defined(__FreeBSD__)
#include <sys/ioccom.h>
#else
#include <sys/ioctl.h>
#endif

#define ATRIUM_GPU_ABI_MAJOR		3u
#define ATRIUM_GPU_ABI_MINOR		0u

/* -------------------------------------------------------------------------- */
/* Engines & queue families                                                   */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_ENGINE_GFX		0u	/* graphics ring */
#define ATRIUM_GPU_ENGINE_COMPUTE	1u	/* MEC compute queue */
#define ATRIUM_GPU_ENGINE_COPY		3u	/* SDMA copy/fill engine */
#define ATRIUM_GPU_ENGINE_VIDEO_DEC	4u	/* VCN hardware video decode */
#define ATRIUM_GPU_ENGINE_VIDEO_ENC	5u	/* VCN hardware video encode */

#define ATRIUM_GPU_QUEUE_FAMILY_COMPUTE		0u
#define ATRIUM_GPU_QUEUE_FAMILY_GFX		1u
#define ATRIUM_GPU_QUEUE_FAMILY_COPY		2u
#define ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC	3u
#define ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC	4u

/* -------------------------------------------------------------------------- */
/* Syncobj / queue fault error codes                                          */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_ERR_NONE		0u
#define ATRIUM_GPU_ERR_FAULT		1u	/* GPU page fault or shader trap */
#define ATRIUM_GPU_ERR_HANG		2u	/* watchdog expired */
#define ATRIUM_GPU_ERR_RESET		3u	/* innocent: lost to device reset */
#define ATRIUM_GPU_ERR_DEVICE_GONE	4u	/* device detached or hot-removed */
#define ATRIUM_GPU_ERR_CANCELLED	5u	/* queue closed/reset before completion */
#define ATRIUM_GPU_ERR_DEPENDENCY	6u	/* in-dependency syncobj errored */

#define ATRIUM_GPU_NOTE_ERROR		0x00000001u

/* -------------------------------------------------------------------------- */
/* Device discovery & QUERY_CAPS TLV stream ('A', 15 compat + 'A', 100 v3)    */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_CAPS_MAX_BYTES	(64u * 1024u)

/* Legacy 'A', 15 query struct (16 bytes, live compat). */
struct atrium_gpu_caps_query {
	uint64_t	caps_ptr;	/* in: user buffer to fill */
	uint64_t	caps_size;	/* in: buffer bytes; out: bytes needed */
};

/* ABI v3 'A', 100 query struct (24 bytes, struct_size validated). */
struct atrium_gpu_caps_query_v3 {
	uint32_t	struct_size;
	uint32_t	flags;		/* must be 0 */
	uint64_t	out_caps_ptr;	/* user buffer of 8-byte-aligned TLV records */
	uint64_t	out_caps_size;	/* in: buffer bytes (<= 64 KiB); out: needed */
};

/* TLV header: cap_data[cap_size] follows, zero-padded to an 8-byte boundary. */
struct atrium_gpu_cap_record {
	uint32_t	cap_id;		/* ATRIUM_GPU_CAP_* */
	uint32_t	cap_size;	/* payload bytes (padded to 8-byte stride) */
};

/* Normative TLV cap_ids (cap_id 11 CAP_VULKAN_EXTENSIONS is retired in v3). */
#define ATRIUM_GPU_CAP_ABI_VERSION	1u	/* { u32 major, u32 minor } (8 B) */
#define ATRIUM_GPU_CAP_VENDOR		2u	/* NUL-terminated UTF-8 string */
#define ATRIUM_GPU_CAP_HEAPS		3u	/* atrium_gpu_heap_info[] (16 B each) */
#define ATRIUM_GPU_CAP_QUEUE_FAMILIES	4u	/* atrium_gpu_queue_family_info[] (16 B) */
#define ATRIUM_GPU_CAP_ADDRESS_SPACE	5u	/* atrium_gpu_cap_address_space (24 B) */
#define ATRIUM_GPU_CAP_BIND_FEATURES	9u	/* u64 ATRIUM_GPU_BIND_FEAT_* */
#define ATRIUM_GPU_CAP_SUBMIT_FEATURES	10u	/* u64 ATRIUM_GPU_SUBMIT_FEAT_* */
/* cap_id 11 retired (was CAP_VULKAN_EXTENSIONS) */
#define ATRIUM_GPU_CAP_TELEMETRY	12u	/* u64 ATRIUM_GPU_TELEM_FEAT_* */
#define ATRIUM_GPU_CAP_LOST_GENERATION	13u	/* u64 device reset generation */
#define ATRIUM_GPU_CAP_LIMITS		14u	/* atrium_gpu_limits (56 B) */
#define ATRIUM_GPU_CAP_CLOCK		15u	/* atrium_gpu_clock_info (16 B) */
#define ATRIUM_GPU_CAP_PREEMPTION	16u	/* atrium_gpu_preemption_info[] (16 B) */
#define ATRIUM_GPU_CAP_ISA		18u	/* atrium_gpu_isa_info (32 B) */
#define ATRIUM_GPU_CAP_SECURITY_FLOOR	19u	/* u64 ATRIUM_GPU_SEC_* (mandatory floor) */
#define ATRIUM_GPU_CAP_HW_COMPUTE	20u	/* atrium_gpu_cap_hw_compute (32 B) */
#define ATRIUM_GPU_CAP_VCN_CODECS	21u	/* atrium_gpu_vcn_codec_info[] (16 B) */
#define ATRIUM_GPU_CAP_FEATURES_V1	0x100u	/* u32 ATRIUM_GPU_FEAT_* (Stage 1/2a compat) */

/* CAP_BIND_FEATURES (cap_id = 9) */
#define ATRIUM_GPU_BIND_FEAT_SPARSE	0x1u
#define ATRIUM_GPU_BIND_FEAT_READ_ONLY	0x2u	/* VM_BIND2 + BIND_READ_ONLY */
#define ATRIUM_GPU_BIND_FEAT_EXEC	0x4u	/* GPU W^X: BIND_EXEC requires READ_ONLY */
#define ATRIUM_GPU_BIND_FEAT_UNBIND	0x8u	/* VM_UNBIND */
#define ATRIUM_GPU_BIND_FEAT_DCC	0x10u	/* GFX12 inline DCC (BO_DCC -> PTE.D) */
#define ATRIUM_GPU_BIND_FEAT_BO_SEAL	0x20u	/* v3: race-free 3-state BO_SEAL */
#define ATRIUM_GPU_BIND_FEAT_EXPORT_MAP	0x40u	/* v3: BO_EXPORT_MAP CPU direct map */

/* CAP_SUBMIT_FEATURES (cap_id = 10) */
#define ATRIUM_GPU_SUBMIT_FEAT_USER_QUEUE	0x1ull
#define ATRIUM_GPU_SUBMIT_FEAT_GPU_WAIT		0x2ull
#define ATRIUM_GPU_SUBMIT_FEAT_LONG_RUNNING	0x4ull
#define ATRIUM_GPU_SUBMIT_FEAT_TIMELINE_ERROR	0x8ull

/* CAP_TELEMETRY (cap_id = 12) */
#define ATRIUM_GPU_TELEM_FEAT_SMU_THERMAL	0x1ull
#define ATRIUM_GPU_TELEM_FEAT_SMU_CLOCKS	0x2ull
#define ATRIUM_GPU_TELEM_FEAT_SMU_POWER		0x4ull
#define ATRIUM_GPU_TELEM_FEAT_GPU_BUSY		0x8ull

/* CAP_SECURITY_FLOOR (cap_id = 19) — mandatory per-GPU isolation floor (D4). */
#define ATRIUM_GPU_SEC_VM_ISOLATION		(1ull << 0)
#define ATRIUM_GPU_SEC_GPU_WX			(1ull << 1)
#define ATRIUM_GPU_SEC_PRIVREG_FILTER		(1ull << 2)
#define ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL		(1ull << 3)
#define ATRIUM_GPU_SEC_RESET_CHARGED		(1ull << 4)
#define ATRIUM_GPU_SEC_CACHE_ISOLATED		(1ull << 5)
#define ATRIUM_GPU_SEC_LEFTOVER_CLEAN		(1ull << 6)
#define ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT		(1ull << 7)
#define ATRIUM_GPU_SEC_BROKER_LEASE		(1ull << 8)

#define ATRIUM_GPU_SEC_FLOOR_REQUIRED ( \
	ATRIUM_GPU_SEC_VM_ISOLATION     | ATRIUM_GPU_SEC_GPU_WX          | \
	ATRIUM_GPU_SEC_PRIVREG_FILTER   | ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL| \
	ATRIUM_GPU_SEC_RESET_CHARGED    | ATRIUM_GPU_SEC_CACHE_ISOLATED  | \
	ATRIUM_GPU_SEC_LEFTOVER_CLEAN   | ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT| \
	ATRIUM_GPU_SEC_BROKER_LEASE )

/* CAP_ISA (cap_id = 18) */
#define ATRIUM_GPU_ISA_AMD_RDNA4	1u
#define ATRIUM_GPU_ISA_AMD_RDNA3	2u
#define ATRIUM_GPU_ISA_INTEL_XE2	3u
#define ATRIUM_GPU_ISA_AMD_RDNA2	4u	/* gfx1036: revision 0x1036 */

struct atrium_gpu_isa_info {			/* 32 bytes */
	uint32_t	family;
	uint32_t	revision;
	char		name[24];
};

/* CAP_ADDRESS_SPACE (cap_id = 5) */
struct atrium_gpu_cap_address_space {		/* 24 bytes */
	uint64_t	va_base;
	uint64_t	va_size;
	uint64_t	va_align;
};

/* CAP_HEAPS (cap_id = 3) — live 16-byte layout frozen across v2/v3. */
#define ATRIUM_GPU_HEAP_DEVICE		0u	/* device-local VRAM */
#define ATRIUM_GPU_HEAP_SYSTEM		1u	/* host/System (GTT) memory */
#define ATRIUM_GPU_HEAP_FLAG_LOST_ON_RESET 0x1u	/* contents lost across full reset */

struct atrium_gpu_heap_info {			/* 16 bytes */
	uint32_t	kind;			/* ATRIUM_GPU_HEAP_* */
	uint32_t	flags;			/* ATRIUM_GPU_HEAP_FLAG_* */
	uint64_t	size;			/* bytes; 0 = host-bounded (System) */
};

/* CAP_QUEUE_FAMILIES (cap_id = 4) */
#define ATRIUM_GPU_QFAM_USER_MODE	0x1u	/* supports QUEUE_FLAG_USER_MODE */
#define ATRIUM_GPU_QFAM_TIMESTAMPS	0x2u
#define ATRIUM_GPU_QFAM_PREEMPT_MID	0x4u	/* mid-command / wave preemption */

struct atrium_gpu_queue_family_info {		/* 16 bytes */
	uint32_t	family_id;		/* ATRIUM_GPU_QUEUE_FAMILY_* */
	uint32_t	engine;			/* ATRIUM_GPU_ENGINE_* */
	uint32_t	flags;			/* ATRIUM_GPU_QFAM_* */
	uint32_t	priority_levels;
};

/* CAP_CLOCK (cap_id = 15) — constant-rate always-on GPU refclk frequency. */
struct atrium_gpu_clock_info {			/* 16 bytes */
	uint64_t	timestamp_hz;		/* invariant across DPM P-states */
	uint32_t	timestamp_valid_bits;
	uint32_t	_pad;
};

/* CAP_PREEMPTION (cap_id = 16) */
#define ATRIUM_GPU_PREEMPT_NONE		0u	/* runs to completion */
#define ATRIUM_GPU_PREEMPT_DRAW		1u	/* between draws/dispatches */
#define ATRIUM_GPU_PREEMPT_WAVE		2u	/* CWSR wave-level preemption */
#define ATRIUM_GPU_PREEMPT_INSTRUCTION	3u	/* mid-instruction */

struct atrium_gpu_preemption_info {		/* 16 bytes */
	uint32_t	family_id;		/* ATRIUM_GPU_QUEUE_FAMILY_* */
	uint32_t	granularity;		/* ATRIUM_GPU_PREEMPT_* */
	uint64_t	worst_case_ns;		/* 0 = vendor states no bound */
};

/* CAP_HW_COMPUTE (cap_id = 20) */
#define ATRIUM_GPU_COMPUTE_FP16		(1ull << 0)
#define ATRIUM_GPU_COMPUTE_BF16		(1ull << 1)
#define ATRIUM_GPU_COMPUTE_FP8		(1ull << 2)
#define ATRIUM_GPU_COMPUTE_FP64		(1ull << 3)
#define ATRIUM_GPU_COMPUTE_WMMA		(1ull << 4)
#define ATRIUM_GPU_COMPUTE_RT_BVH8	(1ull << 5)
#define ATRIUM_GPU_COMPUTE_WAVE32	(1ull << 6)
#define ATRIUM_GPU_COMPUTE_WAVE64	(1ull << 7)
#define ATRIUM_GPU_COMPUTE_SUBGROUP	(1ull << 8)

struct atrium_gpu_cap_hw_compute {		/* 32 bytes */
	uint64_t	feature_flags;		/* ATRIUM_GPU_COMPUTE_* */
	uint32_t	cu_count;
	uint32_t	lds_bytes_per_cu;
	uint32_t	max_workgroup_size;
	uint32_t	max_vgprs_per_thread;
	uint32_t	preferred_wave_size;	/* 32 or 64 */
	uint32_t	_pad;
};

/* CAP_VCN_CODECS (cap_id = 21) */
#define ATRIUM_GPU_VCN_CODEC_H264	1u
#define ATRIUM_GPU_VCN_CODEC_HEVC	2u
#define ATRIUM_GPU_VCN_CODEC_VP9	3u
#define ATRIUM_GPU_VCN_CODEC_AV1	4u

#define ATRIUM_GPU_VCN_FLAG_10BIT	0x1u
#define ATRIUM_GPU_VCN_FLAG_ENCODE	0x2u	/* else decode */

struct atrium_gpu_vcn_codec_info {		/* 16 bytes */
	uint32_t	codec;			/* ATRIUM_GPU_VCN_CODEC_* */
	uint32_t	flags;			/* ATRIUM_GPU_VCN_FLAG_* */
	uint32_t	max_width;
	uint32_t	max_height;
};

/* CAP_FEATURES_V1 (cap_id = 0x100, Stage 1/2a compat bitmap) */
#define ATRIUM_GPU_FEAT_GRAPHICS	(1u << 0)
#define ATRIUM_GPU_FEAT_COMPUTE		(1u << 1)
#define ATRIUM_GPU_FEAT_USER_QUEUES	(1u << 2)
#define ATRIUM_GPU_FEAT_SYNCOBJ		(1u << 3)
#define ATRIUM_GPU_FEAT_VM_BIND		(1u << 4)
#define ATRIUM_GPU_FEAT_RESET_CHARGED	(1u << 5)
#define ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL (1u << 6)
#define ATRIUM_GPU_FEAT_CACHE_ISOLATED	(1u << 7)

/* -------------------------------------------------------------------------- */
/* VM, BO, Syncobj, Bind, Queue core structs (live ABI preserved)             */
/* -------------------------------------------------------------------------- */
struct atrium_gpu_vm_create {			/* 8 bytes; 'A', 12 */
	uint32_t	out_fd;
	uint32_t	pad;
};

#define ATRIUM_GPU_BO_VRAM		0x1u	/* device-local VRAM (else System/GTT) */
#define ATRIUM_GPU_BO_CPU_ACCESS	0x2u	/* CPU mmap access */
#define ATRIUM_GPU_BO_DCC		0x4u	/* GFX12 inline DCC (VRAM, 256 KiB align) */
#define ATRIUM_GPU_BO_EXPORTABLE	0x8u	/* fixed at alloc: BO_EXPORT_{SHARE,MAP} */
#define ATRIUM_GPU_BO_SCANOUT		0x10u	/* v3: display-scanout-eligible hint */

struct atrium_gpu_bo_alloc {			/* 16 bytes; 'A', 0 */
	uint64_t	size;
	uint32_t	bo_fd;
	uint32_t	flags;			/* ATRIUM_GPU_BO_* */
};

struct atrium_gpu_vm_bind {			/* 16 bytes; 'A', 13 */
	uint64_t	va;			/* in: GPU-VA (0 = auto); out: actual VA */
	uint32_t	vm_fd;
	uint32_t	bo_fd;
};

struct atrium_gpu_queue_map {			/* 32 bytes; 'A', 14 */
	uint64_t	doorbell_mmap_offset;
	uint64_t	doorbell_size;
	uint32_t	doorbell_word_offset;
	uint32_t	vm_fd;
	uint32_t	ring_fd;
	uint32_t	engine;			/* ATRIUM_GPU_ENGINE_* */
};

struct atrium_gpu_bo_xfer {			/* 32 bytes; 'A', 1..2 */
	uint64_t	offset;
	uint64_t	len;
	uint64_t	user_ptr;
	uint32_t	bo_fd;
	uint32_t	pad;
};

struct atrium_gpu_irqs {			/* 16 bytes; 'A', 6 */
	uint64_t	count;
	uint32_t	msix_enabled;
	uint32_t	pad;
};

struct atrium_gpu_syncobj_create {		/* 8 bytes; 'A', 8 */
	uint32_t	out_fd;
	uint32_t	pad;
};

struct atrium_gpu_syncobj_op {			/* 16 bytes; 'A', 9..10 */
	uint64_t	value;
	uint32_t	syncobj_fd;
	uint32_t	pad;
};

struct atrium_gpu_syncobj_wait {		/* 16 bytes; 'A', 11 */
	uint64_t	value;
	uint32_t	syncobj_fd;
	uint32_t	timeout_ms;
};

/* Canonical READ_ONLY spelling + live READONLY compatibility alias. */
#define ATRIUM_GPU_BIND_READ_ONLY	0x1u
#define ATRIUM_GPU_BIND_READONLY	ATRIUM_GPU_BIND_READ_ONLY
#define ATRIUM_GPU_BIND_EXEC		0x4u	/* W^X: only valid with READ_ONLY */

struct atrium_gpu_vm_bind2 {			/* 24 bytes; 'A', 27 */
	uint64_t	va;
	uint32_t	vm_fd;
	uint32_t	bo_fd;
	uint32_t	flags;			/* ATRIUM_GPU_BIND_* */
	uint32_t	pad;			/* must be 0 */
};

struct atrium_gpu_vm_unbind {			/* 16 bytes; 'A', 28 */
	uint32_t	vm_fd;
	uint32_t	bo_fd;
	uint32_t	flags;			/* must be 0 */
	uint32_t	pad;			/* must be 0 */
};

/*
 * Any queue (the RDNA2 module): work a GPU or engine reset dropped fails with
 * EIO if this client's own account caused the reset, and with ECANCELED if it
 * did not. In that case the queue is not lost and takes new work: submit again,
 * with a new syncobj, since a failed one keeps its error.
 */
/* Copy queue operations (QUEUE_FAMILY_COPY = 2; kernel writes SDMA packets). */
#define ATRIUM_GPU_COPY_OP_COPY		1u
#define ATRIUM_GPU_COPY_OP_FILL		2u
#define ATRIUM_GPU_COPY_MAX_OPS		64u
#define ATRIUM_GPU_COPY_MAX_BYTES	(256ull << 20)

struct atrium_gpu_copy_op {			/* 32 bytes */
	uint32_t	op;			/* ATRIUM_GPU_COPY_OP_* */
	uint32_t	value;			/* FILL: dword; COPY: 0 */
	uint64_t	src_va;			/* COPY: source; FILL: 0 */
	uint64_t	dst_va;
	uint64_t	size;			/* bytes, > 0 */
};

#define ATRIUM_GPU_QUEUE_FLAG_USER_MODE		0x1u
#define ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO	0x2u
#define ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING	0x4u	/* requires PREEMPT_WAVE (CWSR) */

#define ATRIUM_GPU_MAX_LONG_RUNNING_PER_JAIL	2u

#define ATRIUM_GPU_PRIORITY_LOW			0u
#define ATRIUM_GPU_PRIORITY_NORMAL		1u
#define ATRIUM_GPU_PRIORITY_HIGH		2u
#define ATRIUM_GPU_PRIORITY_CRITICAL		3u
#define ATRIUM_GPU_PRIORITY_LEVELS		4u

struct atrium_gpu_queue_create {		/* 24 bytes; on vm_fd; 'A', 79 */
	uint32_t	struct_size;
	uint32_t	family_id;
	uint32_t	priority;
	uint32_t	flags;			/* ATRIUM_GPU_QUEUE_FLAG_* */
	int32_t		out_queue_fd;
	uint32_t	_pad;
};

struct atrium_gpu_queue_reset {			/* 8 bytes; on queue_fd; 'A', 80 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
};

#define ATRIUM_GPU_FAULT_READ			0x1u
#define ATRIUM_GPU_FAULT_WRITE			0x2u
#define ATRIUM_GPU_FAULT_EXEC			0x4u

struct atrium_gpu_queue_query_fault {		/* 32 bytes; on queue_fd; 'A', 81 */
	uint32_t	struct_size;
	uint32_t	out_error;		/* ATRIUM_GPU_ERR_* */
	uint64_t	out_seqno;
	uint64_t	out_fault_va;
	uint32_t	out_fault_flags;	/* ATRIUM_GPU_FAULT_* */
	uint32_t	out_engine;		/* ATRIUM_GPU_ENGINE_* */
};

struct atrium_gpu_queue_map2 {			/* 56 bytes; on queue_fd; 'A', 82 */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_ring_offset;
	uint64_t	out_ring_size;
	uint64_t	out_doorbell_offset;
	uint64_t	out_doorbell_size;
	uint64_t	out_wptr_offset;
	uint64_t	out_fence_gpu_va;
};

struct atrium_gpu_syncobj_point {		/* 16 bytes */
	int32_t		syncobj_fd;
	uint32_t	_pad;
	uint64_t	value;
};

#define ATRIUM_GPU_SUBMIT_MAX_DEPS		16u

struct atrium_gpu_queue_submit {		/* 64 bytes; on queue_fd; 'A', 83 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint64_t	blob_va;
	uint64_t	blob_size;		/* bytes, multiple of 4 */
	uint64_t	in_dep_ptr;		/* atrium_gpu_syncobj_point[] */
	uint32_t	in_dep_count;
	uint32_t	deadline_ns;
	uint64_t	out_dep_ptr;		/* atrium_gpu_syncobj_point[] */
	uint32_t	out_dep_count;
	uint32_t	_pad2;
	uint64_t	out_seqno;
};

/* Legacy sched / powergate structs ('A', 25..26). */
struct atrium_gpu_sched {			/* 40 bytes; 'A', 25 */
	uint32_t	op;
	uint32_t	arg;
	uint32_t	ops;
	uint32_t	bytes;
	uint32_t	level;
	uint32_t	energy_uj;
	uint32_t	runs;
	uint32_t	busy_us;
	uint32_t	count;
	uint32_t	deadline_ns;
};

struct atrium_gpu_powergate {			/* 24 bytes; 'A', 26 */
	uint32_t	busy_mask;
	uint32_t	next_busy;
	uint32_t	gate_mask;
	uint32_t	power_before_mw;
	uint32_t	power_after_mw;
	uint32_t	wake_stall_us;
};

/* -------------------------------------------------------------------------- */
/* Quotas, minted clients, BO query/mmap/seal/export ('A', 65..77, 96)        */
/* -------------------------------------------------------------------------- */
struct atrium_gpu_quota {			/* 40 bytes */
	uint64_t	vram_bytes;
	uint64_t	system_bytes;
	uint64_t	va_bytes;
	uint32_t	max_vms;
	uint32_t	max_queues;
	uint32_t	max_syncobjs;
	uint32_t	max_inflight;
};

struct atrium_gpu_limits {			/* 56 bytes (16 + 40); CAP_LIMITS */
	uint64_t	max_blob;
	uint32_t	max_bind_ops;
	uint32_t	max_deps;
	struct atrium_gpu_quota quota;
};

#define ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES	0x1u
#define ATRIUM_GPU_CLIENT_ALLOW_PERF		0x2u
#define ATRIUM_GPU_CLIENT_OWNER_UID		0x4u
#define ATRIUM_GPU_CLIENT_COMPOSITOR		0x8u

struct atrium_gpu_client_open {			/* 64 bytes; on control_fd; 'A', 65 */
	uint32_t	struct_size;
	uint32_t	flags;			/* ATRIUM_GPU_CLIENT_* */
	int32_t		jail_id;
	uint32_t	sched_weight;
	struct atrium_gpu_quota quota;
	int32_t		out_device_fd;
	uint32_t	owner_uid;
};

struct atrium_gpu_set_quota {			/* 48 bytes; on control_fd; 'A', 66 */
	uint32_t	struct_size;
	int32_t		jail_id;
	struct atrium_gpu_quota quota;
};

struct atrium_gpu_query_usage {			/* 88 bytes; 'A', 67 */
	uint32_t	struct_size;
	int32_t		jail_id;
	struct atrium_gpu_quota out_used;
	struct atrium_gpu_quota out_limit;
};

struct atrium_gpu_bo_mmap_info {		/* 24 bytes; on bo_fd; 'A', 71 */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_offset;
	uint64_t	out_size;
};

#define ATRIUM_GPU_BOQ_SEALED			0x1u
#define ATRIUM_GPU_BOQ_LOST			0x2u
#define ATRIUM_GPU_BOQ_SCANOUT			0x4u
#define ATRIUM_GPU_BOQ_CPU_ACCESS		0x8u
#define ATRIUM_GPU_BOQ_IMPORTED			0x10u

struct atrium_gpu_bo_query {			/* 24 bytes; on bo_fd; 'A', 72 */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_size;
	uint32_t	out_heap_index;
	uint32_t	out_flags;		/* ATRIUM_GPU_BOQ_* */
};

struct atrium_gpu_bo_seal {			/* 24 bytes; on bo_fd; 'A', 75 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		wait_syncobj_fd;	/* -1 = seal now */
	uint32_t	_pad;
	uint64_t	wait_value;
};

struct atrium_gpu_bo_export_share {		/* 16 bytes; on bo_fd; 'A', 76 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		out_share_fd;
	uint32_t	_pad;
};

struct atrium_gpu_bo_import_share {		/* 16 bytes; on device_fd; 'A', 77 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		share_fd;
	int32_t		out_bo_fd;
};

struct atrium_gpu_bo_export_map {		/* 16 bytes; on bo_fd; 'A', 96 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		out_map_fd;
	uint32_t	_pad;
};

/* -------------------------------------------------------------------------- */
/* Telemetry & clock calibration ('A', 88..89; v3 normative)                  */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_THERMAL_NOMINAL		0u
#define ATRIUM_GPU_THERMAL_WARM			1u
#define ATRIUM_GPU_THERMAL_THROTTLING		2u
#define ATRIUM_GPU_THERMAL_CRITICAL		3u

#define ATRIUM_GPU_THROTTLE_THERMAL		0x1u
#define ATRIUM_GPU_THROTTLE_POWER		0x2u
#define ATRIUM_GPU_THROTTLE_CURRENT		0x4u
#define ATRIUM_GPU_THROTTLE_OTHER		0x8u

struct atrium_gpu_telemetry_v3 {		/* 48 bytes; 'A', 88 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint64_t	out_sample_ns;		/* CLOCK_MONOTONIC of cached SMU sample */
	uint64_t	out_busy_ns;		/* app fd: own jail (1 Hz); ctl: device */
	uint32_t	out_thermal_tier;	/* ATRIUM_GPU_THERMAL_* */
	uint32_t	out_throttle_mask;	/* control_fd / ALLOW_PERF only */
	uint32_t	out_gfx_mhz;		/* control_fd / ALLOW_PERF only */
	uint32_t	out_mem_mhz;		/* control_fd / ALLOW_PERF only */
	uint32_t	out_power_mw;		/* control_fd / ALLOW_PERF only */
	uint32_t	out_temp_edge_mc;	/* milli-Celsius; control_fd / ALLOW_PERF */
};

struct atrium_gpu_clock_calibrate {		/* 32 bytes; 'A', 89 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint64_t	out_gpu_timestamp;	/* always-on GPU refclk tick */
	uint64_t	out_cpu_ns;		/* CLOCK_MONOTONIC midpoint */
	uint64_t	out_max_deviation_ns;	/* bracket half-width */
};

/* -------------------------------------------------------------------------- */
/* Control-plane scheduler, responsiveness lease, eviction & usage ('A',91..99)*/
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_SCHED_SET_WEIGHT		1u
#define ATRIUM_GPU_SCHED_SET_PRIORITY		2u
#define ATRIUM_GPU_SCHED_DEADLINE_WINDOW	3u
#define ATRIUM_GPU_SCHED_WATCHDOG		4u
#define ATRIUM_GPU_SCHED_RESET_BUDGET		5u

struct atrium_gpu_sched_ctl {			/* 24 bytes; 'A', 91 */
	uint32_t	struct_size;
	uint32_t	op;
	int32_t		target_fd;
	uint32_t	_pad;
	uint64_t	value;
};

#define ATRIUM_GPU_RESP_LEASE_MIN_MS		5000u
#define ATRIUM_GPU_RESP_LEASE_MAX_MS		10000u
#define ATRIUM_GPU_RESP_LEASE_RELEASE		0x1u

struct atrium_gpu_resp_lease {			/* 16 bytes; 'A', 94 */
	uint32_t	struct_size;
	uint32_t	flags;
	uint32_t	ttl_ms;
	uint32_t	_pad;
};

struct atrium_gpu_vram_evict {			/* 32 bytes; 'A', 95 */
	uint32_t	struct_size;
	uint32_t	max_priority;
	uint64_t	target_bytes;
	uint64_t	out_freed_bytes;
	uint32_t	out_evicted_bos;
	uint32_t	out_suspended_queues;
};

#define ATRIUM_GPU_SCHED_JAIL_RELEASE		0x1u
#define ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED	0x2u

struct atrium_gpu_sched_jail {			/* 24 bytes; 'A', 97 */
	uint32_t	struct_size;
	uint32_t	flags;
	int32_t		jail_id;
	uint32_t	priority;		/* LOW..HIGH (never CRITICAL) */
	uint32_t	weight;			/* 1..=10000 (0 = default) */
	uint32_t	ttl_ms;			/* 5000..=10000 when applying */
};

#define ATRIUM_GPU_ENUM_USAGE_MAX		256u

struct atrium_gpu_usage_entry {			/* 56 bytes */
	int32_t		jail_id;
	uint32_t	owner_uid;
	uint64_t	vram_bytes;
	uint64_t	system_bytes;
	uint64_t	pinned_bytes;
	uint64_t	reclaimable_bytes;
	uint32_t	active_queues;
	uint32_t	_pad;
	uint64_t	ban_until_monotonic_ns;
};

struct atrium_gpu_enum_usage {			/* 24 bytes; 'A', 98 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint64_t	entries_ptr;
	uint32_t	capacity;		/* <= 256 */
	uint32_t	out_count;
};

struct atrium_gpu_vram_evict_jail {		/* 40 bytes; 'A', 99 */
	uint32_t	struct_size;
	uint32_t	max_priority;
	uint64_t	target_bytes;
	uint64_t	out_freed_bytes;
	uint32_t	out_evicted_bos;
	uint32_t	out_suspended_queues;
	int32_t		target_jail;		/* -1 = all eligible; >= 0 = one jail */
	uint32_t	_pad2;
};

/* -------------------------------------------------------------------------- */
/* Typed VCN video decode/encode submission ('A', 101; v3 normative)          */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_VCN_MAX_REFS			16u
#define ATRIUM_GPU_VCN_MAX_PARAMS_BYTES		(16u * 1024u)

struct atrium_gpu_vcn_enc_feedback {		/* 16 bytes */
	uint32_t	status;			/* 0 = ok, non-zero = encoder error */
	uint32_t	encoded_bytes;
	uint64_t	reserved;
};

struct atrium_gpu_vcn_submit {			/* 120 bytes; on VCN queue_fd; 'A', 101 */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint32_t	codec;			/* ATRIUM_GPU_VCN_CODEC_* */
	uint32_t	profile;		/* codec-specific profile enum */
	uint32_t	width;			/* 16..=max_width */
	uint32_t	height;			/* 16..=max_height */
	int32_t		bitstream_bo_fd;
	uint32_t	bitstream_offset;
	uint32_t	bitstream_size;
	int32_t		surface_bo_fd;
	uint32_t	surface_luma_offset;
	uint32_t	surface_chroma_offset;
	uint32_t	surface_pitch;
	uint32_t	ref_count;		/* <= 16 */
	uint64_t	ref_bo_fds_ptr;		/* int32_t[ref_count] */
	uint64_t	params_ptr;		/* copied ONCE by kernel (<= 16 KiB) */
	uint32_t	params_size;
	int32_t		feedback_bo_fd;		/* VIDEO_ENC: writable BO; VIDEO_DEC: -1 */
	uint32_t	feedback_offset;	/* 8-byte aligned; 0 on VIDEO_DEC */
	int32_t		in_fence_fd;		/* syncobj_fd or -1 */
	int32_t		out_fence_fd;		/* syncobj_fd or -1 */
	uint32_t	_pad;			/* must be 0 */
	uint64_t	in_fence_value;
	uint64_t	out_fence_value;
	uint64_t	out_seqno;
};

/* -------------------------------------------------------------------------- */
/* Ioctl numbers: group 'A'                                                   */
/* -------------------------------------------------------------------------- */
#define ATRIUM_GPU_IOC_BO_ALLOC		_IOWR('A', 0, struct atrium_gpu_bo_alloc)
#define ATRIUM_GPU_IOC_BO_WRITE		_IOW('A', 1, struct atrium_gpu_bo_xfer)
#define ATRIUM_GPU_IOC_BO_READ		_IOW('A', 2, struct atrium_gpu_bo_xfer)
/* 'A', 3..5, 7 retired/reserved */
#define ATRIUM_GPU_IOC_GET_IRQS		_IOR('A', 6, struct atrium_gpu_irqs)
#define ATRIUM_GPU_IOC_SYNCOBJ_CREATE	_IOWR('A', 8, struct atrium_gpu_syncobj_create)
#define ATRIUM_GPU_IOC_SYNCOBJ_SIGNAL	_IOW('A', 9, struct atrium_gpu_syncobj_op)
#define ATRIUM_GPU_IOC_SYNCOBJ_QUERY	_IOWR('A', 10, struct atrium_gpu_syncobj_op)
#define ATRIUM_GPU_IOC_SYNCOBJ_WAIT	_IOW('A', 11, struct atrium_gpu_syncobj_wait)
#define ATRIUM_GPU_IOC_VM_CREATE	_IOWR('A', 12, struct atrium_gpu_vm_create)
#define ATRIUM_GPU_IOC_VM_BIND		_IOWR('A', 13, struct atrium_gpu_vm_bind)
#define ATRIUM_GPU_IOC_QUEUE_MAP	_IOWR('A', 14, struct atrium_gpu_queue_map)
#define ATRIUM_GPU_IOC_QUERY_CAPS	_IOWR('A', 15, struct atrium_gpu_caps_query)
#define ATRIUM_GPU_IOC_GPU_RESET	_IO('A', 16)
/* 'A', 17..24 retired (moved to /dev/atrium-display<N>) */
#define ATRIUM_GPU_IOC_SCHED		_IOWR('A', 25, struct atrium_gpu_sched)
#define ATRIUM_GPU_IOC_POWERGATE	_IOWR('A', 26, struct atrium_gpu_powergate)
#define ATRIUM_GPU_IOC_VM_BIND2		_IOWR('A', 27, struct atrium_gpu_vm_bind2)
#define ATRIUM_GPU_IOC_VM_UNBIND	_IOW('A', 28, struct atrium_gpu_vm_unbind)

#define ATRIUM_GPU_IOC_CLIENT_OPEN	_IOWR('A', 65, struct atrium_gpu_client_open)
#define ATRIUM_GPU_IOC_SET_QUOTA	_IOW('A', 66, struct atrium_gpu_set_quota)
#define ATRIUM_GPU_IOC_QUERY_USAGE	_IOWR('A', 67, struct atrium_gpu_query_usage)
#define ATRIUM_GPU_IOC_BO_MMAP_INFO	_IOWR('A', 71, struct atrium_gpu_bo_mmap_info)
#define ATRIUM_GPU_IOC_BO_QUERY		_IOWR('A', 72, struct atrium_gpu_bo_query)
#define ATRIUM_GPU_IOC_BO_SEAL		_IOW('A', 75, struct atrium_gpu_bo_seal)
#define ATRIUM_GPU_IOC_BO_EXPORT_SHARE	_IOWR('A', 76, struct atrium_gpu_bo_export_share)
#define ATRIUM_GPU_IOC_BO_IMPORT_SHARE	_IOWR('A', 77, struct atrium_gpu_bo_import_share)
#define ATRIUM_GPU_IOC_QUEUE_CREATE	_IOWR('A', 79, struct atrium_gpu_queue_create)
#define ATRIUM_GPU_IOC_QUEUE_RESET	_IOW('A', 80, struct atrium_gpu_queue_reset)
#define ATRIUM_GPU_IOC_QUEUE_QUERY_FAULT _IOWR('A', 81, struct atrium_gpu_queue_query_fault)
#define ATRIUM_GPU_IOC_QUEUE_MAP2	_IOWR('A', 82, struct atrium_gpu_queue_map2)
#define ATRIUM_GPU_IOC_QUEUE_SUBMIT	_IOWR('A', 83, struct atrium_gpu_queue_submit)
#define ATRIUM_GPU_IOC_QUERY_TELEMETRY	_IOWR('A', 88, struct atrium_gpu_telemetry_v3)
#define ATRIUM_GPU_IOC_CLOCK_CALIBRATE	_IOWR('A', 89, struct atrium_gpu_clock_calibrate)
#define ATRIUM_GPU_IOC_SCHED_V2		_IOW('A', 91, struct atrium_gpu_sched_ctl)
#define ATRIUM_GPU_IOC_RESP_LEASE	_IOW('A', 94, struct atrium_gpu_resp_lease)
#define ATRIUM_GPU_IOC_VRAM_EVICT	_IOWR('A', 95, struct atrium_gpu_vram_evict)
#define ATRIUM_GPU_IOC_BO_EXPORT_MAP	_IOWR('A', 96, struct atrium_gpu_bo_export_map)
#define ATRIUM_GPU_IOC_SCHED_JAIL	_IOW('A', 97, struct atrium_gpu_sched_jail)
#define ATRIUM_GPU_IOC_ENUM_USAGE	_IOWR('A', 98, struct atrium_gpu_enum_usage)
#define ATRIUM_GPU_IOC_VRAM_EVICT_JAIL	_IOWR('A', 99, struct atrium_gpu_vram_evict_jail)
#define ATRIUM_GPU_IOC_QUERY_CAPS_V3	_IOWR('A', 100, struct atrium_gpu_caps_query_v3)
#define ATRIUM_GPU_IOC_VCN_SUBMIT	_IOWR('A', 101, struct atrium_gpu_vcn_submit)

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct atrium_gpu_caps_query) == 16, "caps_query size");
_Static_assert(sizeof(struct atrium_gpu_caps_query_v3) == 24, "caps_query_v3 size");
_Static_assert(sizeof(struct atrium_gpu_cap_record) == 8, "cap_record size");
_Static_assert(sizeof(struct atrium_gpu_isa_info) == 32, "isa_info size");
_Static_assert(sizeof(struct atrium_gpu_cap_address_space) == 24, "address_space size");
_Static_assert(sizeof(struct atrium_gpu_heap_info) == 16, "heap_info size");
_Static_assert(sizeof(struct atrium_gpu_queue_family_info) == 16, "queue_family_info size");
_Static_assert(sizeof(struct atrium_gpu_clock_info) == 16, "clock_info size");
_Static_assert(sizeof(struct atrium_gpu_preemption_info) == 16, "preemption_info size");
_Static_assert(sizeof(struct atrium_gpu_cap_hw_compute) == 32, "cap_hw_compute size");
_Static_assert(sizeof(struct atrium_gpu_vcn_codec_info) == 16, "vcn_codec_info size");
_Static_assert(sizeof(struct atrium_gpu_copy_op) == 32, "copy_op size");
_Static_assert(sizeof(struct atrium_gpu_queue_create) == 24, "queue_create size");
_Static_assert(sizeof(struct atrium_gpu_queue_reset) == 8, "queue_reset size");
_Static_assert(sizeof(struct atrium_gpu_queue_query_fault) == 32, "queue_query_fault size");
_Static_assert(sizeof(struct atrium_gpu_queue_map2) == 56, "queue_map2 size");
_Static_assert(sizeof(struct atrium_gpu_queue_submit) == 64, "queue_submit size");
_Static_assert(sizeof(struct atrium_gpu_quota) == 40, "quota size");
_Static_assert(sizeof(struct atrium_gpu_limits) == 56, "limits size");
_Static_assert(sizeof(struct atrium_gpu_client_open) == 64, "client_open size");
_Static_assert(sizeof(struct atrium_gpu_set_quota) == 48, "set_quota size");
_Static_assert(sizeof(struct atrium_gpu_query_usage) == 88, "query_usage size");
_Static_assert(sizeof(struct atrium_gpu_bo_seal) == 24, "bo_seal size");
_Static_assert(sizeof(struct atrium_gpu_bo_export_share) == 16, "bo_export_share size");
_Static_assert(sizeof(struct atrium_gpu_bo_import_share) == 16, "bo_import_share size");
_Static_assert(sizeof(struct atrium_gpu_bo_export_map) == 16, "bo_export_map size");
_Static_assert(sizeof(struct atrium_gpu_telemetry_v3) == 48, "telemetry_v3 size");
_Static_assert(sizeof(struct atrium_gpu_clock_calibrate) == 32, "clock_calibrate size");
_Static_assert(sizeof(struct atrium_gpu_sched_ctl) == 24, "sched_ctl size");
_Static_assert(sizeof(struct atrium_gpu_resp_lease) == 16, "resp_lease size");
_Static_assert(sizeof(struct atrium_gpu_vram_evict) == 32, "vram_evict size");
_Static_assert(sizeof(struct atrium_gpu_sched_jail) == 24, "sched_jail size");
_Static_assert(sizeof(struct atrium_gpu_usage_entry) == 56, "usage_entry size");
_Static_assert(sizeof(struct atrium_gpu_enum_usage) == 24, "enum_usage size");
_Static_assert(sizeof(struct atrium_gpu_vram_evict_jail) == 40, "vram_evict_jail size");
_Static_assert(sizeof(struct atrium_gpu_vcn_enc_feedback) == 16, "vcn_enc_feedback size");
_Static_assert(sizeof(struct atrium_gpu_vcn_submit) == 120, "vcn_submit size");
#endif

#endif /* _ATRIUM_GPU_ABI_V3_H_ */
