/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_client.c — the client node on silicon (stage 5c-2a,
 * docs/spec/r9700-bare-metal.md §4.5). The Rust front-end (rs/) is the same
 * one gpusim runs under: VM, BO, queue and syncobj fds, quotas, deferred
 * frees, the hang watchdog. This file is what it reaches on silicon:
 *
 *   VMs     each VM fd gets an id (1..SI_VM_IDS-1; stage 6b, it used to be
 *           one of the kernel's VMIDs 1-7) and its own four-level GPUVM
 *           table (gmc12.c, 5b), so a VM's work can reach only what is
 *           bound in it. The hardware VMID is MES's to pick (8-15) when a
 *           queue of the VM has work; the id names the VM to the driver
 *           (lost-VM marks, the free rule's masks) and is no VMID.
 *   BOs     System memory (bus_dma pages, bo.c), or VRAM (5d) from the
 *           base's allocator (vram.c over the range amd_si_vram_init
 *           chose), mapped with VRAM PTEs. Freed VRAM is scrubbed before
 *           reuse by si_vram_clear: CP DMA zero-fills on the kernel queue,
 *           under VMID 0, which reaches VRAM by MC address and which no
 *           client VMID maps. The whole range starts dirty.
 *   Queues  every queue fd is its own MES user queue in its VM (5c-2b,
 *           AMD_UQ_SLOTS of them). Kernel mode: QUEUE_SUBMIT writes an
 *           INDIRECT_BUFFER to the client's blob plus the kernel's own
 *           RELEASE_MEM (EOP interrupt tagged with the queue) on a ring the
 *           client cannot write. User mode (step 3, PRIV_DRIVER only, a
 *           trusted renderer's own path): the client writes the ring and
 *           rings its doorbell itself; QUEUE_SUBMIT is EOPNOTSUPP. A fault
 *           or a hang loses only that queue. Frees wait for MES to preempt
 *           the queues of the VM (SUSPEND + RESUME), never for a fence the
 *           client can write. The v1 ring SUBMIT is retired.
 *   IRQs    the IH ring's consumer (ih7.c): CP EOP IVs retire signalled
 *           submits by fence; GFX UTCL2 fault IVs (client 0xa, src 0) mark
 *           the queue's current work faulted if it runs under the faulting
 *           VMID, and the watchdog then stops it: the stuck waves of that
 *           VMID are killed (SQ_CMD) and the queue fences on (5b), or is
 *           mapped afresh if it does not.
 *
 * The front-end's shared-engine queue model (rs/queue.rs) is gpusim's. Here
 * it only backs the retired 5c-2a kernel-queue path (si_legacy_submit,
 * off): "program" records the ring and VMID, and the queue reports itself
 * fetching until the submit's fence lands.
 *
 * The v1 QUEUE_MAP (doorbell mmap of a shared engine queue) stays gpusim's:
 * EOPNOTSUPP here.
 *
 * GfxOff: GC registers (GFXHUB contexts, fault status, SQ_CMD) read 0 and
 * drop writes while GfxOff is in effect, so every live VM holds GfxOff off
 * (amd_si_gfx_hold), and the queue's setup and teardown hold it too.
 *
 * Locks: the front-end's queue lock (sx) serialises program, kick and stop;
 * sc->lock guards the submit bookkeeping below, which the IV consumer reads
 * from the interrupt thread.
 */
#include "atrium_gpu_amd.h"
#include "atrium_gpu_amd_abi.h"
#include "rs/glue.h"

/* How long a fault IV may take to reach the IH ring (seen: 55-75 us). */
#define SI_PREEMPT_IH_US	200
#define SI_KVMID_FIRST		1u	/* the retired 5c-2a kernel-queue path */
#define SI_KVMID_LAST		7u
/* Client VM ids (stage 6b): 1..SI_VM_IDS-1, a bitmap of SI_VM_WORDS. */
#define SI_VM_IDS		1024u
#define SI_VM_WORDS		(SI_VM_IDS / 64)
/* A VM id's bit in the free rule's masks (rs/bo.rs, rs/defer.rs): exact
 * below 64, shared above (a shared bit only preempts or waits for more). */
#define SI_VM_BIT(id)		(1ull << ((id) % 64))
#define SI_STOP_WAIT_US		200000	/* fence after a wave kill (5b: ms) */
#define IH_CLIENT_GFX		0x0au	/* SOC21: GFX (UTCL2 faults, SQ) */
#define IH_CLIENT_THM		0x0bu	/* Thermal / power throttler alerts */
#define IH_CLIENT_GRBM_CP	0x14u
#define IH_CLIENT_MP1		0x1fu	/* SMU / MP1 interrupt client */
#define IH_SRC_MP1_SWINT	0xffu
#define IH_SRC_UTCL2_FAULT	0x00u
#define IH_SRC_SQ_INTERRUPT	0xefu	/* 239: SQ interrupt message */
#define IH_SRC_CP_EOP		0xb5u
/* CP errors in a command stream (gfx_v12_0 bad_op/priv_reg/priv_inst irqs;
 * GFX_11/12 SRCID 183-185); ring_id = me << 2 | pipe | queue << 4. */
#define IH_SRC_CP_BAD_OPCODE	0xb7u
#define IH_SRC_CP_PRIV_REG	0xb8u
#define IH_SRC_CP_PRIV_INSTR	0xb9u
#define SI_KCQ_DOORBELL		(0x03u << 1)	/* mes12.c KCQ_DOORBELL */
#define SI_UQ_VA		0x2000000000ull	/* above the 64 GiB BO window */
#define SI_UQ_VA_STRIDE		0x20000ull	/* gfx: + shadow, CSA (7a) */
#define SI_CWSR_VA_BASE		0x3000000000ull	/* CWSR save-area VA range */
#define SI_SCRUB_TIMEOUT_MS	2000	/* one fill of AMD_KQ_FILL_MAX */
#define SI_UNROUTED_KEEP	4	/* distinct unrouted EOP values kept */
#define SI_MES_INT_TYPES	16	/* MES host interrupt types counted */
#define SI_MES_INT_QUEUE	1	/* type 1: payload is a queue's doorbell */

/* One client queue fd's MES user queue (5c-2b). */
struct si_uq_owed {
	struct atrium_amd_syncobj *so;	/* NULL: scrubbed (syncobj closed) */
	uint64_t value;
	uint32_t seq;
};

struct si_uq {
	struct amd_uq *hw;		/* NULL: slot free */
	uint16_t kvmid;			/* the VM's id (not a VMID; 6b) */
	bool	 busy;			/* slot taken (hw may still be NULL) */
	bool	 seen_eop;		/* first routed EOP IV logged */
	bool	 dead;			/* lost (fault, hang): work fails, EIO */
	bool	 evict;			/* lost, still on MES: the task removes it */
	bool	 hung;			/* lost to the hang check (no progress) */
	bool	 user;			/* user mode: the client's ring (step 3) */
	bool	 stale;			/* of a generation a GPU re-init ended */
	int32_t	 jail_id;		/* client jail id (0 = host/unminted) */
	uid_t	 ruid;			/* its creator's real uid (reset blame) */
	uint32_t prog_rptr;		/* user mode's hang clock: rptr at prog_tick */
	uint32_t prog_fence;		/* hang clock: fence at prog_tick */
	int	 prog_tick;
	struct si_uq_owed owed[ATRIUM_AMD_MAX_PENDING];
	u_int	 head, n;
	uint64_t submits;
	uint32_t prio_tier;		/* 0=LOW, 1=NORMAL, 2=HIGH, 3=CRITICAL */
	uint32_t mes_prio;		/* MES priority level */
	uint32_t weight;		/* 1..=10000 (default 100) */
	uint32_t max_inflight;		/* Gap 8 per-queue in-flight cap */
	uint64_t proc_quantum;		/* 100 ns */
	uint64_t gang_quantum;		/* 100 ns */
	uint64_t watchdog_ns;		/* 0 = default, UINT64_MAX = exempt */
	bool	 long_running;		/* Gap 3 long-running compute exemption */
	bool	 deadline_boosted;	/* currently boosted by submit deadline */
	bool	 deadline_active;	/* HW currently reconfigured to HIGH */
	uint32_t deadline_seq;		/* HW seq at which deadline boost ends */
	uint64_t cwsr_vram_off;		/* Gap 3 CWSR save-area VRAM offset */
	uint64_t cwsr_bytes;		/* Gap 3 CWSR save-area size */
};

/* Uids remembered as having forced a GPU reset (the oldest is replaced). */
#define SI_BLAME_SLOTS		16

/* The 5c-2a path (client SUBMIT on the kernel queue): off from 5c-2b. */
static bool si_legacy_submit = false;

/* b_uq is a 64-bit mask of slots. */
CTASSERT(AMD_UQ_SLOTS <= 64);

struct amd_si_client {
	struct atrium_amd_softc *sc;
	struct amd_gart *gt;
	struct amd_ih7 *ih;
	struct amd_kq *kq;
	bool	 kq_held;		/* GfxOff hold for the queue's setup */

	/* sc->lock */
	uint64_t vmids[SI_VM_WORDS];	/* VM ids in use */
	u_int	 nvms;			/* ... how many */
	uint64_t ring_va;		/* programmed: the next submit's ring */
	uint16_t vmid;			/* ... and its VMID; 0 = none */
	uint16_t last_vmid;		/* VMID of the last submit */
	uint32_t last_seq;		/* its fence value */
	uint32_t last_ndw;		/* its length (the front-end's wptr) */
	uint32_t sig[ATRIUM_AMD_MAX_PENDING]; /* fences of signalled submits */
	u_int	 sig_head, sig_n;
	bool	 broken;		/* the queue could not be recovered */
	/* MES refused a SUSPEND (the free rule): if a queue then hangs, the
	 * card is reset (box run 6e: no fence advanced after one). Any
	 * progress clears it. */
	bool	 mes_suspect;

	/* 5c-2b: client queue fds on MES user queues (evict_sx protects Gap 5
	 * suspend/migrate against concurrent create/destroy/set_sched; uq_sx
	 * serialises create and destroy; slots' bookkeeping is under sc->lock). */
	struct sx evict_sx;
	struct sx uq_sx;
	struct si_uq uq[AMD_UQ_SLOTS];
	u_int	 uq_live;		/* slots taken, stale ones too */
	u_int	 uq_cur;		/* ... of the current generation */
	uint64_t vm_lost[SI_VM_WORDS];	/* ids of VMs a GPU re-init ended */
	uint64_t reinits;		/* GPU re-inits that passed */
	/* Reset blame (sc->lock): uids whose queue forced a whole-GPU reset
	 * get no new queues until `until` (ticks). */
	struct si_blame {
		uid_t	 uid;
		int	 until;
		bool	 used;
	} blame[SI_BLAME_SLOTS];
	uint32_t uq_int_saved[4];	/* MEC1 pipes' INT_CNTL before */
	struct callout uq_poll;
	bool	 suspending;		/* true during PCI suspend */
	struct task uq_task;		/* evicts lost queues (taskqueue_thread) */
	struct task uq_power_task;	/* updates SMU submission activity */
	struct task uq_deadline_task;	/* deadline-window NORMAL->HIGH boost */
	bool	 power_progress;	/* recent fence/rptr progress seen */
	uint64_t deadline_window_ns;	/* global SCHED DEADLINE_WINDOW (ns) */
	uint64_t uq_hangs, uq_faults;
	uint64_t uq_preempts, uq_preempt_fails;	/* the free rule */
	uint64_t uq_eop_preempt;	/* MES's suspend/resume EOPs */
	uint64_t uq_eop_routed, uq_eop_unrouted, uq_eop_mes, uq_retired_iv,
		 uq_retired_poll;

	/* The IV consumer's batch (interrupt thread only). */
	u_int	 b_eop, b_fault, b_sq, b_thermal, b_other, b_cperr;
	uint32_t b_cperr_hqd;		/* me1 pipe * 8 + queue that erred */
	uint32_t b_cperr_iv0;		/* the first CP error's dword 0 */
	uint32_t b_thermal_iv0, b_thermal_iv4;
	uint32_t b_other_iv0, b_other_iv4;	/* the first unknown IV */
	uint64_t b_uq;			/* user queues named by an EOP */
	uint32_t b_fault_vmids;		/* every VMID that faulted */
	uint32_t b_fault_retry;		/* of them, retry faults (data 1 bit 7) */
	bool	 b_uq_scan;		/* an EOP named no queue: check all */
	uint32_t b_unrouted_db;		/* ... and the doorbell it gave */
	/* The first distinct unrouted src_data[0] values and their counts
	 * (the IV thread writes, the close log reads; diagnostic). */
	uint32_t unr_val[SI_UNROUTED_KEEP];
	uint64_t unr_cnt[SI_UNROUTED_KEEP];
	uint8_t	 unr_ring[SI_UNROUTED_KEEP];	/* the IV ring of each */
	/* MES host interrupts (an EOP from me 3 whose src_data[0] bits
	 * 31:26 give a type, amdgpu_mes.h AMDGPU_MES_IH_INT_TYPE_*): counts
	 * by type, and the doorbell of the last type 1. */
	uint64_t mes_int[SI_MES_INT_TYPES];
	uint32_t b_mes_q_db;		/* a type 1 named this doorbell */
	uint64_t scrub_fills, scrub_busy_waits;
	uint16_t b_fault_vmid;
	uint64_t b_fault_addr;
	struct timeval log_last;
	int	 log_pps;
	struct timeval flog_last;	/* VM fault lines: their own budget */
	int	 flog_pps;
};

static bool
fence_passed(uint32_t fence, uint32_t seq)
{
	return ((int32_t)(fence - seq) >= 0);
}

/* VM id bitmaps (6b). */
static bool
si_vm_has(const uint64_t *m, u_int id)
{
	return (id < SI_VM_IDS && (m[id / 64] & (1ull << (id % 64))) != 0);
}

static void
si_vm_put(uint64_t *m, u_int id, bool on)
{
	if (on)
		m[id / 64] |= 1ull << (id % 64);
	else
		m[id / 64] &= ~(1ull << (id % 64));
}

/* A VM of a generation a GPU re-init ended (lockless readers: a word
 * read is atomic, and the bit only goes from 0 to 1 while the VM lives). */
static bool
si_vm_lost(struct amd_si_client *c, u_int id)
{
	if (id >= SI_VM_IDS)
		return (true);
	return ((atomic_load_64(&c->vm_lost[id / 64]) &
	    (1ull << (id % 64))) != 0);
}

/* ---- the IV consumer (ih7.c), interrupt thread ---- */

/*
 * Retire what user queue `slot` owes up to its fence (sc->lock held).
 * The fence is in the client's VM: a client that writes it signals its
 * own syncobjs early, and nobody else's.
 */
static u_int
si_uq_retire(struct amd_si_client *c, u_int slot)
{
	struct si_uq *u = &c->uq[slot];
	struct si_uq_owed *o;
	uint32_t fence;
	u_int n = 0;

	mtx_assert(&c->sc->lock, MA_OWNED);
	if (u->hw == NULL)
		return (0);
	fence = amd_mes12_uq_fence(u->hw);
	while (u->n > 0 && fence_passed(fence, u->owed[u->head].seq)) {
		o = &u->owed[u->head];
		if (o->so != NULL)
			amd_syncobj_signal(o->so, o->value);
		o->so = NULL;
		u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
		u->n--;
		n++;
	}
	if (u->deadline_boosted && fence_passed(fence, u->deadline_seq))
		taskqueue_enqueue(taskqueue_thread, &c->uq_deadline_task);
	if (n > 0) {
		c->power_progress = true;
		taskqueue_enqueue(taskqueue_thread, &c->uq_power_task);
	}
	return (n);
}

static bool
si_uq_owes(struct amd_si_client *c)
{
	u_int i;

	for (i = 0; i < AMD_UQ_SLOTS; i++)
		if (c->uq[i].hw != NULL && (c->uq[i].n > 0 ||
		    c->uq[i].deadline_boosted ||
		    (c->uq[i].user && !c->uq[i].dead)))
			return (true);
	return (false);
}

/*
 * A UTCL2 fault on a MES VMID (8-15): the user queue MES runs under it now
 * is lost. What it owes fails (EIO) and its later submits are refused; its
 * close takes it off the GPU (resetting the HQD if it is wedged). Its
 * client's other queues and everyone else's run on. sc->lock held.
 */
static void
si_uq_faulted(struct amd_si_client *c, uint32_t vmids, bool log)
{
	struct si_uq *u;
	u_int i, vmid;

	mtx_assert(&c->sc->lock, MA_OWNED);
	if (c->suspending)
		return;
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		u = &c->uq[i];
		if (u->hw == NULL || u->dead)
			continue;
		/* By the hub's context base, not an HQD scan (that wedged
		 * the GFXHUB with MES busy: amd_mes12_uq_vmid_by_base). */
		vmid = amd_mes12_uq_vmid_by_base(u->hw, vmids);
		if (vmid == 0) {
			vmid = amd_mes12_uq_hqd_vmid(u->hw);
			if (vmid >= 8 && (vmids & (1u << vmid)) != 0)
				device_printf(c->sc->dev, "si: uq%u: VMID %u "
				    "found only by an HQD scan\n", i, vmid);
		}
		if (vmid < 8 || (vmids & (1u << vmid)) == 0)
			continue;
		amd_mes12_uq_note_fault(u->hw, vmid);
		(void)si_uq_retire(c, i);	/* what fenced before it */
		while (u->n > 0) {
			if (u->owed[u->head].so != NULL)
				amd_syncobj_fail(u->owed[u->head].so, EIO);
			u->owed[u->head].so = NULL;
			u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
			u->n--;
		}
		u->dead = true;
		u->evict = true;
		c->uq_faults++;
		taskqueue_enqueue(taskqueue_thread, &c->uq_task);
		if (log)
			device_printf(c->sc->dev, "si: uq%u faulted (VMID %u, "
			    "%#jx): its work fails, the queue is lost\n", i,
			    vmid, (uintmax_t)c->b_fault_addr);
	}
}

/*
 * CP errors (bad opcode, privileged register or instruction) in the
 * streams of the user queues on these me1 HQDs (bit pipe * 8 + queue):
 * each is lost as on a fault. sc->lock held.
 */
static void
si_uq_cperr(struct amd_si_client *c, uint32_t hqds, bool log)
{
	struct si_uq *u;
	u_int i, pipe, q;

	mtx_assert(&c->sc->lock, MA_OWNED);
	if (amd_mes_live && log && hqds != 0)
		device_printf(c->sc->dev, "si: CP error on me1 HQDs %#x: no "
		    "HQD scan while MES runs; the hang check takes the "
		    "queue\n", hqds);
	for (i = 0; i < AMD_UQ_SLOTS && hqds != 0; i++) {
		u = &c->uq[i];
		if (u->hw == NULL || u->dead ||
		    !amd_mes12_uq_hqd_where(u->hw, &pipe, &q) ||
		    (hqds & (1u << (pipe * 8 + q))) == 0)
			continue;
		(void)si_uq_retire(c, i);
		while (u->n > 0) {
			if (u->owed[u->head].so != NULL)
				amd_syncobj_fail(u->owed[u->head].so, EIO);
			u->owed[u->head].so = NULL;
			u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
			u->n--;
		}
		u->dead = true;
		u->evict = true;
		c->uq_faults++;
		taskqueue_enqueue(taskqueue_thread, &c->uq_task);
		if (log)
			device_printf(c->sc->dev, "si: uq%u: CP error in its "
			    "stream (me1 pipe %u queue %u): its work fails, the "
			    "queue is lost\n", i, pipe, q);
	}
}

/* The card was reset: every user queue is lost (EIO). sc->lock held. */
static void
si_uq_lost_all(struct amd_si_client *c)
{
	struct si_uq *u;
	u_int i;

	mtx_assert(&c->sc->lock, MA_OWNED);
	if (c->suspending)
		return;
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		u = &c->uq[i];
		while (u->n > 0) {
			if (u->owed[u->head].so != NULL)
				amd_syncobj_fail(u->owed[u->head].so, EIO);
			u->owed[u->head].so = NULL;
			u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
			u->n--;
		}
		u->dead = true;
	}
}

