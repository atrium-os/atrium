/*
 * atrium-gpu-amd — public userspace ABI for /dev/atrium-gpu0.
 *
 * Shared verbatim between the kernel driver and userspace (the Rust/C
 * user-mode driver, and the in-tree test). This is the kernel/userspace
 * boundary: a tiny buffer-object + submit interface. Userspace allocates BOs
 * (each gets a GPU-VA the kernel mapped into GPUVM), fills them (a PM4 command
 * ring, compute inputs), and submits a ring on an engine; the kernel programs
 * the queue + rings the doorbell. PM4 contents are built in userspace — the
 * kernel only owns the privileged MMIO (queue map, doorbell, compute state).
 *
 * Struct layout rule: 64-bit fields first, then 32-bit, with explicit pad to a
 * multiple of 8 — so the ABI is identical for 32- and 64-bit userspace and has
 * no implementation-defined padding.
 */
#ifndef _ATRIUM_GPU_AMD_ABI_H_
#define _ATRIUM_GPU_AMD_ABI_H_

#include <sys/ioccom.h>
#include <sys/types.h>

/* Engines a ring can be submitted on (mirrors the model's gfx vs compute path). */
#define ATRIUM_GPU_ENGINE_GFX		0	/* CP_RB0 graphics ring (queue 0) */
#define ATRIUM_GPU_ENGINE_COMPUTE	1	/* MEC HQD compute queue (queue 1) */
#define ATRIUM_GPU_ENGINE_COPY		3	/* SDMA; gpu_abi_v2.h's value */

/*
 * Device discovery (ABI-v2 §5.1): QUERY_CAPS fills a user buffer with a
 * sequence of TLV records so userspace can skip caps it does not know. Old
 * userspace walks past unrecognized cap_ids; new caps are appended over time.
 */
struct atrium_gpu_caps_query {
	uint64_t	caps_ptr;	/* in: user buffer to fill */
	uint64_t	caps_size;	/* in: buffer bytes; out: bytes needed */
};

struct atrium_gpu_cap_record {
	uint32_t	cap_id;		/* ATRIUM_GPU_CAP_* */
	uint32_t	cap_size;	/* bytes of cap_data that follow */
	/* uint8_t cap_data[cap_size]; then padded to a 4-byte boundary */
};

/*
 * Cap ids follow include/atrium/gpu_abi_v2.h, which is normative (ABI rev 4;
 * before it HEAPS was 5 and ADDRESS_SPACE 4). Ids from 0x100 are this
 * driver's own and transitional: FEATURES_V1 goes once QUEUE_FAMILIES and
 * SUBMIT_FEATURES are emitted.
 */
#define ATRIUM_GPU_CAP_ABI_VERSION	1	/* data: u32 major, u32 minor */
#define ATRIUM_GPU_CAP_VENDOR		2	/* data: NUL-terminated string */
#define ATRIUM_GPU_CAP_HEAPS		3	/* data: struct atrium_gpu_heap_info[] */
#define ATRIUM_GPU_CAP_QUEUE_FAMILIES	4	/* data: struct atrium_gpu_queue_family_info[] */
#define ATRIUM_GPU_CAP_ADDRESS_SPACE	5	/* data: struct atrium_gpu_cap_address_space */
#define ATRIUM_GPU_CAP_BIND_FEATURES	9	/* data: u64 ATRIUM_GPU_BIND_FEAT_* */
#define ATRIUM_GPU_CAP_ISA		18	/* data: struct atrium_gpu_isa_info */
#define ATRIUM_GPU_CAP_FEATURES_V1	0x100	/* data: u32 ATRIUM_GPU_FEAT_* bitmap */

#define ATRIUM_GPU_BIND_FEAT_SPARSE	0x1u
#define ATRIUM_GPU_BIND_FEAT_READ_ONLY	0x2u	/* VM_BIND2 + BIND_READONLY */
#define ATRIUM_GPU_BIND_FEAT_EXEC	0x4u	/* 2.3: BIND_EXEC honoured (GPU W^X) */
#define ATRIUM_GPU_BIND_FEAT_UNBIND	0x8u	/* VM_UNBIND */
#define ATRIUM_GPU_BIND_FEAT_DCC	0x10u	/* GFX12 inline DCC (BO_DCC -> PTE.D) */

/*
 * ISA — which instruction set the device runs, so userspace picks its
 * compiler backend and packet builder from this instead of the vendor
 * string. family is ATRIUM_GPU_ISA_*; revision the architecture's own
 * number (0x1201 for gfx1201); name the same as text, NUL padded.
 */
#define ATRIUM_GPU_ISA_AMD_RDNA4	1
#define ATRIUM_GPU_ISA_AMD_RDNA3	2
#define ATRIUM_GPU_ISA_INTEL_XE2	3
#define ATRIUM_GPU_ISA_AMD_RDNA2	4	/* gfx1036: revision 0x1036 */
struct atrium_gpu_isa_info {
	uint32_t	family;
	uint32_t	revision;
	char		name[24];
};

/*
 * ADDRESS_SPACE — the per-VM GPU virtual-address window a BO can be bound into,
 * so userspace sizes allocations to it instead of discovering the limit by
 * ENOSPC. va_base..va_base+va_size is biddable; bind VAs are va_align-aligned.
 */
struct atrium_gpu_cap_address_space {
	uint64_t	va_base;
	uint64_t	va_size;
	uint64_t	va_align;
};

/* HEAPS — one record per memory pool the device exposes. */
#define ATRIUM_GPU_HEAP_DEVICE	0	/* device-local VRAM */
#define ATRIUM_GPU_HEAP_SYSTEM	1	/* host/System (GTT) memory */
struct atrium_gpu_heap_info {
	uint32_t	kind;	/* ATRIUM_GPU_HEAP_* */
	uint32_t	flags;	/* reserved (0) */
	uint64_t	size;	/* bytes; 0 = host-bounded (System) */
};

#define ATRIUM_GPU_QFAM_USER_MODE	0x1u	/* supports QUEUE_FLAG_USER_MODE */
#define ATRIUM_GPU_QFAM_TIMESTAMPS	0x2u
#define ATRIUM_GPU_QFAM_PREEMPT_MID	0x4u	/* mid-command preemption */

struct atrium_gpu_queue_family_info {
	uint32_t	family_id;	/* ATRIUM_GPU_QUEUE_FAMILY_* */
	uint32_t	engine;		/* ATRIUM_GPU_ENGINE_* */
	uint32_t	flags;		/* ATRIUM_GPU_QFAM_* */
	uint32_t	priority_levels;
};

#define ATRIUM_GPU_FEAT_GRAPHICS	(1u << 0)
#define ATRIUM_GPU_FEAT_COMPUTE		(1u << 1)
#define ATRIUM_GPU_FEAT_USER_QUEUES	(1u << 2)	/* mmap'd doorbell submit */
#define ATRIUM_GPU_FEAT_SYNCOBJ		(1u << 3)	/* kqueue-able timeline */
#define ATRIUM_GPU_FEAT_VM_BIND		(1u << 4)	/* bind apart from submit */
/*
 * A minted client's hang or fault is contained to it: a GPU reset its work
 * causes is charged to its jail (no new queue or mint for a while) and never
 * counts toward the driver giving the device up. Other clients still lose
 * work that had not landed when the reset ran. A broker should mint for
 * apps only where this is set.
 */
#define ATRIUM_GPU_FEAT_RESET_CHARGED	(1u << 5)
/*
 * Every CLIENT_OPEN for one jail_id shares one account: the quota bounds
 * the app, not each descriptor.
 */
#define ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL (1u << 6)
/*
 * GPU caches cannot carry data between clients, or between the CPU and a
 * client: the kernel invalidates the shared caches before every client IB
 * on every queue (copy queues included) and writes them back and
 * invalidates them before a client page goes back to the system, and pages
 * the kernel writes for the GPU to read are mapped uncached.
 */
#define ATRIUM_GPU_FEAT_CACHE_ISOLATED	(1u << 7)

/* Create a per-process GPU address space; the kernel returns it as an fd. */
struct atrium_gpu_vm_create {
	uint32_t	out_fd;		/* out: the vm fd */
	uint32_t	pad;
};

/*
 * Allocate a buffer object: just memory, not yet in any address space (ABI-v2
 * principle 4 — bind apart from submit). Returned as a file descriptor; map it
 * into a VM with VM_BIND before the GPU can reach it.
 */
struct atrium_gpu_bo_alloc {
	uint64_t	size;		/* in:  bytes */
	uint32_t	bo_fd;		/* out: file descriptor naming this BO */
	uint32_t	flags;		/* in:  ATRIUM_GPU_BO_* placement */
};
#define ATRIUM_GPU_BO_VRAM	0x1	/* place in device VRAM (else System/GTT).
					 * Without CPU_ACCESS VRAM BOs are GPU-only
					 * — populate via GPU copy from System, and
					 * re-upload after a GPU reset (reset loses
					 * VRAM). */
#define ATRIUM_GPU_BO_CPU_ACCESS 0x2u	/* request CPU mmap access (required on
					 * VRAM BOs to mmap through BAR0). */
#define ATRIUM_GPU_BO_DCC	0x4u	/* GFX12 inline DCC: VRAM-only, non-CPU
					 * accessible, 256 KiB aligned, sets PTE.D. */
#define ATRIUM_GPU_BO_EXPORTABLE 0x8u	/* may be exported (BO_EXPORT_SHARE,
					 * BO_EXPORT_MAP). Fixed at allocation:
					 * no BO gains it later, so memory an
					 * executor trusts (IBs, rings, code)
					 * is allocated without it and can
					 * never leave it. System pages only. */

/*
 * 'A',27 (BO_EXPORT_SCANOUT) is retired (GPU ABI v2.1 §7): it turned a BO into a
 * raw {vram_offset, size} that any display opener could then scan out. A
 * display commit now names the BO by its fd (include/atrium/display_abi_v2.h)
 * and the display module resolves it itself.
 */