/*
 * The hang clock (sc->lock held): a queue that owes completions and whose
 * fence has not moved for hang_ms is lost. Its work fails (EIO) and the
 * task takes it off MES (waves killed, HQD reset if need be).
 */
static void
si_uq_hang_check(struct amd_si_client *c, u_int slot)
{
	struct atrium_amd_softc *sc = c->sc;
	struct si_uq *u = &c->uq[slot];
	uint32_t fence, rptr;
	int limit;

	if (u->hw == NULL || u->dead)
		return;
	if (u->long_running || u->watchdog_ns == UINT64_MAX) {
		/* Gap 3: long-running compute exempt from 5s hang clock, while
		 * still refreshing progress telemetry if fence/rptr moves. */
		if (u->user) {
			bool busy = amd_mes12_uq_user_busy(u->hw, &rptr,
			    &fence);
			bool moved = (rptr != u->prog_rptr ||
			    fence != u->prog_fence);
			if (moved) {
				u->prog_rptr = rptr;
				u->prog_fence = fence;
				u->prog_tick = ticks;
				c->power_progress = true;
				taskqueue_enqueue(taskqueue_thread,
				    &c->uq_power_task);
			} else if (!busy) {
				u->prog_tick = ticks;
			}
		} else if ((fence = amd_mes12_uq_fence(u->hw)) != u->prog_fence) {
			u->prog_fence = fence;
			u->prog_tick = ticks;
			c->mes_suspect = false;
			c->power_progress = true;
			taskqueue_enqueue(taskqueue_thread, &c->uq_power_task);
		}
		return;
	}
	if (u->user) {
		/* Behind (wptr not fetched, fence short of what the client
		 * emitted), and neither rptr nor fence moving. */
		bool busy = amd_mes12_uq_user_busy(u->hw, &rptr, &fence);
		bool moved = (rptr != u->prog_rptr ||
		    fence != u->prog_fence);
		if (moved) {
			u->prog_rptr = rptr;
			u->prog_fence = fence;
			u->prog_tick = ticks;
			c->power_progress = true;
			taskqueue_enqueue(taskqueue_thread, &c->uq_power_task);
			return;
		}
		if (!busy) {
			u->prog_tick = ticks;
			return;
		}
	} else if (u->n == 0)
		return;
	else if ((fence = amd_mes12_uq_fence(u->hw)) != u->prog_fence) {
		u->prog_fence = fence;
		u->prog_tick = ticks;
		c->mes_suspect = false;		/* the card runs work */
		c->power_progress = true;
		taskqueue_enqueue(taskqueue_thread, &c->uq_power_task);
		return;
	}
	if (u->watchdog_ns != 0)
		limit = MAX(1, (int)(((int64_t)u->watchdog_ns / 1000000 * hz) /
		    1000));
	else
		limit = MAX(1, (int)(((int64_t)sc->hang_ms * hz) / 1000));
	if (ticks - u->prog_tick < limit)
		return;
	device_printf(sc->dev, "si: uq%u hung%s: fence %u, no progress for "
	    "%d ms; its work fails, the queue is lost\n", slot,
	    u->user ? " (user mode)" : "", fence, sc->hang_ms);
	while (u->n > 0) {
		if (u->owed[u->head].so != NULL)
			amd_syncobj_fail(u->owed[u->head].so, EIO);
		u->owed[u->head].so = NULL;
		u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
		u->n--;
	}
	u->dead = true;
	u->evict = true;
	u->hung = true;
	c->uq_hangs++;
	sc->iso.hangs++;
	taskqueue_enqueue(taskqueue_thread, &c->uq_task);
}

static int si_vram_clear(struct atrium_amd_softc *, uint64_t, uint64_t);
static void si_iv(void *, const uint32_t *);
static void si_dummy_scrub(struct amd_si_client *);

/*
 * The last rung: a user queue that will not stop (its HQD stuck after a
 * reset: a CP-side fault). Shankar 2026-11-13: reset the GPU and bring it up
 * again rather than reset one MEC pipe (box runs 647da1b1/fdadff06: the
 * pipe reset left the MEC busy and wedged the pipe's other queues, the
 * kernel queue among them). Every queue's work fails (EIO); queues and VMs
 * that exist now stay lost until their fds close (their VMIDs and slots
 * stay taken until then, so nothing new shares them); new VMs and queues
 * run on the new card. If the re-init fails, the GPU stays lost, as before.
 * uq_sx held.
 */
static void
si_blame(struct amd_si_client *c, uid_t uid)
{
	struct atrium_amd_softc *sc = c->sc;
	struct si_blame *b, *old = NULL;
	int secs;
	u_int i;

	mtx_lock(&sc->lock);
	secs = sc->reset_lockout_s;
	sc->iso.resets_blamed++;
	if (uid == 0 || secs <= 0) {
		/* Root holds PRIV_DRIVER anyway; 0 turns the rule off. */
		mtx_unlock(&sc->lock);
		device_printf(sc->dev, "si: uid %u's queue forced a GPU reset "
		    "(no lockout: %s)\n", (u_int)uid, uid == 0 ? "root" :
		    "reset_lockout_s is 0");
		return;
	}
	for (i = 0, b = NULL; i < SI_BLAME_SLOTS; i++) {
		if (c->blame[i].used && c->blame[i].uid == uid) {
			b = &c->blame[i];
			break;
		}
		if (!c->blame[i].used || (int)(c->blame[i].until - ticks) <= 0)
			b = b != NULL ? b : &c->blame[i];
		else if (old == NULL || (int)(c->blame[i].until -
		    old->until) < 0)
			old = &c->blame[i];
	}
	if (b == NULL)
		b = old;
	b->used = true;
	b->uid = uid;
	b->until = ticks + secs * hz;
	mtx_unlock(&sc->lock);
	device_printf(sc->dev, "si: uid %u's queue forced a GPU reset: no new "
	    "queues for it for %d s\n", (u_int)uid, secs);
}

/* The caller's uid is locked out (sc->lock held). */
static bool
si_blamed(struct amd_si_client *c, uid_t uid)
{
	u_int i;

	mtx_assert(&c->sc->lock, MA_OWNED);
	for (i = 0; i < SI_BLAME_SLOTS; i++)
		if (c->blame[i].used && c->blame[i].uid == uid)
			return ((int)(c->blame[i].until - ticks) > 0);
	return (false);
}

static void
si_recover(struct amd_si_client *c, const char *why, uid_t blamed)
{
	struct atrium_amd_softc *sc = c->sc;
	struct amd_kq *kq;
	u_int i;
	int err;

	sx_assert(&c->uq_sx, SA_XLOCKED);
	amd_si_lose(sc, why);		/* the reset, bus mastering off */
	si_blame(c, blamed);
	/*
	 * The scrub engine off first: it waits out a range in progress (which
	 * fails at once now) that still uses the kernel queue (ce098609 took
	 * the queue first, so a running scrub could use a NULL queue).
	 */
	amd_vram_set_clear(sc, NULL);
	mtx_lock(&sc->lock);
	si_uq_lost_all(c);
	for (i = 0; i < AMD_UQ_SLOTS; i++)
		if (c->uq[i].busy) {
			c->uq[i].stale = true;
			c->uq[i].evict = false;
		}
	c->uq_cur = 0;
	for (i = 0; i < SI_VM_WORDS; i++)
		c->vm_lost[i] |= c->vmids[i];
	c->vmid = 0;
	c->last_seq = 0;
	c->last_ndw = 0;
	c->sig_n = 0;
	kq = c->kq;
	c->kq = NULL;
	mtx_unlock(&sc->lock);
	/* Off the old card: the IV consumer, the kernel queue. */
	amd_ih7_set_consumer(c->ih, NULL, NULL);
	c->ih = NULL;
	amd_mes12_kq_free_lost(kq);

	if ((err = amd_si_reinit(sc)) != 0)
		return;		/* lost: every call fails, closes free */
	c->ih = amd_si_ih(sc);
	if ((err = amd_si_gfx_hold(sc)) == 0) {
		err = amd_mes12_kq_open(amd_si_mes(sc), &kq);
		amd_si_gfx_release(sc);
	}
	if (err != 0) {
		device_printf(sc->dev, "si: no kernel queue after the GPU "
		    "re-init (%d); the GPU is lost\n", err);
		amd_si_lose(sc, "the kernel queue would not come up again");
		return;
	}
	mtx_lock(&sc->lock);
	c->kq = kq;
	c->broken = false;
	mtx_unlock(&sc->lock);
	amd_ih7_set_consumer(c->ih, si_iv, c);
	/* The scrub engine again (same card, same MC addresses: the attach
	 * self-test's pages may be a client's now, so it is not rerun). What
	 * failed to scrub before is retried. */
	if (sc->vram.inited)
		amd_vram_set_clear(sc, si_vram_clear);
	c->reinits++;
	device_printf(sc->dev, "si: GPU re-initialised (%ju so far): old "
	    "VMs (%u) and queues are lost (EIO) until closed; new ones run\n",
	    (uintmax_t)c->reinits, c->nvms);
}

/*
 * Take lost queues off MES now, not at their close: a faulted wave or a
 * hung CP keeps the engine busy (and the card's power up) for as long as
 * the queue stays mapped. The fd stays open and lost; its close frees.
 */
static void
si_uq_power_task(void *arg, int pending __unused)
{
	struct amd_si_client *c = arg;
	struct atrium_amd_softc *sc = c->sc;
	uint32_t depth = 0, rptr, fence;
	bool prog;
	u_int i;

	mtx_lock(&sc->lock);
	prog = c->power_progress;
	c->power_progress = false;
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		struct si_uq *u = &c->uq[i];
		if (u->hw == NULL || u->dead)
			continue;
		if (u->user) {
			if (amd_mes12_uq_user_busy(u->hw, &rptr, &fence))
				depth++;
		} else {
			uint32_t inflight = amd_mes12_uq_seq(u->hw) -
			    amd_mes12_uq_fence(u->hw);
			depth += inflight;
		}
	}
	mtx_unlock(&sc->lock);
	amd_si_power_note_submit(sc, depth, prog);
}

static void
si_uq_deadline_task(void *arg, int pending __unused)
{
	struct amd_si_client *c = arg;
	struct atrium_amd_softc *sc = c->sc;
	struct amd_uq *hw;
	u_int i;

	if (!amd_si_usable(sc))
		return;
	sx_slock(&c->evict_sx);
	if (amd_si_gfx_hold(sc) != 0) {
		sx_sunlock(&c->evict_sx);
		return;
	}
	sx_xlock(&c->uq_sx);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		struct si_uq *u = &c->uq[i];
		uint32_t target_prio = 0, fence;
		uint64_t target_pq = 0, target_gq = 0;
		bool do_boost = false, do_restore = false;

		mtx_lock(&sc->lock);
		hw = u->hw;
		if (hw != NULL && !u->dead && !u->stale &&
		    u->prio_tier == ATRIUM_GPU_PRIORITY_NORMAL) {
			fence = amd_mes12_uq_fence(hw);
			if (u->deadline_boosted &&
			    fence_passed(fence, u->deadline_seq)) {
				u->deadline_boosted = false;
				if (u->deadline_active) {
					do_restore = true;
					target_prio = u->mes_prio;
					target_pq = u->proc_quantum;
					target_gq = u->gang_quantum;
				}
			} else if (u->deadline_boosted && !u->deadline_active) {
				do_boost = true;
				target_prio = 3; /* MES_PRIORITY_LEVEL_HIGH */
				target_pq = 180000;
				target_gq = 20000;
			}
		}
		mtx_unlock(&sc->lock);
		if (!do_boost && !do_restore)
			continue;
		if (amd_mes12_uq_reconfigure(hw, target_prio, target_pq,
		    target_gq) == 0) {
			mtx_lock(&sc->lock);
			if (u->hw == hw)
				u->deadline_active = do_boost;
			mtx_unlock(&sc->lock);
		}
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
}

static void
si_uq_evict_task(void *arg, int pending __unused)
{
	struct amd_si_client *c = arg;
	struct atrium_amd_softc *sc = c->sc;
	struct amd_uq *hw;
	uid_t uid;
	u_int i;
	int err;
	bool hung, suspect;

	if (amd_si_gfx_hold(sc) != 0)
		return;
	sx_xlock(&c->uq_sx);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		mtx_lock(&sc->lock);
		hw = c->uq[i].evict ? c->uq[i].hw : NULL;
		uid = c->uq[i].ruid;
		hung = c->uq[i].hung;
		suspect = c->mes_suspect;
		c->uq[i].evict = false;
		mtx_unlock(&sc->lock);
		if (hw == NULL || !amd_si_usable(sc))
			continue;
		amd_gmc12_l2_note(c->gt, "evict task: start");
		err = amd_mes12_uq_evict(hw);
		if (err != 0) {
			si_recover(c, "a lost user queue that will not stop",
			    uid);
			break;
		}
		device_printf(sc->dev, "si: uq%u evicted (lost)\n", i);
		si_dummy_scrub(c);
		if (hung && suspect) {
			/* Box run 6e: after a refused SUSPEND every later
			 * queue hung, each removed fine, and the card never
			 * ran work again. Removal is not proof here. */
			mtx_lock(&sc->lock);
			c->mes_suspect = false;
			mtx_unlock(&sc->lock);
			si_recover(c, "a queue hung after MES refused a "
			    "suspend", uid);
			break;
		}
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
}

/*
 * After a queue lost to a fault: zero the hub's fault default page. Every
 * VM's faulting accesses go there (one page per hub), so a faulting write
 * of one VM would otherwise stay readable by another VM's faulting read.
 * Counted when it was not zero: si-client-test 17's proof that a faulting
 * write did land there.
 */
static void
si_dummy_scrub(struct amd_si_client *c)
{
	struct amd_gart *gt = c->gt;
	const volatile uint64_t *w;
	u_int i;

	if (gt == NULL || gt->dummy == NULL)
		return;
	w = gt->dummy;
	for (i = 0; i < PAGE_SIZE / 8; i++)
		if (w[i] != 0)
			break;
	if (i == PAGE_SIZE / 8)
		return;
	memset(gt->dummy, 0, PAGE_SIZE);
	wmb();
	mtx_lock(&c->sc->lock);
	c->sc->iso.dummy_dirty++;
	mtx_unlock(&c->sc->lock);
}

static bool
si_uq_any_busy(struct amd_si_client *c)
{
	uint32_t rptr, fence;
	u_int i;

	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		struct si_uq *u = &c->uq[i];
		if (u->hw == NULL)
			continue;
		if (u->n > 0 || u->deadline_boosted)
			return (true);
		if (u->user && !u->dead &&
		    amd_mes12_uq_user_busy(u->hw, &rptr, &fence))
			return (true);
	}
	return (false);
}

/*
 * The fallback: while a user queue owes completions, look at the fences
 * every 50 ms (or 500 ms when only idle user-mode queues remain), so a
 * missing EOP interrupt costs latency, not a hang. The counts tell the
 * box log which path retired them.
 */
static void
si_uq_poll(void *arg)
{
	struct amd_si_client *c = arg;
	u_int i;

	mtx_assert(&c->sc->lock, MA_OWNED);
	if (c->suspending)
		return;
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		c->uq_retired_poll += si_uq_retire(c, i);
		si_uq_hang_check(c, i);
	}
	if (si_uq_owes(c)) {
		int period = si_uq_any_busy(c) ? (hz / 20) : (hz / 2);
		callout_reset(&c->uq_poll, MAX(1, period), si_uq_poll, c);
	}
}


static void
si_iv_batch_end(struct amd_si_client *c)
{
	struct atrium_amd_softc *sc = c->sc;
	const u_int q = ATRIUM_AMD_COMPUTE_QID;
	uint32_t fence, eop = 0, status;
	uint64_t addr;
	bool fault = false, log, flog = false;
	int i;

	log = ppsratecheck(&c->log_last, &c->log_pps, 5);
	/* A fault always gets its line (address, VMID, decoded status) unless
	 * faults themselves arrive faster than 10 a second: box runs
	 * 05fdaebf and 955528b9 lost queues to faults with nothing logged. */
	if (c->b_fault != 0 || c->b_cperr != 0)
		flog = ppsratecheck(&c->flog_last, &c->flog_pps, 10);
	mtx_lock(&sc->lock);
	for (i = 0; i < ATRIUM_AMD_NHWQ; i++) {
		sc->ih_eop_ring[i] = 0;
		sc->ih_fault_ring[i] = 0;
	}
	if (c->b_fault != 0) {
		/* iso.vm_faults: counted once, by amd_fault_handler when the
		 * fault goes to it, else below. */
		/* Re-arm the latch (GC registers: valid while VMs hold
		 * GfxOff off, and only a VM's work can fault here). */
		if (flog)
			device_printf(sc->dev, "si: VM fault: %u IV(s) (%u "
			    "retry), VMIDs %#x, first VMID %u at %#jx\n",
			    c->b_fault, c->b_fault_retry, c->b_fault_vmids,
			    c->b_fault_vmid, (uintmax_t)c->b_fault_addr);
		if (c->nvms != 0 && amd_gmc12_fault_take(c->gt, &status,
		    &addr) && flog)
			amd_gmc12_fault_decode(c->gt, status, "client fault");
		if (c->b_fault_vmid != 0 && c->b_fault_vmid == c->last_vmid &&
		    c->kq != NULL && !fence_passed(amd_mes12_kq_fence(c->kq),
		    c->last_seq)) {
			sc->ih_fault_ring[q] = c->b_fault;
			sc->ih_fault_vmid[q] = c->b_fault_vmid;
			sc->ih_fault_page[q] = (uint32_t)(c->b_fault_addr >> 12);
			fault = true;
		} else if ((c->b_fault_vmids & 0xff00u) != 0) {
			si_uq_faulted(c, c->b_fault_vmids & 0xff00u, flog);
			amd_gmc12_l2_note(c->gt, "IH: queue marked lost");
		} else if (flog)
			device_printf(sc->dev, "si: VM fault on VMID %u at "
			    "%#jx, not the running submit's VMID %u\n",
			    c->b_fault_vmid, (uintmax_t)c->b_fault_addr,
			    c->last_vmid);
	}
	if (c->b_cperr != 0) {
		/* A bad opcode or privileged access in a client's stream:
		 * that queue is lost, as a fault (amdgpu resets the queue). */
		if (flog)
			device_printf(sc->dev, "si: %u CP error IV(s) (%s, ring "
			    "%#x): me1 HQDs %#x\n", c->b_cperr,
			    ((c->b_cperr_iv0 >> 8) & 0xff) == IH_SRC_CP_BAD_OPCODE ?
			    "bad opcode" : ((c->b_cperr_iv0 >> 8) & 0xff) ==
			    IH_SRC_CP_PRIV_REG ? "privileged register" :
			    "privileged instruction",
			    (c->b_cperr_iv0 >> 16) & 0xff, c->b_cperr_hqd);
		sc->iso.cp_errors += c->b_cperr;
		si_uq_cperr(c, c->b_cperr_hqd, flog);
	}
	if (c->kq != NULL && (c->b_eop != 0 || fault)) {
		fence = amd_mes12_kq_fence(c->kq);
		while (c->sig_n > 0 && fence_passed(fence, c->sig[c->sig_head])) {
			c->sig_head = (c->sig_head + 1) % ATRIUM_AMD_MAX_PENDING;
			c->sig_n--;
			eop++;
		}
	}
	/* User queues: an EOP names its queue by doorbell (5c-2b). */
	if (c->b_uq != 0 || c->b_uq_scan) {
		for (i = 0; i < AMD_UQ_SLOTS; i++)
			if (c->b_uq_scan || (c->b_uq & (1ull << i)) != 0)
				c->uq_retired_iv += si_uq_retire(c, i);
	}
	sc->ih_eop_ring[q] = eop;
	/* The fault first, so the completions it covers fail (EIO). */
	if (fault && sc->ih_handler[ATRIUM_AMD_IH_CAUSE_VM_FAULT] != NULL)
		sc->ih_handler[ATRIUM_AMD_IH_CAUSE_VM_FAULT](sc, c->b_fault);
	else
		sc->iso.vm_faults += c->b_fault;
	if (eop != 0 && sc->ih_handler[ATRIUM_AMD_IH_CAUSE_EOP] != NULL)
		sc->ih_handler[ATRIUM_AMD_IH_CAUSE_EOP](sc, eop);
	mtx_unlock(&sc->lock);
	if (c->b_sq != 0 && log)
		device_printf(sc->dev, "si: %u SQ interrupt message(s)\n",
		    c->b_sq);
	if (c->b_thermal != 0) {
		if (log)
			device_printf(sc->dev, "si: %u thermal/MP1 IV(s); "
			    "first: client %#x, src %#x, data0 %#x\n",
			    c->b_thermal, c->b_thermal_iv0 & 0xff,
			    (c->b_thermal_iv0 >> 8) & 0xff, c->b_thermal_iv4);
		amd_si_power_thermal_alert(sc, c->b_thermal_iv0,
		    c->b_thermal_iv4);
	}
	if (c->b_other != 0 && log)
		device_printf(sc->dev, "si: %u other IV(s); first: client "
		    "%#x, src %#x (%u), ring %#x, vmid %u, src_data[0] %#x\n",
		    c->b_other, c->b_other_iv0 & 0xff,
		    (c->b_other_iv0 >> 8) & 0xff, (c->b_other_iv0 >> 8) & 0xff,
		    (c->b_other_iv0 >> 16) & 0xff, (c->b_other_iv0 >> 24) & 0xf,
		    c->b_other_iv4);
	if (c->b_eop + c->b_fault + c->b_sq + c->b_thermal + c->b_other +
	    c->b_cperr != 0)
		atomic_add_int(&sc->irq_count, 1);
	if (c->b_uq_scan && log)
		device_printf(sc->dev, "si: EOP IV with src_data[0] %#x: no "
		    "queue of ours; checked every user queue\n",
		    c->b_unrouted_db);
	if (c->b_mes_q_db != 0 && log)
		device_printf(sc->dev, "si: MES queue notice (type 1) for "
		    "doorbell %#x\n", c->b_mes_q_db);
	c->b_mes_q_db = 0;
	c->b_eop = c->b_fault = c->b_sq = c->b_thermal = c->b_other = c->b_cperr = 0;
	c->b_thermal_iv0 = c->b_thermal_iv4 = 0;
	c->b_cperr_hqd = 0;
	c->b_fault_vmid = 0;
	c->b_uq = 0;
	c->b_uq_scan = false;
	c->b_fault_vmids = 0;
	c->b_fault_retry = 0;
}