/* Map a BO into a VM at a GPU virtual address (0 = let the kernel pick one). */
struct atrium_gpu_vm_bind {
	uint64_t	va;		/* in: GPU-VA (0 = auto); out: actual VA */
	uint32_t	vm_fd;		/* in: address space to map into */
	uint32_t	bo_fd;		/* in: buffer object to map */
};

/*
 * Set up a user-mode queue: the kernel programs the queue onto `ring_fd` under
 * `vm_fd`'s context (the privileged part) and returns the doorbell. Userspace
 * then mmap()s the device fd at doorbell_mmap_offset and rings the doorbell
 * directly (write the dword write-pointer at doorbell_word_offset) — no submit
 * ioctl on the hot path. The doorbell page is the capability (ABI-v2 §5.9).
 */
struct atrium_gpu_queue_map {
	uint64_t	doorbell_mmap_offset;	/* out: mmap() offset on the dev fd */
	uint64_t	doorbell_size;		/* out: bytes to mmap (one page) */
	uint32_t	doorbell_word_offset;	/* out: this queue's doorbell offset */
	uint32_t	vm_fd;			/* in: address space */
	uint32_t	ring_fd;		/* in: BO holding the ring */
	uint32_t	engine;			/* in: ATRIUM_GPU_ENGINE_* */
};

/* Copy a byte range between userspace and a BO (write = into BO, read = out). */
struct atrium_gpu_bo_xfer {
	uint64_t	offset;		/* in: byte offset within the BO */
	uint64_t	len;		/* in: byte count */
	uint64_t	user_ptr;	/* in: userspace buffer (cast of void *) */
	uint32_t	bo_fd;		/* in: which BO */
	uint32_t	pad;
};

/* Query interrupt state: how many completions the ISR has serviced. */
struct atrium_gpu_irqs {
	uint64_t	count;		/* out: interrupts serviced so far */
	uint32_t	msix_enabled;	/* out: 1 = interrupt mode (MSI-X, or MSI
					 * on silicon), 0 = poll mode */
	uint32_t	pad;
};

/* Create a timeline syncobj; the kernel returns it as a (kqueue-able) fd. */
struct atrium_gpu_syncobj_create {
	uint32_t	out_fd;		/* out: the syncobj fd */
	uint32_t	pad;
};

/* Host-side signal (set counter) or query (read counter) of a syncobj. */
struct atrium_gpu_syncobj_op {
	uint64_t	value;		/* signal: in (set to); query: out (current) */
	uint32_t	syncobj_fd;	/* in: which syncobj */
	uint32_t	pad;
};

/* Block until a syncobj's counter reaches `value`, or time out. */
struct atrium_gpu_syncobj_wait {
	uint64_t	value;		/* in: wait until counter >= value */
	uint32_t	syncobj_fd;	/* in: which syncobj */
	uint32_t	timeout_ms;	/* in: max wait (0 = check once) */
};

/*
 * VM_BIND with flags (ABI rev 3). READONLY maps the BO without write access in
 * that VM: a GPU store to it is a VM fault. The broker maps an app's code and
 * constants this way (F6, docs/spec/gpu-app-path-f6.md). VM_BIND is VM_BIND2
 * with no flags.
 */
struct atrium_gpu_vm_bind2 {
	uint64_t	va;		/* in: GPU-VA (0 = auto); out: actual VA */
	uint32_t	vm_fd;
	uint32_t	bo_fd;
	uint32_t	flags;		/* ATRIUM_GPU_BIND_* */
	uint32_t	pad;		/* must be 0 */
};
#define ATRIUM_GPU_BIND_READONLY	0x1
/* 2.3 (ABI v2 §5.4, GPU W^X): executable PTEs, only together with READONLY
 * (EINVAL otherwise). Shader code is bound READONLY|EXEC; data never gets
 * X. Silicon enforces it while isolation.gpu_wx has bit 1; gpusim has no X bit. */
#define ATRIUM_GPU_BIND_EXEC		0x4

/*
 * VM_UNBIND: take a BO's mapping out of one VM (on the device fd, like
 * VM_BIND). Its PTEs there are cleared and the TLB flushed at once, its VA
 * range is free for the next bind, and the binding's reference on the VM is
 * dropped, so a long-lived shared BO no longer keeps every VM it was ever
 * bound into alive. Work still queued under that VM that touches the range
 * faults in that VM only. The BO itself lives on: if that work may still be
 * using its pages when the BO's last fd closes, the free waits for it as for
 * a bound BO. ENOENT if the BO is not bound in that VM.
 */
struct atrium_gpu_vm_unbind {
	uint32_t	vm_fd;
	uint32_t	bo_fd;
	uint32_t	flags;		/* must be 0 */
	uint32_t	pad;		/* must be 0 */
};

/*
 * Queue fds (GPU ABI v2 §5.5, §5.7; stage 5c-2b). Layouts and numbers are
 * v2's (include/atrium/gpu_abi_v2.h: atrium_gpu_queue_create, and
 * atrium_gpu_submit, here named atrium_gpu_queue_submit after the retired
 * v1 SUBMIT, 'A',4, which held the name).
 *
 * QUEUE_CREATE is an ioctl on a VM fd: a queue that runs in that VM, as a
 * new fd holding a reference on the VM. family_id 0 is compute (the only
 * family on silicon so far; gpusim also has 1, gfx); priority 0 only; flags
 * 0 or USER_MODE (below, silicon only: gpusim refuses it, EOPNOTSUPP). On
 * gpusim a queue fd's work runs on the shared engine queue, in its VM.
 * The fd is the right to submit: it passes over SCM_RIGHTS, and its
 * last close takes the queue off the GPU, cancelling (ECANCELED) what has
 * not completed.
 *
 * QUEUE_SUBMIT is an ioctl on the queue fd: run blob_size bytes of PM4 at
 * blob_va (in the queue's VM) as one indirect buffer; on completion signal
 * the out dependency (at most one in 5c-2b; in_dep_count must be 0).
 * out_seqno is the submit's number on this queue, from 1.
 *
 * USER_MODE (5c-2b step 3; interim: PRIV_DRIVER only): the client writes
 * the ring itself, so the holder is its own packet writer. It is only for a
 * trusted renderer's own path (frescod's GPU renderer, aqueduct-gpu-host),
 * never minted for an app or a per-client renderer (2026-11-13). QUEUE_MAP2 on the queue fd gives the mmap(queue_fd)
 * layout: the ring (PM4, ring_size bytes; the CP fetches it read-only),
 * the writeback page and the queue's own doorbell page. Map MAP_SHARED,
 * read-write; never executable. The writeback page, from wptr_offset - 8:
 *   +0x00  rptr report: the CP's fetch position, dwords into the ring
 *   +0x08  wptr (client): 64 bits, dwords written since creation
 *   +0x10  fence: what the client's RELEASE_MEMs write, at fence_gpu_va
 *   +0x18  emitted (client): the last fence value it put on the ring
 * To submit: write packets, then emitted, then wptr, then the wptr (64
 * bits) at doorbell_offset. A job is done when the fence reaches its
 * value. QUEUE_SUBMIT is refused (EOPNOTSUPP). A lost queue (fault, or
 * hang: the fence short of emitted or the rptr short of the wptr, neither
 * moving for hang_ms) is taken off the GPU: QUEUE_MAP2 then fails with EIO and a page not yet touched
 * faults (SIGBUS). The last close takes every mapping back, so the next
 * touch is SIGBUS.
 */
#define ATRIUM_GPU_QUEUE_FAMILY_COMPUTE	0u
/* gpusim only (its rasterizer runs on the GFX engine); silicon: EINVAL. */
#define ATRIUM_GPU_QUEUE_FAMILY_GFX	1u
/*
 * Copy queues (the RDNA2 module; listed in QUERY_CAPS' queue families only
 * where the device has one to offer, e.g. a GPU with VRAM to upload into).
 * The client never writes engine commands: a copy queue's QUEUE_SUBMIT
 * takes blob_va as a user pointer to blob_size / 32 atrium_gpu_copy_op
 * records (CPU memory, read by the kernel, at most ATRIUM_GPU_COPY_MAX_OPS
 * and ATRIUM_GPU_COPY_MAX_BYTES in all), and the kernel writes the SDMA
 * packets. Every address is a GPU-VA of the queue's VM, inside the VM's
 * address space; FILL writes `value` as dwords (dst_va and size multiples
 * of 4). The ops run in order; the out dependency is signalled after the
 * last. A copy that faults fails with EIO.
 */
#define ATRIUM_GPU_QUEUE_FAMILY_COPY	2u
#define ATRIUM_GPU_COPY_OP_COPY		1u
#define ATRIUM_GPU_COPY_OP_FILL		2u
#define ATRIUM_GPU_COPY_MAX_OPS		64u
#define ATRIUM_GPU_COPY_MAX_BYTES	(256ull << 20)
struct atrium_gpu_copy_op {
	uint32_t	op;		/* ATRIUM_GPU_COPY_OP_* */
	uint32_t	value;		/* FILL: the dword; COPY: 0 */
	uint64_t	src_va;		/* COPY: source; FILL: 0 */
	uint64_t	dst_va;
	uint64_t	size;		/* bytes, > 0 */
};
#define ATRIUM_GPU_QUEUE_FLAG_USER_MODE	0x1u
#define ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO 0x2u
#define ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING  0x4u

/*
 * Four-tier GPU queue priority classes (docs/spec/game-mode.md §6.1).
 * Legacy callers passing priority=0 without EXPLICIT_PRIO default to NORMAL
 * (1) so existing queues are unaffected. HIGH and CRITICAL require a
 * control-plane / privileged fd (refused with EPERM on client fds).
 */
#define ATRIUM_GPU_PRIORITY_LOW		0u
#define ATRIUM_GPU_PRIORITY_NORMAL	1u
#define ATRIUM_GPU_PRIORITY_HIGH	2u
#define ATRIUM_GPU_PRIORITY_CRITICAL	3u
#define ATRIUM_GPU_PRIORITY_LEVELS	4u