/*
 * An EOP IV's src_data[0] is the RELEASE_MEM's INT_CTXID, which our
 * submits set: AMD_UQ_CTXID(doorbell) for a user queue (first box run:
 * the raw value is not the doorbell unless the packet puts it there),
 * AMD_KQ_CTXID for the kernel queue. Anything else checks every queue.
 */
/* A user queue's slot from its doorbell, or AMD_UQ_SLOTS. */
static uint32_t
si_db_slot(uint32_t db)
{
	if ((db & 0x3ffu) == 0 && db >= AMD_UQ_DOORBELL_USER(0) &&
	    db < AMD_UQ_DOORBELL_USER(AMD_UQ_SLOTS))
		return ((db >> 10) - 2u);		/* user mode */
	if (db >= AMD_UQ_GFX_DOORBELL(0) &&
	    db < AMD_UQ_GFX_DOORBELL(AMD_UQ_SLOTS) && (db & 1) == 0)
		return ((db - AMD_UQ_GFX_DOORBELL(0)) >> 1);	/* gfx */
	if (db >= AMD_UQ_DOORBELL(0) && db < AMD_UQ_DOORBELL(AMD_UQ_SLOTS) &&
	    (db & 1) == 0)
		return ((db - AMD_UQ_DOORBELL(0)) >> 1);
	return (AMD_UQ_SLOTS);
}

static void
si_iv_eop_route(struct amd_si_client *c, uint32_t ctx, uint32_t ring)
{
	uint32_t db, slot, type;

	if ((ctx & 0xff000000u) == AMD_UQ_CTXID_FLAG) {
		/* A client's RELEASE_MEM can put any value here, another
		 * queue's included: an EOP only makes us read that queue's
		 * fence, so a forged one retires nothing early. */
		db = ctx & 0x00ffffffu;
		slot = si_db_slot(db);
		if (slot < AMD_UQ_SLOTS) {
			c->b_uq |= 1ull << slot;
			c->uq_eop_routed++;
			if (!c->uq[slot].seen_eop) {
				c->uq[slot].seen_eop = true;
				device_printf(c->sc->dev, "si: uq%u: first EOP "
				    "IV, src_data[0] %#x\n", slot, ctx);
			}
			return;
		}
	}
	if (ctx == AMD_KQ_CTXID)
		return;
	/*
	 * An EOP from the MES pipe (me 3) is a MES host interrupt: bits
	 * 31:26 a type, 25:0 a payload (amdgpu_mes.h; 7 = debug message,
	 * 8 = API fence, AMD_MES_CTXID_FLAG). Seen on silicon: type 6,
	 * payload 0, once after each (re-)init's first ADD_QUEUE; type 1
	 * with a user queue's doorbell, when MES fails to preempt that queue
	 * (a hung or faulted queue's SUSPEND/REMOVE). Neither is a queue's
	 * own work; a type 1 makes us look at the queue it names. Type 0
	 * (a bare doorbell) is MES's SUSPEND/RESUME EOP, below.
	 */
	type = ctx >> 26;
	if (((ring >> 2) & 3) == 3 && type != 0) {
		c->mes_int[type < SI_MES_INT_TYPES ? type :
		    SI_MES_INT_TYPES - 1]++;
		if (type == SI_MES_INT_QUEUE) {
			db = ctx & 0x03ffffffu;
			slot = si_db_slot(db);
			if (slot < AMD_UQ_SLOTS)
				c->b_uq |= 1ull << slot;
			c->b_mes_q_db = db;
		}
		return;
	}
	/* A bare doorbell (no AMD_UQ_CTXID_FLAG): MES's EOP for a SUSPEND or
	 * RESUME of that queue (5d run: they track the free-rule preemptions
	 * one for one). Nothing of the queue's own work to retire. */
	if ((ctx & 0xff000000u) == 0 && si_db_slot(ctx) < AMD_UQ_SLOTS) {
		c->uq_eop_preempt++;
		return;
	}
	/* MES's own scheduler EOPs (seen on silicon: 0x2000000b,
	 * 0x20000002, 0x20000003): not a queue of ours, nothing to scan. */
	if ((ctx & 0xff000000u) == AMD_MES_CTXID_FLAG) {
		c->uq_eop_mes++;
		return;
	}
	c->uq_eop_unrouted++;
	c->b_uq_scan = true;
	c->b_unrouted_db = ctx;
	for (slot = 0; slot < SI_UNROUTED_KEEP; slot++) {
		if (c->unr_cnt[slot] != 0 && c->unr_val[slot] != ctx)
			continue;
		c->unr_val[slot] = ctx;
		c->unr_ring[slot] = ring;
		c->unr_cnt[slot]++;
		break;
	}
}

static void
si_iv(void *arg, const uint32_t *iv)
{
	struct amd_si_client *c = arg;
	uint32_t client, src;

	if (iv == NULL) {
		si_iv_batch_end(c);
		return;
	}
	client = iv[0] & 0xff;
	src = (iv[0] >> 8) & 0xff;
	if (client == IH_CLIENT_GRBM_CP && src == IH_SRC_CP_EOP) {
		c->b_eop++;
		si_iv_eop_route(c, iv[4], (iv[0] >> 16) & 0xff);
	}
	else if (client == IH_CLIENT_GFX && src == IH_SRC_UTCL2_FAULT) {
		/* gmc_v12_0_process_interrupt: VMID in dword 0, the page in
		 * data 0 and bits 47:44 in data 1. */
		c->b_fault_vmids |= 1u << ((iv[0] >> 24) & 0xf);
		if ((iv[5] & 0x80) != 0)
			c->b_fault_retry++;
		if (c->b_fault++ == 0) {
			c->b_fault_vmid = (iv[0] >> 24) & 0xf;
			c->b_fault_addr = (uint64_t)iv[4] << 12 |
			    (uint64_t)(iv[5] & 0xf) << 44;
		}
	} else if (client == IH_CLIENT_GFX && src == IH_SRC_SQ_INTERRUPT)
		c->b_sq++;
	else if (client == IH_CLIENT_GRBM_CP && (src == IH_SRC_CP_BAD_OPCODE ||
	    src == IH_SRC_CP_PRIV_REG || src == IH_SRC_CP_PRIV_INSTR)) {
		u_int ring = (iv[0] >> 16) & 0xff;

		if (c->b_cperr++ == 0)
			c->b_cperr_iv0 = iv[0];
		if (((ring & 0x0c) >> 2) == 1)		/* MEC1: user queues */
			c->b_cperr_hqd |= 1u << ((ring & 3) * 8 +
			    ((ring & 0x70) >> 4));
	} else if (client == IH_CLIENT_THM ||
	    (client == IH_CLIENT_MP1 && src != IH_SRC_MP1_SWINT)) {
		if (c->b_thermal++ == 0) {
			c->b_thermal_iv0 = iv[0];
			c->b_thermal_iv4 = iv[4];
		}
	} else if (c->b_other++ == 0) {
		c->b_other_iv0 = iv[0];
		c->b_other_iv4 = iv[4];
	}
}

/* ---- queue hardware for rs/queue.rs (via cp.c and queue.c) ---- */

int
amd_si_q_program(struct atrium_amd_softc *sc, uint64_t ring_va,
    uint32_t engine, uint16_t vmid, uint32_t *doorbell_off)
{
	struct amd_si_client *c = sc->si_client;

	/*
	 * 5c-2b: client work runs on its own MES user queue (QUEUE_CREATE,
	 * QUEUE_SUBMIT on the queue fd). The kernel queue is the kernel's.
	 */
	if (!si_legacy_submit)
		return (EOPNOTSUPP);
	if (engine != ATRIUM_GPU_ENGINE_COMPUTE)
		return (EOPNOTSUPP);
	if (c == NULL || c->kq == NULL || !amd_si_usable(sc))
		return (ENXIO);
	if (vmid < SI_KVMID_FIRST || vmid > SI_KVMID_LAST || (ring_va & 3))
		return (EINVAL);
	mtx_lock(&sc->lock);
	if (c->broken) {
		mtx_unlock(&sc->lock);
		return (EIO);
	}
	c->ring_va = ring_va;
	c->vmid = vmid;
	mtx_unlock(&sc->lock);
	*doorbell_off = 0;
	return (0);
}

void
amd_si_q_kick(struct atrium_amd_softc *sc, uint32_t n_dwords, bool signalled)
{
	struct amd_si_client *c = sc->si_client;
	uint32_t seq;
	int err;

	if (c == NULL || c->kq == NULL)
		return;
	mtx_lock(&sc->lock);
	if (c->vmid == 0 || c->broken) {
		err = ENXIO;
	} else if (signalled && c->sig_n >= ATRIUM_AMD_MAX_PENDING) {
		err = EBUSY;
	} else if ((err = amd_mes12_kq_submit(c->kq, c->ring_va, n_dwords,
	    c->vmid, &seq)) == 0) {
		if (signalled) {
			c->sig[(c->sig_head + c->sig_n) %
			    ATRIUM_AMD_MAX_PENDING] = seq;
			c->sig_n++;
		}
		c->last_vmid = c->vmid;
		c->last_seq = seq;
		c->last_ndw = n_dwords;
	}
	mtx_unlock(&sc->lock);
	/* Not run: what it owes never retires, and the watchdog stops the
	 * queue after hang_ms (the submitter sees EIO). */
	if (err != 0)
		device_printf(sc->dev, "si: submit not run (%d)\n", err);
}

/*
 * The front-end's read pointer: the last submit's length once its fence
 * landed, 0 before. So the queue is "fetching" until the work is done.
 */
uint32_t
amd_si_q_rptr(struct atrium_amd_softc *sc, uint32_t qid)
{
	struct amd_si_client *c = sc->si_client;
	uint32_t r = 0;

	if (c == NULL || c->kq == NULL || qid != ATRIUM_AMD_COMPUTE_QID)
		return (0);
	mtx_lock(&sc->lock);
	if (c->last_seq == 0 || fence_passed(amd_mes12_kq_fence(c->kq),
	    c->last_seq))
		r = c->last_ndw;
	mtx_unlock(&sc->lock);
	return (r);
}

/*
 * Stop the queue (a fault, a hang, the VM going away, detach): drop what
 * it owed (the front-end fails those completions) and make sure nothing of
 * the last submit still runs. If its fence has not landed, kill the waves
 * of its VMID and wait for the fence; if it still does not come, map the
 * queue afresh.
 */
void
amd_si_q_stop(struct atrium_amd_softc *sc, uint32_t qid)
{
	struct amd_si_client *c = sc->si_client;
	uint32_t seq;
	uint16_t vmid;
	int us, err;

	if (c == NULL || c->kq == NULL || qid != ATRIUM_AMD_COMPUTE_QID)
		return;
	mtx_lock(&sc->lock);
	c->vmid = 0;
	c->sig_n = 0;
	vmid = c->last_vmid;
	seq = c->last_seq;
	mtx_unlock(&sc->lock);
	if (seq == 0 || fence_passed(amd_mes12_kq_fence(c->kq), seq))
		return;
	if (!amd_si_usable(sc))
		return;
	if (amd_si_gfx_hold(sc) != 0)
		return;
	err = amd_gfx12_sq_kill_vmid(sc, vmid);
	for (us = 0; us < SI_STOP_WAIT_US &&
	    !fence_passed(amd_mes12_kq_fence(c->kq), seq); us += 100)
		DELAY(100);
	if (fence_passed(amd_mes12_kq_fence(c->kq), seq)) {
		device_printf(sc->dev, "si: queue stopped: VMID %u's waves "
		    "killed (%d), fence %u after %d us\n", vmid, err, seq, us);
	} else {
		amd_mes12_kq_report(c->kq, "stop: no fence after wave kill");
		err = amd_mes12_kq_reset(c->kq);
		mtx_lock(&sc->lock);
		c->last_seq = 0;
		c->last_ndw = 0;
		c->broken = err != 0;
		mtx_unlock(&sc->lock);
		device_printf(sc->dev, "si: queue %s\n", err == 0 ?
		    "mapped afresh" : "could not be recovered; submits fail "
		    "until detach");
	}
	amd_si_gfx_release(sc);
}

/* The VM's VMID points at nothing: every access by it faults. */
void
amd_si_vm_unbind(struct atrium_amd_softc *sc, uint16_t vmid)
{
	struct amd_si_client *c = sc->si_client;
	int err;

	/* 6b: client VMs are bound to no kernel VMID (MES binds them to
	 * its own when a queue has work); only the retired 5c-2a path did. */
	if (!si_legacy_submit)
		return;
	if (c == NULL || vmid < SI_KVMID_FIRST || vmid > SI_KVMID_LAST ||
	    !amd_si_usable(sc))
		return;
	if ((err = amd_gmc12_vm_bind(c->gt, vmid, NULL)) != 0)
		device_printf(sc->dev, "si: VMID %u unbind failed (%d)\n",
		    vmid, err);
}

/* ---- client queue fds on MES user queues (5c-2b; rs/uqueue.rs) ---- */

/* The VMs (SI_VM_BIT of their ids) with a live (or leaked) user queue. */
static uint64_t
si_uq_vmids_locked(struct amd_si_client *c)
{
	uint64_t mask = 0;
	u_int i;

	for (i = 0; i < AMD_UQ_SLOTS; i++)
		if (c->uq[i].busy && c->uq[i].kvmid != 0)
			mask |= SI_VM_BIT(c->uq[i].kvmid);
	return (mask);
}

/* Whether VM `id` has a live (or leaked) user queue: exact. */
static bool
si_vm_has_uq_locked(struct amd_si_client *c, u_int id)
{
	u_int i;

	for (i = 0; i < AMD_UQ_SLOTS; i++)
		if (c->uq[i].busy && c->uq[i].kvmid == id)
			return (true);
	return (false);
}

uint64_t
amd_si_uq_vmids(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc->si_client;
	uint64_t mask;

	if (!amd_is_si(sc) || c == NULL)
		return (0);
	mtx_lock(&sc->lock);
	mask = si_uq_vmids_locked(c);
	mtx_unlock(&sc->lock);
	return (mask);
}

/*
 * A PTE of VM `id` changed: while one of its queues may run under a MES
 * VMID (8-15), flush those (MES does not tell us which; the flush is per
 * VMID, so flush them all). With no queue nothing holds its translations:
 * a queue's removal flushed them all (uq2_unmap_vm), and the VM is bound
 * to no other context (6b).
 */
static int
si_vm_flush(struct amd_si_client *c, uint16_t id)
{
	u_int vmid;
	bool has;
	int err = 0;

	mtx_lock(&c->sc->lock);
	has = si_vm_has_uq_locked(c, id);
	mtx_unlock(&c->sc->lock);
	if (has) {
		if ((err = amd_si_gfx_hold(c->sc)) != 0)
			return (err);
		for (vmid = 8; vmid < 16; vmid++)
			if (amd_gmc12_vm_flush(c->gt, vmid) != 0)
				err = ETIMEDOUT;
		amd_si_gfx_release(c->sc);
	}
	return (err);
}

/*
 * HW CWSR readiness gate (Gap 3): arming RDNA4 CWSR in MES/MQD requires the
 * MIT-licensed `v12_structs.h` MQD field offsets (`cp_hqd_ctx_save_base_address_*`,
 * `cp_hqd_cntl_stack_*`, `cp_hqd_wg_state_offset`), `mes_v12_api_def.h`
 * (`tba_addr`/`tma_addr`), and the RDNA4 CWSR trap-handler shader binary (TBA).
 * Until those files are imported (compile-gated under `ATRIUM_MES12_CWSR_HW`),
 * return 0 so clients are never charged 256 KiB of VRAM quota for un-armed CWSR
 * buffers while keeping the full dynamic attach/quota path wired.
 */
int
amd_rs_cwsr_ready(struct atrium_amd_softc *sc)
{
#ifdef ATRIUM_MES12_CWSR_HW
	return (sc != NULL && amd_is_si(sc) ? 1 : 0);
#else
	(void)sc;
	return (0);
#endif
}

int
amd_si_uq_create2(struct atrium_amd_softc *sc, struct atrium_amd_vm *vm,
    uint32_t tier, uint32_t mes_prio, uint64_t proc_quantum,
    uint64_t gang_quantum, uint32_t max_inflight, int long_running,
    int alloc_cwsr, int gfx, uint8_t *upg, uint64_t upa, int *slotp)
{
	struct amd_si_client *c = sc->si_client;
	struct amd_uq *hw;
	struct si_uq *u;
	uint64_t cwsr_off = 0, cwsr_bytes = 0, cwsr_va = 0;
	u_int slot;
	int err;

	if (!amd_is_si(sc))
		return (EOPNOTSUPP);
	if (c == NULL || !amd_si_usable(sc))
		return (ENXIO);
	if (vm->hw12 == NULL || vm->vmid == 0 || vm->vmid >= SI_VM_IDS)
		return (EINVAL);
	if (alloc_cwsr != 0 && amd_rs_cwsr_ready(sc) != 0 && sc->vram.inited) {
		cwsr_bytes = ATRIUM_AMD_CWSR_SAVE_BYTES;
		if (amd_vram_alloc(sc, cwsr_bytes, 0, &cwsr_off) != 0)
			return (ENOMEM);
	}
	sx_slock(&c->evict_sx);
	if ((err = amd_si_gfx_hold(sc)) != 0) {
		sx_sunlock(&c->evict_sx);
		if (cwsr_bytes != 0)
			amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (err);
	}
	sx_xlock(&c->uq_sx);
	mtx_lock(&sc->lock);
	if (si_vm_lost(c, vm->vmid)) {
		/* A VM of a generation a GPU re-init ended. */
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		if (cwsr_bytes != 0)
			amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (EIO);
	}
	if (si_blamed(c, curthread->td_ucred->cr_ruid)) {
		/* Its queue forced a GPU reset a short while ago. */
		sc->iso.lockout_refused++;
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		if (cwsr_bytes != 0)
			amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (EPERM);
	}
	for (slot = 0; slot < AMD_UQ_SLOTS; slot++)
		if (!c->uq[slot].busy)
			break;
	if (slot == AMD_UQ_SLOTS) {
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		if (cwsr_bytes != 0)
			amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (ENOSPC);
	}
	if (cwsr_bytes != 0)
		cwsr_va = SI_CWSR_VA_BASE + (uint64_t)slot * cwsr_bytes;
	u = &c->uq[slot];
	memset(u, 0, sizeof(*u));
	u->busy = true;
	u->kvmid = vm->vmid;
	u->jail_id = vm->jail_id;
	u->ruid = curthread->td_ucred->cr_ruid;
	u->prio_tier = tier;
	u->mes_prio = mes_prio;
	u->weight = 100;
	u->max_inflight = max_inflight != 0 &&
	    max_inflight <= ATRIUM_AMD_MAX_PENDING ?
	    max_inflight : ATRIUM_AMD_SI_MAX_PENDING;
	u->proc_quantum = proc_quantum;
	u->gang_quantum = gang_quantum;
	u->long_running = long_running != 0;
	u->cwsr_vram_off = cwsr_off;
	u->cwsr_bytes = cwsr_bytes;
	mtx_unlock(&sc->lock);

	if (c->uq_cur == 0)
		amd_mes12_uq_ints(amd_si_mes(sc), true, c->uq_int_saved);
	err = amd_mes12_uq_create(amd_si_mes(sc), vm->hw12, vm->vmid, slot,
	    SI_UQ_VA + slot * SI_UQ_VA_STRIDE, mes_prio, proc_quantum,
	    gang_quantum, cwsr_off, cwsr_bytes, cwsr_va, gfx != 0, upg,
	    (vm_paddr_t)upa, &hw);
	mtx_lock(&sc->lock);
	if (err != 0) {
		u->busy = false;
		u->kvmid = 0;
		u->cwsr_vram_off = 0;
		u->cwsr_bytes = 0;
	} else {
		u->hw = hw;
		u->user = upg != NULL;
		u->prog_tick = ticks;
		c->uq_live++;
		c->uq_cur++;
		/* User mode: the hang clock runs for as long as it lives. */
		if (u->user && !callout_pending(&c->uq_poll))
			callout_reset(&c->uq_poll, hz / 20, si_uq_poll, c);
	}
	mtx_unlock(&sc->lock);
	if (err != 0 && c->uq_cur == 0)
		amd_mes12_uq_ints(amd_si_mes(sc), false, c->uq_int_saved);
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
	if (err != 0 && cwsr_bytes != 0)
		amd_vram_free(sc, cwsr_off, cwsr_bytes);
	if (err == 0)
		*slotp = (int)slot;
	return (err);
}

int
amd_si_uq_attach_cwsr(struct atrium_amd_softc *sc, int slot,
    uint64_t cwsr_bytes)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct si_uq *u;
	struct amd_uq *hw;
	uint64_t cwsr_off = 0, cwsr_va;
	int err, held;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS ||
	    cwsr_bytes == 0 || (cwsr_bytes & PAGE_MASK) != 0)
		return (EINVAL);
	if (amd_rs_cwsr_ready(sc) == 0)
		return (EOPNOTSUPP);
	if (!amd_si_usable(sc) || !sc->vram.inited)
		return (ENXIO);
	if (amd_vram_alloc(sc, cwsr_bytes, 0, &cwsr_off) != 0)
		return (ENOMEM);
	sx_slock(&c->evict_sx);
	held = amd_si_gfx_hold(sc);
	if (held != 0) {
		sx_sunlock(&c->evict_sx);
		amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (held);
	}
	sx_xlock(&c->uq_sx);
	mtx_lock(&sc->lock);
	u = &c->uq[slot];
	hw = u->hw;
	if (hw == NULL || u->dead || u->stale) {
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (EIO);
	}
	if (u->cwsr_bytes != 0) {
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		amd_vram_free(sc, cwsr_off, cwsr_bytes);
		return (0);
	}
	mtx_unlock(&sc->lock);
	cwsr_va = SI_CWSR_VA_BASE + (uint64_t)slot * cwsr_bytes;
	err = amd_mes12_uq_attach_cwsr(hw, cwsr_off, cwsr_bytes, cwsr_va);
	if (err == 0) {
		mtx_lock(&sc->lock);
		u->cwsr_vram_off = cwsr_off;
		u->cwsr_bytes = cwsr_bytes;
		mtx_unlock(&sc->lock);
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
	if (err != 0)
		amd_vram_free(sc, cwsr_off, cwsr_bytes);
	return (err);
}

int
amd_si_uq_create(struct atrium_amd_softc *sc, struct atrium_amd_vm *vm,
    uint32_t prio, int gfx, uint8_t *upg, uint64_t upa, int *slotp)
{
	return (amd_si_uq_create2(sc, vm, 1u, prio + 1u, 100000, 10000,
	    ATRIUM_AMD_SI_MAX_PENDING, 0, 0, gfx, upg, upa, slotp));
}

/*
 * The queue fd's last close. What has fenced is signalled, the rest is
 * cancelled (ECANCELED), then the queue comes off MES. EBUSY: MES kept it;
 * its memory stays allocated and the slot taken, and the caller keeps the
 * VM (its page tables) alive for good.
 */