struct atrium_gpu_queue_create {	/* on vm_fd */
	uint32_t	struct_size;
	uint32_t	family_id;
	uint32_t	priority;
	uint32_t	flags;
	int32_t		out_queue_fd;
	uint32_t	_pad;
};

/* GPU ABI v2's atrium_gpu_queue_map (named apart from v1's 'A',14 one). */
struct atrium_gpu_queue_map2 {		/* on queue_fd */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_ring_offset;	/* mmap(queue_fd) offsets */
	uint64_t	out_ring_size;
	uint64_t	out_doorbell_offset;
	uint64_t	out_doorbell_size;
	uint64_t	out_wptr_offset;
	uint64_t	out_fence_gpu_va;	/* v2 2.2 (§5.9): advisory */
};

struct atrium_gpu_syncobj_point {
	int32_t		syncobj_fd;
	uint32_t	_pad;
	uint64_t	value;
};

struct atrium_gpu_queue_submit {	/* on queue_fd */
	uint32_t	struct_size;
	uint32_t	flags;		/* must be 0 */
	uint64_t	blob_va;
	uint64_t	blob_size;	/* bytes, a multiple of 4 */
	uint64_t	in_dep_ptr;	/* atrium_gpu_syncobj_point[] */
	uint32_t	in_dep_count;
	uint32_t	deadline_ns;
	uint64_t	out_dep_ptr;	/* atrium_gpu_syncobj_point[] */
	uint32_t	out_dep_count;
	uint32_t	_pad2;
	uint64_t	out_seqno;
};

#define ATRIUM_GPU_IOC_QUEUE_CREATE	_IOWR('A', 79, struct atrium_gpu_queue_create)
#define ATRIUM_GPU_IOC_QUEUE_MAP2	_IOWR('A', 82, struct atrium_gpu_queue_map2)
#define ATRIUM_GPU_IOC_QUEUE_SUBMIT	_IOWR('A', 83, struct atrium_gpu_queue_submit)

#define ATRIUM_GPU_IOC_BO_ALLOC		_IOWR('A', 0, struct atrium_gpu_bo_alloc)
#define ATRIUM_GPU_IOC_BO_WRITE		_IOW('A', 1, struct atrium_gpu_bo_xfer)
#define ATRIUM_GPU_IOC_BO_READ		_IOW('A', 2, struct atrium_gpu_bo_xfer)
/* 'A',3 (SET_COMPUTE) and 'A',5 (SET_DRAW) retired: compute/draw state now
 * travels in the ring as SET_SH_REG packets (opaque-blob submit, ABI-v2). */
/* 'A',4 (the v1 ring SUBMIT: a ring BO fd on a shared engine queue) retired
 * 2026-11-13: all work goes through queue fds (QUEUE_CREATE/QUEUE_SUBMIT
 * below), on gpusim and silicon alike. The number stays reserved. */
#define ATRIUM_GPU_IOC_GET_IRQS		_IOR('A', 6, struct atrium_gpu_irqs)
#define ATRIUM_GPU_IOC_SYNCOBJ_CREATE	_IOWR('A', 8, struct atrium_gpu_syncobj_create)
#define ATRIUM_GPU_IOC_SYNCOBJ_SIGNAL	_IOW('A', 9, struct atrium_gpu_syncobj_op)
#define ATRIUM_GPU_IOC_SYNCOBJ_QUERY	_IOWR('A', 10, struct atrium_gpu_syncobj_op)
#define ATRIUM_GPU_IOC_SYNCOBJ_WAIT	_IOW('A', 11, struct atrium_gpu_syncobj_wait)
#define ATRIUM_GPU_IOC_VM_CREATE	_IOWR('A', 12, struct atrium_gpu_vm_create)
#define ATRIUM_GPU_IOC_VM_BIND		_IOWR('A', 13, struct atrium_gpu_vm_bind)
#define ATRIUM_GPU_IOC_QUEUE_MAP	_IOWR('A', 14, struct atrium_gpu_queue_map)
#define ATRIUM_GPU_IOC_QUERY_CAPS	_IOWR('A', 15, struct atrium_gpu_caps_query)
/*
 * Recover a wedged engine: full GPU reset (tears down the rings), reload CP
 * firmware, re-init the MES, and abandon in-flight completions. The
 * timeout -> reset -> resubmit recovery a driver runs when a submission is lost
 * (a forever-unsatisfied cross-queue WAIT, a hang). GPUVM page tables survive,
 * so open VMs/BOs stay valid. No arguments.
 */
#define ATRIUM_GPU_IOC_GPU_RESET	_IO('A', 16)

/*
 * Firmware progress-fair scheduler (gpu-scheduler §9, corrected per the
 * scheduler-federation doc): the kernel sets per-queue weights, the device
 * (firmware) enforces TIME-charged weighted fair queueing. Energy is telemetry
 * for the budget layer, never the charge. op 0 = add a queue with `arg`=weight
 * and the `ops`/`bytes`/`level` per-dispatch kernel; op 1 = run `arg` rounds;
 * op 2 = query queue `arg` (busy_us = the fairness readback; energy_uj = the
 * Joule telemetry; runs).
 */