int
amd_si_uq_destroy(struct atrium_amd_softc *sc, int slot)
{
	struct amd_si_client *c = sc->si_client;
	struct si_uq *u;
	struct amd_uq *hw;
	uint64_t submits, cwsr_off = 0, cwsr_bytes = 0;
	uint16_t kvmid;
	u_int done;
	bool stale;
	int err, held;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (EINVAL);
	u = &c->uq[slot];
	sx_slock(&c->evict_sx);
	held = amd_si_gfx_hold(sc);
	sx_xlock(&c->uq_sx);
	mtx_lock(&sc->lock);
	done = si_uq_retire(c, slot);
	c->uq_retired_iv += done;
	while (u->n > 0) {
		if (u->owed[u->head].so != NULL)
			amd_syncobj_fail(u->owed[u->head].so, ECANCELED);
		u->owed[u->head].so = NULL;
		u->head = (u->head + 1) % ATRIUM_AMD_MAX_PENDING;
		u->n--;
	}
	hw = u->hw;
	u->hw = NULL;
	kvmid = u->kvmid;
	submits = u->submits;
	stale = u->stale;
	cwsr_off = u->cwsr_vram_off;
	cwsr_bytes = u->cwsr_bytes;
	mtx_unlock(&sc->lock);
	if (hw == NULL) {
		sx_xunlock(&c->uq_sx);
		if (held == 0)
			amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		return (EINVAL);
	}
	if (stale) {
		/* Of a generation a GPU re-init ended: nothing of it is on
		 * the card any more. */
		amd_mes12_uq_free_lost(hw, sc->dev);
		err = 0;
	} else if (!amd_si_usable(sc)) {
		/* Lost or failing: make sure it is reset with DMA off. */
		amd_si_lose(sc, "card not usable at a queue's close");
		amd_mes12_uq_free_lost(hw, sc->dev);
		err = 0;
	} else if ((err = amd_mes12_uq_destroy(hw, kvmid)) != 0) {
		/*
		 * The queue will not stop (its HQD stuck: a CP-side fault):
		 * the last rung resets the card and brings it up again. The
		 * reset is what lets its memory go.
		 */
		si_recover(c, "a user queue that will not stop", u->ruid);
		mtx_lock(&sc->lock);
		stale = u->stale;
		mtx_unlock(&sc->lock);
		amd_mes12_uq_free_lost(hw, sc->dev);
		err = 0;
	}
	device_printf(sc->dev, "si: uq%d closed: %ju submits; EOP IVs "
	    "routed %ju, unrouted %ju, MES own %ju, MES preemption %ju; "
	    "retired by IV %ju, by poll %ju; queues lost to faults %ju, "
	    "hangs %ju; preempted for frees %ju (failed %ju)\n",
	    slot, (uintmax_t)submits, (uintmax_t)c->uq_eop_routed,
	    (uintmax_t)c->uq_eop_unrouted, (uintmax_t)c->uq_eop_mes,
	    (uintmax_t)c->uq_eop_preempt,
	    (uintmax_t)c->uq_retired_iv,
	    (uintmax_t)c->uq_retired_poll, (uintmax_t)c->uq_faults,
	    (uintmax_t)c->uq_hangs, (uintmax_t)c->uq_preempts,
	    (uintmax_t)c->uq_preempt_fails);
	if (c->unr_cnt[0] != 0)
		device_printf(sc->dev, "si: unrouted EOP src_data[0] (ring): "
		    "%#x (%#x) x%ju, %#x (%#x) x%ju, %#x (%#x) x%ju, "
		    "%#x (%#x) x%ju\n",
		    c->unr_val[0], c->unr_ring[0], (uintmax_t)c->unr_cnt[0],
		    c->unr_val[1], c->unr_ring[1], (uintmax_t)c->unr_cnt[1],
		    c->unr_val[2], c->unr_ring[2], (uintmax_t)c->unr_cnt[2],
		    c->unr_val[3], c->unr_ring[3], (uintmax_t)c->unr_cnt[3]);
	device_printf(sc->dev, "si: MES host interrupts by type: 1 x%ju, "
	    "6 x%ju, 7 x%ju, 8 x%ju, other x%ju\n",
	    (uintmax_t)c->mes_int[1], (uintmax_t)c->mes_int[6],
	    (uintmax_t)c->mes_int[7], (uintmax_t)c->mes_int[8],
	    (uintmax_t)(c->mes_int[2] + c->mes_int[3] +
	    c->mes_int[4] + c->mes_int[5] + c->mes_int[9] + c->mes_int[10] +
	    c->mes_int[11] + c->mes_int[12] + c->mes_int[13] +
	    c->mes_int[14] + c->mes_int[15]));
	if (err == 0) {
		mtx_lock(&sc->lock);
		u->busy = false;
		u->kvmid = 0;
		u->stale = false;
		u->cwsr_vram_off = 0;
		u->cwsr_bytes = 0;
		c->uq_live--;
		if (!stale)
			c->uq_cur--;
		mtx_unlock(&sc->lock);
		if (cwsr_bytes != 0)
			amd_vram_free(sc, cwsr_off, cwsr_bytes);
		if (!stale && c->uq_cur == 0 && amd_si_usable(sc))
			amd_mes12_uq_ints(amd_si_mes(sc), false,
			    c->uq_int_saved);
	}
	sx_xunlock(&c->uq_sx);
	if (held == 0)
		amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
	return (err);
}

int
amd_si_uq_submit(struct atrium_amd_softc *sc, int slot, uint64_t ib,
    uint32_t ib_dw, struct atrium_amd_syncobj *so, uint64_t value,
    uint64_t *seqno)
{
	if (so == NULL)
		return (amd_si_uq_submit_multi(sc, slot, ib, ib_dw, NULL, NULL,
		    0, 0, seqno));
	return (amd_si_uq_submit_multi(sc, slot, ib, ib_dw, &so, &value, 1,
	    0, seqno));
}

int
amd_si_uq_submit_multi(struct atrium_amd_softc *sc, int slot, uint64_t ib,
    uint32_t ib_dw, struct atrium_amd_syncobj *const *sos,
    const uint64_t *values, uint32_t n_out, uint64_t deadline_ns,
    uint64_t *seqno)
{
	struct amd_si_client *c = sc->si_client;
	struct si_uq *u;
	uint32_t i, seq, cap, hw_inflight = 0, total_depth = 0;
	bool submitted = false;
	int err;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS ||
	    n_out > ATRIUM_AMD_MAX_PENDING)
		return (EINVAL);
	u = &c->uq[slot];
	mtx_lock(&sc->lock);
	cap = u->max_inflight != 0 && u->max_inflight <= ATRIUM_AMD_MAX_PENDING ?
	    u->max_inflight : ATRIUM_AMD_SI_MAX_PENDING;
	if (u->hw == NULL)
		err = ENXIO;
	else if (u->user)
		err = EOPNOTSUPP;		/* the client rings it itself */
	else if (u->dead || !amd_si_usable(sc))
		err = EIO;
	else {
		hw_inflight = amd_mes12_uq_seq(u->hw) - amd_mes12_uq_fence(u->hw);
		if (hw_inflight >= cap ||
		    (n_out > 0 && u->n + n_out > cap)) {
			(void)si_uq_retire(c, slot);
			hw_inflight = amd_mes12_uq_seq(u->hw) -
			    amd_mes12_uq_fence(u->hw);
		}
		if (hw_inflight >= cap ||
		    (n_out > 0 && u->n + n_out > cap))
			err = EBUSY;
		else if ((err = amd_mes12_uq_submit(u->hw, ib, ib_dw, &seq)) ==
		    0) {
			submitted = true;
			u->submits++;
			*seqno = u->submits;
			if (n_out > 0) {
				if (u->n == 0) {
					u->prog_fence = amd_mes12_uq_fence(u->hw);
					u->prog_tick = ticks;
				}
				for (i = 0; i < n_out; i++) {
					u->owed[(u->head + u->n) %
					    ATRIUM_AMD_MAX_PENDING] =
					    (struct si_uq_owed){
						sos[i], values[i], seq
					    };
					u->n++;
					if (sos[i] != NULL)
						amd_syncobj_hint_uq(sos[i],
						    slot, seq);
				}
				if (!callout_pending(&c->uq_poll))
					callout_reset(&c->uq_poll, hz / 20,
					    si_uq_poll, c);
			}
			if (c->deadline_window_ns != 0 && deadline_ns != 0 &&
			    deadline_ns <= c->deadline_window_ns &&
			    u->prio_tier == ATRIUM_GPU_PRIORITY_NORMAL) {
				u->deadline_seq = seq;
				u->deadline_boosted = true;
				taskqueue_enqueue(taskqueue_thread,
				    &c->uq_deadline_task);
				if (!callout_pending(&c->uq_poll))
					callout_reset(&c->uq_poll, hz / 20,
					    si_uq_poll, c);
			}
			for (i = 0; i < AMD_UQ_SLOTS; i++) {
				if (c->uq[i].hw != NULL && !c->uq[i].dead)
					total_depth += amd_mes12_uq_seq(
					    c->uq[i].hw) -
					    amd_mes12_uq_fence(c->uq[i].hw);
			}
		}
	}
	mtx_unlock(&sc->lock);
	if (submitted)
		amd_si_power_note_submit(sc, total_depth, true);
	return (err);
}

void
amd_si_client_suspend(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc->si_client;

	if (c == NULL)
		return;
	mtx_lock(&sc->lock);
	c->suspending = true;
	mtx_unlock(&sc->lock);
	callout_drain(&c->uq_poll);
}

void
amd_si_client_resume(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc->si_client;

	if (c == NULL)
		return;
	mtx_lock(&sc->lock);
	c->suspending = false;
	c->ih = amd_si_ih(sc);
	if (si_uq_owes(c) && !callout_pending(&c->uq_poll))
		callout_reset(&c->uq_poll, hz / 2, si_uq_poll, c);
	mtx_unlock(&sc->lock);
}

int
amd_si_uq_try_retire(struct atrium_amd_softc *sc, int slot, uint32_t seq)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct si_uq *u;
	u_int n = 0;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (0);
	if (!mtx_trylock(&sc->lock))
		return (0);
	u = &c->uq[slot];
	if (u->hw != NULL && !u->dead && u->n > 0 &&
	    fence_passed(amd_mes12_uq_fence(u->hw), seq)) {
		n = si_uq_retire(c, slot);
		c->uq_retired_poll += n;
	}
	mtx_unlock(&sc->lock);
	return ((int)n);
}

/*
 * The free rule (spec §4.5.1 step 4): a BO of the VMs in `mask` (SI_VM_BIT
 * of their ids) lost its PTEs, flushed on every MES VMID. Preempt each of their
 * user queues once (MES SUSPEND to a kernel fence, then RESUME), so what
 * they had in flight is done with the old translations. Returns the VMIDs
 * not proven that way (a queue MES would not suspend, a lost queue, a
 * leaked one): the BO waits for their queues to go (defer.rs).
 */
uint64_t
amd_si_uq_preempt(struct atrium_amd_softc *sc, uint64_t mask)
{
	struct amd_si_client *c = sc->si_client;
	struct amd_uq *hw;
	uint64_t left = 0, bit;
	u_int i;
	bool busy, dead;
	int err;

	if (!amd_is_si(sc) || c == NULL)
		return (mask);
	/*
	 * Work the PTE change just cut off may have faulted a moment ago
	 * (box run 048af0f9, test 19: the fault IV was handled 55 us after
	 * the fault, after this loop had read the queue as alive). MES
	 * refuses to SUSPEND a faulted queue, and the next queue on that
	 * pipe then hung. So take what the IH holds first: a queue marked
	 * dead here is not suspended, only left for its close.
	 */
	DELAY(SI_PREEMPT_IH_US);
	if (amd_si_gfx_hold(sc) != 0)
		return (mask);
	sx_xlock(&c->uq_sx);		/* c->ih changes only under it */
	amd_ih7_consume_now(c->ih);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		mtx_lock(&sc->lock);
		bit = c->uq[i].kvmid != 0 ? SI_VM_BIT(c->uq[i].kvmid) : 0;
		busy = c->uq[i].busy && (mask & bit) != 0;
		hw = c->uq[i].hw;
		dead = c->uq[i].dead;
		mtx_unlock(&sc->lock);
		if (!busy)
			continue;
		if (hw == NULL || dead || !amd_si_usable(sc)) {
			left |= bit;
			continue;
		}
		err = amd_mes12_uq_preempt(hw);
		mtx_lock(&sc->lock);
		if (err != 0) {
			left |= bit;
			c->uq_preempt_fails++;
			/* Refused because the queue faulted meanwhile: known,
			 * its close removes it. Otherwise MES is suspect. */
			if (!c->uq[i].dead)
				c->mes_suspect = true;
		} else
			c->uq_preempts++;
		mtx_unlock(&sc->lock);
		if (err != 0)
			device_printf(sc->dev, "si: uq%u could not be preempted "
			    "(%d); the BO waits for its queues to close\n", i,
			    err);
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	return (left);
}

int
amd_si_uq_set_sched(struct atrium_amd_softc *sc, int slot, uint32_t tier,
    uint32_t mes_prio, uint64_t proc_quantum, uint64_t gang_quantum,
    uint32_t weight)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct si_uq *u;
	struct amd_uq *hw;
	int err, held;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (EINVAL);
	if (!amd_si_usable(sc))
		return (ENXIO);
	sx_slock(&c->evict_sx);
	held = amd_si_gfx_hold(sc);
	if (held != 0) {
		sx_sunlock(&c->evict_sx);
		return (held);
	}
	sx_xlock(&c->uq_sx);
	mtx_lock(&sc->lock);
	u = &c->uq[slot];
	hw = u->hw;
	if (hw == NULL || u->dead || u->stale) {
		mtx_unlock(&sc->lock);
		sx_xunlock(&c->uq_sx);
		amd_si_gfx_release(sc);
		sx_sunlock(&c->evict_sx);
		return (EIO);
	}
	mtx_unlock(&sc->lock);
	err = amd_mes12_uq_reconfigure(hw, mes_prio, proc_quantum, gang_quantum);
	if (err == 0) {
		mtx_lock(&sc->lock);
		u->prio_tier = tier;
		u->mes_prio = mes_prio;
		u->proc_quantum = proc_quantum;
		u->gang_quantum = gang_quantum;
		u->weight = weight;
		u->deadline_boosted = false;
		u->deadline_active = false;
		mtx_unlock(&sc->lock);
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
	return (err);
}

int
amd_si_uq_set_watchdog(struct atrium_amd_softc *sc, int slot,
    uint64_t watchdog_ns)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct si_uq *u;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (EINVAL);
	mtx_lock(&sc->lock);
	u = &c->uq[slot];
	if (u->hw == NULL || u->dead) {
		mtx_unlock(&sc->lock);
		return (EIO);
	}
	u->watchdog_ns = watchdog_ns;
	mtx_unlock(&sc->lock);
	return (0);
}

int
amd_si_uq_set_deadline_window(struct atrium_amd_softc *sc, uint64_t window_ns)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;

	if (c == NULL)
		return (ENXIO);
	mtx_lock(&sc->lock);
	c->deadline_window_ns = window_ns;
	mtx_unlock(&sc->lock);
	return (0);
}

void
amd_si_uq_evict_begin(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;

	if (c != NULL)
		sx_xlock(&c->evict_sx);
}

void
amd_si_uq_evict_end(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;

	if (c != NULL)
		sx_xunlock(&c->evict_sx);
}

int
amd_si_uq_suspend_low_jail(struct atrium_amd_softc *sc, uint32_t max_tier,
    int32_t target_jail, uint32_t *suspended_count)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct amd_uq *hw;
	uint32_t count = 0;
	u_int i;
	int err = 0, first_err = 0, held;

	*suspended_count = 0;
	if (!amd_is_si(sc))
		return (0);
	if (c == NULL || !amd_si_usable(sc))
		return (ENXIO);
	held = amd_si_gfx_hold(sc);
	if (held != 0)
		return (held);
	sx_xlock(&c->uq_sx);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		mtx_lock(&sc->lock);
		hw = (c->uq[i].busy && !c->uq[i].dead && !c->uq[i].stale &&
		    c->uq[i].prio_tier <= max_tier &&
		    (target_jail < 0 || c->uq[i].jail_id == target_jail))
		    ? c->uq[i].hw : NULL;
		mtx_unlock(&sc->lock);
		if (hw == NULL)
			continue;
		err = amd_mes12_uq_suspend_hold(hw);
		if (err == 0)
			count++;
		else if (first_err == 0) {
			first_err = err;
			break;
		}
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	*suspended_count = count;
	return (first_err);
}

int
amd_si_uq_suspend_low(struct atrium_amd_softc *sc, uint32_t max_tier,
    uint32_t *suspended_count)
{
	return (amd_si_uq_suspend_low_jail(sc, max_tier, -1, suspended_count));
}

int
amd_si_uq_set_jail_sched(struct atrium_amd_softc *sc, int32_t jail_id,
    uint32_t tier, uint32_t mes_prio, uint64_t proc_quantum,
    uint64_t gang_quantum, uint32_t weight, int suspend_occluded)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	struct amd_uq *hw;
	u_int i;
	int err = 0, first_err = 0, held;

	if (!amd_is_si(sc))
		return (0);
	if (c == NULL || !amd_si_usable(sc))
		return (ENXIO);
	sx_slock(&c->evict_sx);
	held = amd_si_gfx_hold(sc);
	if (held != 0) {
		sx_sunlock(&c->evict_sx);
		return (held);
	}
	sx_xlock(&c->uq_sx);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		mtx_lock(&sc->lock);
		hw = (c->uq[i].busy && !c->uq[i].dead && !c->uq[i].stale &&
		    c->uq[i].jail_id == jail_id &&
		    c->uq[i].prio_tier < ATRIUM_GPU_PRIORITY_CRITICAL)
		    ? c->uq[i].hw : NULL;
		mtx_unlock(&sc->lock);
		if (hw == NULL)
			continue;
		err = amd_mes12_uq_reconfigure(hw, mes_prio, proc_quantum,
		    gang_quantum);
		if (err == 0) {
			mtx_lock(&sc->lock);
			c->uq[i].prio_tier = tier;
			c->uq[i].mes_prio = mes_prio;
			c->uq[i].proc_quantum = proc_quantum;
			c->uq[i].gang_quantum = gang_quantum;
			c->uq[i].weight = weight;
			c->uq[i].deadline_boosted = false;
			c->uq[i].deadline_active = false;
			mtx_unlock(&sc->lock);
			if (suspend_occluded)
				(void)amd_mes12_uq_suspend_hold(hw);
			else if (amd_mes12_uq_suspended(hw))
				(void)amd_mes12_uq_resume_hold(hw);
		} else if (first_err == 0) {
			first_err = err;
		}
	}
	sx_xunlock(&c->uq_sx);
	amd_si_gfx_release(sc);
	sx_sunlock(&c->evict_sx);
	return (first_err);
}

uint64_t
amd_si_ban_until_ns(struct atrium_amd_softc *sc, uint32_t uid)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	uint64_t out = 0;
	u_int i;

	if (!amd_is_si(sc) || c == NULL || uid == 0 || uid == UINT32_MAX)
		return (0);
	mtx_lock(&sc->lock);
	for (i = 0; i < SI_BLAME_SLOTS; i++) {
		if (c->blame[i].used && c->blame[i].uid == (uid_t)uid) {
			int rem = (int)(c->blame[i].until - ticks);
			if (rem > 0) {
				struct timespec ts;
				uint64_t now_ns;
				getnanouptime(&ts);
				now_ns = (uint64_t)ts.tv_sec * 1000000000ULL +
				    (uint64_t)ts.tv_nsec;
				out = now_ns +
				    ((uint64_t)rem * 1000000000ULL) /
				    (uint64_t)(hz > 0 ? hz : 1000);
			}
			break;
		}
	}
	mtx_unlock(&sc->lock);
	return (out);
}

int
amd_si_uq_vm_eligible_evict(struct atrium_amd_softc *sc, uint16_t vmid,
    uint32_t max_tier)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	u_int i;
	int eligible = 1;

	if (!amd_is_si(sc))
		return (1);
	if (c == NULL || vmid == 0)
		return (0);
	mtx_lock(&sc->lock);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		struct si_uq *u = &c->uq[i];
		if (!u->busy || u->dead || u->stale || u->kvmid != vmid)
			continue;
		if (u->prio_tier > max_tier || u->hw == NULL ||
		    !amd_mes12_uq_suspended(u->hw)) {
			eligible = 0;
			break;
		}
	}
	mtx_unlock(&sc->lock);
	return (eligible);
}

uint32_t
amd_si_uq_vm_max_prio(struct atrium_amd_softc *sc, uint16_t vmid)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	uint32_t max_p = 0;
	u_int i;

	if (c == NULL || vmid == 0)
		return (0);
	mtx_lock(&sc->lock);
	for (i = 0; i < AMD_UQ_SLOTS; i++) {
		if (c->uq[i].busy && !c->uq[i].dead && c->uq[i].kvmid == vmid) {
			if (c->uq[i].prio_tier > max_p)
				max_p = c->uq[i].prio_tier;
		}
	}
	mtx_unlock(&sc->lock);
	return (max_p);
}

uint64_t
amd_si_uq_cwsr_bytes(struct atrium_amd_softc *sc, int slot)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;
	uint64_t bytes = 0;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (0);
	mtx_lock(&sc->lock);
	bytes = c->uq[slot].cwsr_bytes;
	mtx_unlock(&sc->lock);
	return (bytes);
}

void
amd_si_uq_set_max_inflight(struct atrium_amd_softc *sc, int slot, uint32_t cap)
{
	struct amd_si_client *c = sc != NULL ? sc->si_client : NULL;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return;
	mtx_lock(&sc->lock);
	if (cap > 0 && cap <= ATRIUM_AMD_MAX_PENDING)
		c->uq[slot].max_inflight = cap;
	mtx_unlock(&sc->lock);
}

/* A user-mode queue's fence, as a VA of its VM (QUEUE_MAP2). */
uint64_t
amd_si_uq_fence_va(struct atrium_amd_softc *sc, int slot)
{
	struct amd_si_client *c = sc->si_client;
	uint64_t va = 0;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (0);
	mtx_lock(&sc->lock);
	if (c->uq[slot].hw != NULL)
		va = amd_mes12_uq_fence_va(c->uq[slot].hw);
	mtx_unlock(&sc->lock);
	return (va);
}

/* A user-mode queue's doorbell page, for its pager (rs/uqueue.rs). */
uint64_t
amd_si_uq_doorbell_pa(struct atrium_amd_softc *sc, int slot)
{
	struct amd_si_client *c = sc->si_client;
	uint64_t pa = 0;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (0);
	mtx_lock(&sc->lock);
	if (c->uq[slot].hw != NULL && c->uq[slot].user)
		pa = amd_mes12_uq_doorbell_pa(c->uq[slot].hw);
	mtx_unlock(&sc->lock);
	return (pa);
}

/*
 * 1 while the queue in `slot` runs (not lost, the card usable): its pager
 * maps pages only then; a lost queue's next touch is SIGBUS. Called with
 * the pager object locked (order: object, then sc->lock).
 */
int
amd_si_uq_alive(struct atrium_amd_softc *sc, int slot)
{
	struct amd_si_client *c = sc->si_client;
	int alive;

	if (c == NULL || slot < 0 || slot >= AMD_UQ_SLOTS)
		return (0);
	mtx_lock(&sc->lock);
	alive = c->uq[slot].hw != NULL && !c->uq[slot].dead &&
	    amd_si_usable(sc);
	mtx_unlock(&sc->lock);
	return (alive);
}

/* A syncobj is closing: forget it in every user queue's owed list. */
void
amd_si_uq_scrub(struct atrium_amd_softc *sc, struct atrium_amd_syncobj *so)
{
	struct amd_si_client *c = sc->si_client;
	u_int i, j;

	if (!amd_is_si(sc) || c == NULL)
		return;
	mtx_lock(&sc->lock);
	for (i = 0; i < AMD_UQ_SLOTS; i++)
		for (j = 0; j < ATRIUM_AMD_MAX_PENDING; j++)
			if (c->uq[i].owed[j].so == so)
				c->uq[i].owed[j].so = NULL;
	mtx_unlock(&sc->lock);
}

/* ---- the backend vtable ---- */

static int
si_vm_setup(struct atrium_amd_softc *sc, struct atrium_amd_vm *vm)
{
	struct amd_si_client *c = sc->si_client;
	struct amd_vm12 *v;
	u_int vmid;
	int err;

	if (c == NULL)
		return (ENXIO);
	/*
	 * Not across a re-init (si_recover holds uq_sx exclusive): a VM bound
	 * on the old card after si_recover marked the VMIDs lost would come
	 * out on the new one neither lost nor bound (run 7a1464ba: re-init 3
	 * came with six threads in VM and queue creates, and every queue
	 * after it faulted).
	 */
	sx_slock(&c->uq_sx);
	if (!amd_si_usable(sc)) {
		sx_sunlock(&c->uq_sx);
		return (ENXIO);
	}
	mtx_lock(&sc->lock);
	/* The lowest free id: ids below 64 keep the free rule's masks exact. */
	for (vmid = 1; vmid < SI_VM_IDS; vmid++)
		if (!si_vm_has(c->vmids, vmid))
			break;
	if (vmid >= SI_VM_IDS) {
		mtx_unlock(&sc->lock);
		sx_sunlock(&c->uq_sx);
		return (ENOSPC);
	}
	si_vm_put(c->vmids, vmid, true);
	si_vm_put(c->vm_lost, vmid, false);
	c->nvms++;
	sc->vm_count++;
	mtx_unlock(&sc->lock);

	v = malloc(sizeof(*v), M_DEVBUF, M_WAITOK | M_ZERO);
	/* Tables from the VRAM allocator (the whole BO window); the fixed
	 * pool only if the allocator is not up. */
	if ((err = amd_si_gfx_hold(sc)) != 0)
		goto fail;
	err = amd_gmc12_vm_init(c->gt, v, sc->vram.inited ? AMD_VM12_4L_HEAP :
	    AMD_VM12_4L_VRAM, 0);
	amd_si_gfx_release(sc);
	if (err != 0)
		goto fail;
	/* 6b: bound to no kernel VMID, and GfxOff stays decoupled from open VM
	 * lifetime so idle VMs/hung games drop clocks & GfxOff in <= 2 s. */
	vm->vmid = vmid;
	vm->hw12 = v;
	sx_sunlock(&c->uq_sx);
	return (0);
fail:
	if (v->live)
		amd_gmc12_vm_fini(v);
	free(v, M_DEVBUF);
	mtx_lock(&sc->lock);
	si_vm_put(c->vmids, vmid, false);
	c->nvms--;
	sc->vm_count--;
	mtx_unlock(&sc->lock);
	sx_sunlock(&c->uq_sx);
	return (err);
}

static void
si_vm_teardown(struct atrium_amd_vm *vm)
{
	struct atrium_amd_softc *sc = vm->sc;
	struct amd_si_client *c = sc->si_client;
	struct amd_vm12 *v = vm->hw12;

	/* Stop what runs under the VMID, then point it at nothing (queue.rs
	 * calls back into amd_si_q_stop and amd_si_vm_unbind). */
	amd_hwq_vm_gone(sc, vm->vmid);
	if (v != NULL) {
		int held = amd_si_gfx_hold(sc);
		amd_gmc12_vm_fini(v);
		if (held == 0)
			amd_si_gfx_release(sc);
		free(v, M_DEVBUF);
		vm->hw12 = NULL;
	}
	mtx_lock(&sc->lock);
	si_vm_put(c->vmids, vm->vmid, false);
	si_vm_put(c->vm_lost, vm->vmid, false);
	c->nvms--;
	sc->vm_count--;
	mtx_unlock(&sc->lock);
}