struct atrium_gpu_sched {
	uint32_t op;
	uint32_t arg;
	uint32_t ops;		/* in (add): per-dispatch compute ops */
	uint32_t bytes;		/* in (add): per-dispatch bytes */
	uint32_t level;		/* in (add): memory level (0=Reg..4=Host) */
	uint32_t energy_uj;	/* out (query): accumulated energy, µJ (telemetry) */
	uint32_t runs;		/* out (query): run count */
	uint32_t busy_us;	/* out (query): engine time, µs (fairness) */
	uint32_t count;		/* out: number of queues */
	uint32_t deadline_ns;	/* in (set-deadline, op 4): ns from now (0 = clear) */
};
/*
 * sched ops (s->op): 0 add-queue, 1 run-rounds, 2 query-queue, 3 set deadline
 * WINDOW (s->arg ns; 0 = deadline-blind/fair), 4 set queue s->arg's DEADLINE
 * (s->deadline_ns from now). 3+4 are the frame-pacing path: a broker (frescod)
 * stamps the compositor's queue with its target vblank so the scheduler serves
 * it decisively as the deadline nears (atrium-gpu-scheduler §6).
 */
#define ATRIUM_GPU_IOC_SCHED		_IOWR('A', 25, struct atrium_gpu_sched)

/*
 * The display engine (connector discovery, modeset, page-flip, the §8 output
 * topology) is a SEPARATE driver — /dev/atrium-display0 (atrium_gpu_amd_display.ko),
 * with its own ABI (include/atrium/display_abi_v2.h). The scanout buffer
 * crosses from the GPU to the display as its BO fd, like a dma-buf fd into a
 * KMS plane; the display module resolves it through the gpu module. The display
 * 'A',17-24 ioctls that used to live here were retired in the §4.1 split.
 */

/*
 * Power gating: gate idle IP blocks. The caller passes which blocks the current
 * workload uses (busy_mask) and, optionally, which the NEXT workload will need
 * (next_busy, from Fresco/Lyra/GPU-sched foreknowledge). The driver gates every
 * idle block, pre-waking the foreknown ones, and reports the draw before/after
 * plus the wake stall the next workload would face (0 once pre-woken).
 */
struct atrium_gpu_powergate {
	uint32_t busy_mask;		/* in: blocks the current workload uses */
	uint32_t next_busy;		/* in: blocks the next workload needs (0 = none) */
	uint32_t gate_mask;		/* out: blocks the driver power-gated */
	uint32_t power_before_mw;	/* out: draw with idle blocks ungated */
	uint32_t power_after_mw;	/* out: draw after gating idle blocks */
	uint32_t wake_stall_us;		/* out: next workload's wake stall (0 = pre-woken) */
};
#define ATRIUM_GPU_IOC_POWERGATE	_IOWR('A', 26, struct atrium_gpu_powergate)
#define ATRIUM_GPU_IOC_VM_BIND2		_IOWR('A', 27, struct atrium_gpu_vm_bind2)
#define ATRIUM_GPU_IOC_VM_UNBIND	_IOW('A', 28, struct atrium_gpu_vm_unbind)

/*
 * ABI v2.3 minted client profile, per-jail quotas, BO mmap/query/seal/share.
 */
struct atrium_gpu_quota {
	uint64_t	vram_bytes;
	uint64_t	system_bytes;
	uint64_t	va_bytes;
	uint32_t	max_vms;
	uint32_t	max_queues;
	uint32_t	max_syncobjs;
	uint32_t	max_inflight;
};

#define ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES	0x1u
#define ATRIUM_GPU_CLIENT_ALLOW_PERF		0x2u
#define ATRIUM_GPU_CLIENT_OWNER_UID		0x4u	/* owner_uid is set */
#define ATRIUM_GPU_CLIENT_COMPOSITOR		0x8u	/* kernel-verified compositor_lease client */

struct atrium_gpu_client_open {			/* on control_fd */
	uint32_t	struct_size;
	uint32_t	flags;			/* ATRIUM_GPU_CLIENT_* */
	int32_t		jail_id;		/* 0 = caller's jail */
	uint32_t	sched_weight;		/* 0 = default */
	struct atrium_gpu_quota quota;		/* 0 = device default */
	int32_t		out_device_fd;
	/*
	 * The uid of the person whose app this client serves, with
	 * CLIENT_OWNER_UID (else 0). A driver with FEAT_RESET_CHARGED charges
	 * a reset this client causes to it as well as to jail_id.
	 */
	uint32_t	owner_uid;
};

struct atrium_gpu_set_quota {			/* on control_fd */
	uint32_t	struct_size;
	int32_t		jail_id;
	struct atrium_gpu_quota quota;
};

struct atrium_gpu_query_usage {			/* device_fd: own jail; ctl: any */
	uint32_t	struct_size;
	int32_t		jail_id;		/* ignored on device_fd */
	struct atrium_gpu_quota out_used;
	struct atrium_gpu_quota out_limit;
};

struct atrium_gpu_bo_mmap_info {		/* on bo_fd */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_offset;		/* mmap(bo_fd, ..., offset) */
	uint64_t	out_size;
};

#define ATRIUM_GPU_BOQ_SEALED		0x1u
#define ATRIUM_GPU_BOQ_LOST		0x2u
#define ATRIUM_GPU_BOQ_SCANOUT		0x4u
#define ATRIUM_GPU_BOQ_CPU_ACCESS	0x8u
#define ATRIUM_GPU_BOQ_IMPORTED		0x10u

struct atrium_gpu_bo_query {			/* on bo_fd */
	uint32_t	struct_size;
	uint32_t	_reserved;
	uint64_t	out_size;
	uint32_t	out_heap_index;		/* ATRIUM_GPU_HEAP_* */
	uint32_t	out_flags;		/* ATRIUM_GPU_BOQ_* */
};

struct atrium_gpu_bo_seal {			/* on bo_fd */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		wait_syncobj_fd;	/* -1 = seal now */
	uint32_t	_pad;
	uint64_t	wait_value;
};

struct atrium_gpu_bo_export_share {		/* on bo_fd */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		out_share_fd;
	uint32_t	_pad;
};

struct atrium_gpu_bo_import_share {		/* on device_fd */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		share_fd;
	int32_t		out_bo_fd;
};

/*
 * BO_EXPORT_MAP (on an exportable bo_fd): a map fd for the owner's CPU
 * mapping (docs/spec/atrium-gpu-bo-export.md). It allows mmap (MAP_SHARED,
 * read and write, never exec) and fstat, nothing else: no ioctl, no export,
 * no GPU binding. The mapping keeps the pages, and their charge on the
 * allocating account, until its last unmap.
 *
 * On the RDNA2 module a share fd (BO_EXPORT_SHARE, exportable BOs only)
 * allows BO_IMPORT_SHARE, mmap with PROT_READ and fstat; a BO imported from
 * it is read-only: VM_BIND needs ATRIUM_GPU_BIND_READONLY, BO_WRITE is
 * refused, its mmap is read-only, and it can't be exported again.
 */
struct atrium_gpu_bo_export_map {		/* on bo_fd */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	int32_t		out_map_fd;
	uint32_t	_pad;
};

#define ATRIUM_GPU_IOC_CLIENT_OPEN	_IOWR('A', 65, struct atrium_gpu_client_open)
#define ATRIUM_GPU_IOC_SET_QUOTA	_IOW('A', 66, struct atrium_gpu_set_quota)
#define ATRIUM_GPU_IOC_QUERY_USAGE	_IOWR('A', 67, struct atrium_gpu_query_usage)
#define ATRIUM_GPU_IOC_BO_MMAP_INFO	_IOWR('A', 71, struct atrium_gpu_bo_mmap_info)
#define ATRIUM_GPU_IOC_BO_QUERY		_IOWR('A', 72, struct atrium_gpu_bo_query)
#define ATRIUM_GPU_IOC_BO_SEAL		_IOW('A', 75, struct atrium_gpu_bo_seal)
#define ATRIUM_GPU_IOC_BO_EXPORT_SHARE	_IOWR('A', 76, struct atrium_gpu_bo_export_share)
#define ATRIUM_GPU_IOC_BO_IMPORT_SHARE	_IOWR('A', 77, struct atrium_gpu_bo_import_share)
#define ATRIUM_GPU_IOC_BO_EXPORT_MAP	_IOWR('A', 96, struct atrium_gpu_bo_export_map)

/*
 * Control-plane dynamic scheduler ioctl ('A', 91 — matches
 * include/atrium/gpu_abi_v2.h ATRIUM_GPU_SCHED). Exposed on /dev/atrium-gpuNctl
 * and the scoped compositor control node /dev/atrium-gpuNsched (atrium_display=23);
 * refused with EPERM on /dev/atrium-gpuN and minted client device_fds.
 */
#define ATRIUM_GPU_SCHED_SET_WEIGHT		1u /* target: device_fd/vm_fd/queue_fd; value: weight 1..=10000 */
#define ATRIUM_GPU_SCHED_SET_PRIORITY		2u /* target: queue_fd; value: ATRIUM_GPU_PRIORITY_* (0..=3) */
#define ATRIUM_GPU_SCHED_DEADLINE_WINDOW	3u /* target: -1; value: ns (0 = fair) */
#define ATRIUM_GPU_SCHED_WATCHDOG		4u /* target: queue_fd; value: ns (0 = default, ~0 = exempt) */
#define ATRIUM_GPU_SCHED_RESET_BUDGET		5u /* target: -1; value: (count << 32) | window_s */

struct atrium_gpu_sched_ctl {
	uint32_t	struct_size;
	uint32_t	op;			/* ATRIUM_GPU_SCHED_* */
	int32_t		target_fd;
	uint32_t	_pad;
	uint64_t	value;
};
#define ATRIUM_GPU_IOC_SCHED_V2		_IOW('A', 91, struct atrium_gpu_sched_ctl)