static int
si_bo_alloc(struct atrium_amd_softc *sc, struct atrium_amd_bo *bo,
    uint64_t size, uint32_t flags)
{
	/* VRAM only with the allocator up (caps say so; the front-end
	 * refuses first) and a clear engine to scrub what is freed. */
	if ((flags & ATRIUM_GPU_BO_VRAM) != 0 && !sc->vram.inited)
		return (EOPNOTSUPP);
	return (amd_bo_backing_alloc(sc, bo, size, flags));
}

static int
si_map_page(struct atrium_amd_vm *vm, uint64_t va, vm_paddr_t phys, int vram,
    u_int want)
{
	struct amd_si_client *c = vm->sc->si_client;
	struct atrium_amd_vram *v = &vm->sc->vram;
	u_int prot = AMD_VM_READ | (want & (AMD_VM_WRITE | AMD_VM_EXEC));
	int err;

	/*
	 * GPU W^X (ABI 2.3 §5.4): only pages bound EXEC (read-only shader
	 * code) are executable. On by default since box stage 6c;
	 * isolation.gpu_wx = 0 (or the hw.atrium_gpu.gpu_wx tunable) restores
	 * the old mapping, X on every page.
	 */
	if ((atomic_load_int(&vm->sc->gpu_wx) & AMD_WX_BO) == 0)
		prot |= AMD_VM_EXEC;

	if (vm->hw12 == NULL)
		return (EINVAL);
	if (!amd_si_usable(vm->sc))
		return (ENXIO);
	if (si_vm_lost(c, vm->vmid))
		return (EIO);	/* a VM a GPU re-init ended */
	if (vram) {
		/* A VRAM offset from the allocator: never outside its range
		 * (the driver's own area, the PSP's). PTE = FB physical. */
		if (!v->inited || phys < v->lo || phys >= v->lo + v->total ||
		    (phys & PAGE_MASK) != 0)
			return (EINVAL);
		phys += c->gt->vram_base_offset;
		prot |= AMD_VM_VRAM;
		if ((want & AMD_VM_DCC) != 0)
			prot |= AMD_VM_DCC;
	}
	err = amd_gmc12_vm_map(vm->hw12, va, phys, prot);
	return (err);
}

static void
si_unmap_page(struct atrium_amd_vm *vm, uint64_t va)
{
	if (vm->hw12 != NULL)
		(void)amd_gmc12_vm_unmap(vm->hw12, va);
}

static void
si_vm_flush_op(struct atrium_amd_vm *vm)
{
	struct amd_si_client *c = vm->sc->si_client;

	if (vm->hw12 != NULL && c != NULL && amd_si_usable(vm->sc))
		(void)si_vm_flush(c, vm->vmid);
}

static int
si_mmap_single(struct atrium_amd_softc *sc __unused,
    struct atrium_amd_client *client __unused, vm_ooffset_t *offset __unused,
    vm_size_t size __unused, vm_object_t *object __unused, int nprot __unused)
{
	return (EOPNOTSUPP);	/* 5c-2b: user-mode queue doorbells */
}

static void
si_get_caps(struct atrium_amd_softc *sc, struct atrium_gpu_backend_caps *c)
{
	c->vendor = "Atrium AMD (silicon)";
	c->features = ATRIUM_GPU_FEAT_COMPUTE | ATRIUM_GPU_FEAT_SYNCOBJ |
	    ATRIUM_GPU_FEAT_VM_BIND;
	c->va_base = ATRIUM_AMD_BO_VA_BASE;
	c->va_size = 64ull << 30;	/* 64 GiB 4-level GPUVM BO window */
	c->va_align = PAGE_SIZE;
	/* The device heap: the allocator's range (5d), if it is up. */
	c->vram_bytes = sc->vram.inited ? sc->vram.total : 0;
	c->bind_features = ATRIUM_GPU_BIND_FEAT_READ_ONLY | ATRIUM_GPU_BIND_FEAT_EXEC |
	    ATRIUM_GPU_BIND_FEAT_UNBIND | ATRIUM_GPU_BIND_FEAT_DCC;
	c->isa_family = sc->isa_family;
	c->isa_revision = sc->isa_revision;
	c->isa_name = sc->isa_name;
}

const struct atrium_gpu_backend_ops amd_si_backend = {
	.name = "amd-silicon",
	.vm_setup = si_vm_setup,
	.vm_teardown = si_vm_teardown,
	.bo_alloc = si_bo_alloc,
	.bo_free = amd_bo_backing_free,
	.map_page = si_map_page,
	.unmap_page = si_unmap_page,
	.vm_flush = si_vm_flush_op,
	.submit = amd_hwq_submit,
	.export_scanout = amd_export_scanout,
	.bo_fget = amd_bo_fget,
	.syncobj_fget = amd_syncobj_fget,
	.syncobj_signal = amd_syncobj_signal,
	.syncobj_fail = amd_syncobj_fail,
	.syncobj_watch = amd_syncobj_watch,
	.syncobj_ready = amd_syncobj_ready,
	.mmap_single = si_mmap_single,
	.get_caps = si_get_caps,
	/* queue_map (5c-2b), gpu_reset, sched, powergate: not yet. */
};

/* ---- VRAM scrub (5d) ---- */

/*
 * The clear engine vram.c calls (its own thread; sleeps). Fills of at most
 * AMD_KQ_FILL_MAX, each waited for: the fence must pass with the queue's
 * generation unchanged, so a reset in between (which starts sequence
 * numbers over) fails the range rather than passing it. A range that fails
 * stays dirty and vram.c retries it later. Only the allocator's range.
 */
static int
si_vram_clear(struct atrium_amd_softc *sc, uint64_t off, uint64_t len)
{
	struct amd_si_client *c = sc->si_client;
	struct atrium_amd_vram *v = &sc->vram;
	struct amd_kq *kq;
	uint32_t seq, gen;
	uint64_t n;
	sbintime_t end;
	int err = 0;

	/* The queue as it is now: a GPU re-init (si_recover) swaps it, but
	 * only after amd_vram_set_clear(NULL) has waited this call out. */
	if (c == NULL || (kq = c->kq) == NULL || !amd_si_usable(sc))
		return (ENXIO);
	if ((off & PAGE_MASK) != 0 || (len & PAGE_MASK) != 0 || len == 0 ||
	    off < v->lo || off + len > v->lo + v->total)
		return (EINVAL);
	if ((err = amd_si_gfx_hold(sc)) != 0)
		return (err);
	while (err == 0 && len > 0) {
		n = MIN(len, AMD_KQ_FILL_MAX);
		end = sbinuptime() + SI_SCRUB_TIMEOUT_MS * SBT_1MS;
		/* Wait for the queue to be idle between client submits. */
		for (;;) {
			mtx_lock(&sc->lock);
			err = c->broken ? EIO : amd_mes12_kq_fill(kq,
			    c->gt->fb_start + off, n, &seq, &gen);
			if (err == 0)
				c->scrub_fills++;
			else if (err == EBUSY)
				c->scrub_busy_waits++;
			mtx_unlock(&sc->lock);
			if (err != EBUSY || sbinuptime() >= end)
				break;
			pause_sbt("vramidl", SBT_1MS, 0, 0);
		}
		while (err == 0 && !fence_passed(amd_mes12_kq_fence(kq),
		    seq) && amd_mes12_kq_gen(kq) == gen) {
			if (sbinuptime() >= end || !amd_si_usable(sc))
				err = ETIMEDOUT;
			else
				pause_sbt("vramscr", SBT_1MS, 0, 0);
		}
		if (err == 0 && amd_mes12_kq_gen(kq) != gen)
			err = EIO;	/* reset under it: not known done */
		off += n;
		len -= n;
	}
	amd_si_gfx_release(sc);
	return (err);
}

/*
 * Before the engine is trusted with VRAM: the allocator's first two pages
 * (dirty, not handed out yet) get a pattern through BAR0; a fill of the
 * first must zero it and leave the second alone, which proves the MC
 * address is the offset the allocator meant. Skipped (engine still
 * registered) if BAR0 does not reach that far.
 */
static int
si_vram_selftest(struct atrium_amd_softc *sc, struct amd_si_client *c)
{
	struct resource *bar = c->gt->vram;
	uint64_t off = sc->vram.lo;
	u_int i, zero = 0, kept = 0, words = PAGE_SIZE / 4;
	int err;

	if (bar == NULL || rman_get_size(bar) < off + 2 * PAGE_SIZE) {
		device_printf(sc->dev, "si: VRAM scrub self-test skipped (BAR0 "
		    "%#jx bytes)\n", bar == NULL ? 0 :
		    (uintmax_t)rman_get_size(bar));
		return (0);
	}
	bus_set_region_4(bar, off, 0xa5a5a5a5u, 2 * words);
	amd_hdp_flush(sc);
	if ((err = si_vram_clear(sc, off, PAGE_SIZE)) != 0) {
		device_printf(sc->dev, "si: VRAM scrub self-test: fill failed "
		    "(%d)\n", err);
		return (err);
	}
	for (i = 0; i < words; i++) {
		zero += bus_read_4(bar, off + i * 4) == 0;
		kept += bus_read_4(bar, off + PAGE_SIZE + i * 4) == 0xa5a5a5a5u;
	}
	device_printf(sc->dev, "si: VRAM scrub self-test at %#jx (MC %#jx): "
	    "%u/%u words zeroed, %u/%u of the next page kept: %s\n",
	    (uintmax_t)off, (uintmax_t)(c->gt->fb_start + off), zero, words,
	    kept, words, zero == words && kept == words ? "PASS" : "FAIL");
	return (zero == words && kept == words ? 0 : EIO);
}

/* ---- attach / detach (module.c) ---- */

int
amd_si_client_up(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c;
	struct mes *m = amd_si_mes(sc);
	int err;

	if (!amd_si_usable(sc) || m == NULL || amd_si_ih(sc) == NULL)
		return (ENXIO);
	c = malloc(sizeof(*c), M_DEVBUF, M_WAITOK | M_ZERO);
	c->sc = sc;
	c->gt = amd_si_gart(sc);
	c->ih = amd_si_ih(sc);
	sx_init(&c->evict_sx, "atrium_si_evict");
	sx_init(&c->uq_sx, "atrium_si_uq");
	callout_init_mtx(&c->uq_poll, &sc->lock, 0);
	TASK_INIT(&c->uq_task, 0, si_uq_evict_task, c);
	TASK_INIT(&c->uq_power_task, 0, si_uq_power_task, c);
	TASK_INIT(&c->uq_deadline_task, 0, si_uq_deadline_task, c);
	if ((err = amd_si_gfx_hold(sc)) != 0) {
		sx_destroy(&c->uq_sx);
		sx_destroy(&c->evict_sx);
		free(c, M_DEVBUF);
		return (err);
	}
	err = amd_mes12_kq_open(m, &c->kq);
	amd_si_gfx_release(sc);
	if (err != 0) {
		sx_destroy(&c->uq_sx);
		sx_destroy(&c->evict_sx);
		free(c, M_DEVBUF);
		return (err);
	}
	amd_si_client_attached(sc, true);
	sc->si_client = c;
	amd_ih7_set_consumer(c->ih, si_iv, c);
	/* 5d: the scrub engine, once it proved where it writes. Without it
	 * freed VRAM (and the dirty start) is never handed out. */
	if (sc->vram.inited) {
		if (si_vram_selftest(sc, c) == 0)
			amd_vram_set_clear(sc, si_vram_clear);
		else
			device_printf(sc->dev, "si: no VRAM scrub engine: VRAM "
			    "stays dirty, VRAM BOs fail with ENOMEM\n");
	}
	return (0);
}

void
amd_si_client_down(struct atrium_amd_softc *sc)
{
	struct amd_si_client *c = sc->si_client;

	if (c == NULL)
		return;
	/* The scrub uses the kernel queue: stop it first (waits out a range
	 * in progress). */
	amd_vram_set_clear(sc, NULL);
	device_printf(sc->dev, "si: VRAM scrub: %ju fills, %ju waits for an "
	    "idle queue\n", (uintmax_t)c->scrub_fills,
	    (uintmax_t)c->scrub_busy_waits);
	/* NULL after a failed GPU re-init: most likely where box run ce098609
	 * hung (its runner detaches after the suites). */
	if (c->ih != NULL)
		amd_ih7_set_consumer(c->ih, NULL, NULL);
	callout_drain(&c->uq_poll);
	taskqueue_drain(taskqueue_thread, &c->uq_task);
	taskqueue_drain(taskqueue_thread, &c->uq_power_task);
	taskqueue_drain(taskqueue_thread, &c->uq_deadline_task);
	if (c->uq_live != 0)
		device_printf(sc->dev, "si: %u user queue(s) leaked at client "
		    "detach\n", c->uq_live);
	if (amd_si_usable(sc) && amd_si_gfx_hold(sc) == 0) {
		amd_mes12_kq_close(c->kq);
		amd_si_gfx_release(sc);
	} else
		device_printf(sc->dev, "si: card not usable at client "
		    "detach; the queue's block is leaked\n");
	KASSERT(c->nvms == 0, ("si: VMs live at client detach"));
	sc->si_client = NULL;
	amd_si_client_attached(sc, false);
	sx_destroy(&c->uq_sx);
	sx_destroy(&c->evict_sx);
	free(c, M_DEVBUF);
}