/*
 * cdevpriv-scoped GPU responsiveness lease ('A', 94; game-mode.md §6.4).
 * Bound to the open /dev/atrium-gpuNsched (or ctl) fd: drops automatically on
 * fd close, crash, TTL expiry, or >= 2 s submission inactivity, and never mutates
 * persistent cfg_soft_min_*_mhz sysctls.
 */
#define ATRIUM_GPU_RESP_LEASE_MIN_MS	5000u
#define ATRIUM_GPU_RESP_LEASE_MAX_MS	10000u
#define ATRIUM_GPU_RESP_LEASE_RELEASE	0x1u

struct atrium_gpu_resp_lease {
	uint32_t	struct_size;
	uint32_t	flags;			/* 0 = acquire/renew, ATRIUM_GPU_RESP_LEASE_RELEASE */
	uint32_t	ttl_ms;			/* 5000..=10000 when acquiring; 0 when releasing */
	uint32_t	_pad;
};
#define ATRIUM_GPU_IOC_RESP_LEASE	_IOW('A', 94, struct atrium_gpu_resp_lease)

/*
 * Proactive VRAM eviction for occluded LOW-priority contexts ('A', 95;
 * game-mode.md §6.3, gpu-arbitration.md Gap 5): MES SUSPEND -> migrate
 * non-pinned VRAM BOs to System/GTT -> RESUME when raised/needed.
 */
struct atrium_gpu_vram_evict {
	uint32_t	struct_size;
	uint32_t	max_priority;		/* evict contexts with priority <= max_priority */
	uint64_t	target_bytes;		/* 0 = evict all eligible non-pinned BOs */
	uint64_t	out_freed_bytes;
	uint32_t	out_evicted_bos;
	uint32_t	out_suspended_queues;
};
#define ATRIUM_GPU_IOC_VRAM_EVICT	_IOWR('A', 95, struct atrium_gpu_vram_evict)

/*
 * Stage 2a gpu-brokerd control-fd ioctls ('A', 97..99; docs/spec/gpu-brokerd.md §2.3).
 * Refused with EPERM on client nodes/fds; authorized on /dev/atrium-gpuNctl via
 * kernel-enforced broker_lease (or host PRIV_DRIVER when unleased).
 */
#define ATRIUM_GPU_SCHED_JAIL_RELEASE		0x1u
#define ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED	0x2u

struct atrium_gpu_sched_jail {			/* 24 bytes, 0 implicit padding */
	uint32_t	struct_size;
	uint32_t	flags;			/* 0 = apply/renew, RELEASE, SUSPEND_OCCLUDED */
	int32_t		jail_id;		/* target client jail; compositor_lease refused */
	uint32_t	priority;		/* ATRIUM_GPU_PRIORITY_LOW..HIGH (never CRITICAL) */
	uint32_t	weight;			/* 1..=10000 (0 = default) */
	uint32_t	ttl_ms;			/* 5000..=10000 when applying; 0 when releasing */
};
#define ATRIUM_GPU_IOC_SCHED_JAIL	_IOW('A', 97, struct atrium_gpu_sched_jail)

#define ATRIUM_GPU_ENUM_USAGE_MAX		256u

struct atrium_gpu_usage_entry {			/* 56 bytes, 0 implicit padding */
	int32_t		jail_id;
	uint32_t	owner_uid;
	uint64_t	vram_bytes;
	uint64_t	system_bytes;
	uint64_t	pinned_bytes;
	uint64_t	reclaimable_bytes;
	uint32_t	active_queues;
	uint32_t	_pad;
	uint64_t	ban_until_monotonic_ns;	/* 0 = not banned */
};

struct atrium_gpu_enum_usage {			/* 24 bytes, 0 implicit padding */
	uint32_t	struct_size;
	uint32_t	flags;			/* must be 0 */
	uint64_t	entries_ptr;		/* user ptr to atrium_gpu_usage_entry[capacity] */
	uint32_t	capacity;		/* max ATRIUM_GPU_ENUM_USAGE_MAX (256) */
	uint32_t	out_count;		/* entries written */
};
#define ATRIUM_GPU_IOC_ENUM_USAGE	_IOWR('A', 98, struct atrium_gpu_enum_usage)

struct atrium_gpu_vram_evict_jail {		/* 40 bytes, 0 implicit padding */
	uint32_t	struct_size;
	uint32_t	max_priority;		/* evict contexts with priority <= max_priority */
	uint64_t	target_bytes;		/* 0 = evict all eligible non-pinned BOs */
	uint64_t	out_freed_bytes;
	uint32_t	out_evicted_bos;
	uint32_t	out_suspended_queues;
	int32_t		target_jail;		/* -1 = all eligible; >= 0 = one jail */
	uint32_t	_pad2;
};
#define ATRIUM_GPU_IOC_VRAM_EVICT_JAIL	_IOWR('A', 99, struct atrium_gpu_vram_evict_jail)

#endif /* _ATRIUM_GPU_AMD_ABI_H_ */
