/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_hq.c — kernel compute queues on the RDNA2 iGPU's MEC (stage 5b,
 * docs/spec/atrium-gpu-amd-rdna2.md). A queue is one HQD on MEC1 (pipe,
 * queue), programmed by registers as amdgpu programs its KIQ
 * (gfx_v10_0_kiq_init_register, MIT), runs in VMID 0 and carries client
 * work as INDIRECT_BUFFERs under the client's VMID. Its ring, EOP buffer,
 * MQD and a writeback page are system pages mapped into the GART at a
 * per-queue window. A submit rings the queue's doorbell (BAR2, Navi10's
 * layout: MEC_RING0 + slot, 64-bit); without the doorbell BAR, or with
 * kenv hw.atrium_rdna2.doorbell=0, the MEC polls each queue's write
 * pointer from its writeback page instead (CP_PQ_WPTR_POLL_CNTL.EN).
 *
 * Each submission ends in a RELEASE_MEM fence: a 32-bit sequence number
 * written to the writeback page, raising CP_EOP through IH. A queue whose
 * work faulted or hung is reset alone (gfx_v10_0_kiq_reset_hw_queue's
 * compute path: DEQUEUE_REQUEST reset-waves plus SPI_COMPUTE_QUEUE_RESET,
 * under RLC safe mode) and programmed again, empty.
 *
 * The caller serialises calls on one queue; MEC enable and the HQD
 * register window (GRBM_GFX_CNTL) are taken under sc->hq_mtx.
 */
#include "rdna2.h"
#include "rdna2_gc.h"
#include "gfx10_csb.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define HQ_ME			1
/* AMDGPU_NAVI10_DOORBELL_*: 64-bit doorbells, so dword index = 2 * n. */
#define DB_MEC_RING0		0x003
#define DB_USERQUEUE_END	0x08a
/* NBIO 7.2 RCC_DEV0_EPF0_0_RCC_DOORBELL_APER_EN, segment 2. */
#define NBIO72_DOORBELL_APER_EN	0x00c0
/* AMDGPU_NAVI10_DOORBELL_GFX_RING0: in the ME's doorbell range. */
#define DB_GFX_RING0		0x08b
#define HQ_GART_BASE		0x00200000ull	/* slot windows, gfx's last */
#define HQ_CSB_GART		0x00600000ull	/* the clear-state buffer */
#define HQ_GART_STRIDE		0x00010000ull
#define HQ_RING_BYTES		PAGE_SIZE
#define HQ_RING_DW		(HQ_RING_BYTES / 4)
/* Pages of a queue, in its GART window. */
enum { HQ_RING, HQ_EOP, HQ_MQD, HQ_WB, HQ_NPAGES };
CTASSERT(HQ_NPAGES == nitems(((struct rdna2_hq *)0)->page));
/* In the writeback page. */
#define WB_RPTR			0x000		/* rptr report, dwords */
#define WB_WPTR			0x100		/* wptr poll, 64-bit */
#define WB_FENCE		0x200		/* last fence seq */
#define WB_FIRST		0x280		/* 1: a graphics queue's first IB ran */

static uint64_t
hq_gart(const struct rdna2_hq *q, u_int page)
{
	return (HQ_GART_BASE + q->slot * HQ_GART_STRIDE +
	    (uint64_t)page * PAGE_SIZE);
}

static volatile uint32_t *
hq_wb(const struct rdna2_hq *q)
{
	KASSERT(q->page[HQ_WB] != NULL, ("rdna2: a queue's fence page read "
	    "after its pages were given back"));
	return (q->page[HQ_WB]);
}

/*
 * RLC safe mode (gfx_v10_0_set_safe_mode, GC 10.3): bounded at 100 ms.
 * The exit is waited for too (amdgpu's unset_safe_mode does not): until
 * the RLC has taken the message it can still write GRBM_GFX_CNTL, and a
 * queue programmed right after another queue's reset read back all zero
 * with the select gone to 0 (two clients at once, 2026-12-21).
 *
 * Counted: the first in enters, the last out leaves. hq_mtx held from the enter
 * to the leave: a GPU reset zeroes the count (rdna2_hq_restore).
 */
int
rdna2_rlc_safe_mode(struct rdna2_softc *sc, bool on)
{
	int us;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (on) {
		if (sc->safe_depth++ != 0)
			return (0);
	} else {
		KASSERT(sc->safe_depth != 0, ("rdna2: RLC safe mode left "
		    "without being entered"));
		if (--sc->safe_depth != 0)
			return (0);
	}
	gc1_w(sc, RLC_SAFE_MODE, on ? 0x3 : 0x1);	/* CMD | MESSAGE */
	for (us = 0; us < 100000; us++) {
		if ((gc1_r(sc, RLC_SAFE_MODE) & 1) == 0)
			return (0);
		DELAY(1);
	}
	device_printf(sc->dev, "rlc: safe mode %s: no answer in 100 ms\n",
	    on ? "on" : "off");
	return (ETIMEDOUT);
}

/*
 * [lo, hi] onto n ranges, oldest first: joined to the newest when it touches
 * it, else one of its own. Out of ranges, the two oldest merge.
 */
static void
hq_range_add(u_int *np, struct rdna2_hq_range *v, uint32_t lo, uint32_t hi)
{
	u_int n = *np;

	if ((int32_t)(hi - lo) < 0)
		return;
	if (n > 0 && (int32_t)(lo - (v[n - 1].hi + 1)) <= 0) {
		if ((int32_t)(hi - v[n - 1].hi) > 0)
			v[n - 1].hi = hi;
		return;
	}
	if (n == RDNA2_HQ_DEAD_N) {
		v[0].hi = v[1].hi;
		memmove(&v[1], &v[2], (RDNA2_HQ_DEAD_N - 2) * sizeof(v[0]));
		n--;
	}
	v[n].lo = lo;
	v[n].hi = hi;
	*np = n + 1;
}

static bool
hq_range_has(u_int n, const struct rdna2_hq_range *v, uint32_t seq)
{
	u_int i;

	for (i = 0; i < n; i++)
		if ((int32_t)(seq - v[i].lo) >= 0 &&
		    (int32_t)(v[i].hi - seq) >= 0)
			return (true);
	return (false);
}

/*
 * Before the waves of `vmid` are killed: what the other queues of that VM
 * have not finished may lose waves, and reads failed once its fence lands.
 * The fences are read before the kill, so two kinds of work read failed though
 * they may have run whole: what lands between this read and the kill, and what
 * was queued and not started. That is deliberate: never done for killed work.
 * hq_mtx held, so nothing is submitted in between. Up to q->seq, the last
 * number written: a job that waits for its turn (rdna2_turn.c) did not start,
 * and is not marked (turns_test 4, the control, marks it).
 */
static void
hq_kill_mark(struct rdna2_softc *sc, u_int vmid, const struct rdna2_hq *self)
{
	struct rdna2_hq *q;
	u_int i;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if ((sc->inject & RDNA2_INJECT_NO_SIBLINGS) != 0)
		return;
	for (i = 0; i < nitems(sc->hq_live); i++) {
		q = sc->hq_live[i];
		/* The shared ring (own) is no one VM's; its clients are here too. */
		if (q != NULL && q != self && q->own == NULL && q->vmid == vmid)
			hq_range_add(&q->nkilled, q->killed,
			    rdna2_hq_landed(q) + 1, q->seq + ((sc->turn_test &
			    RDNA2_TURN_TEST_MARK) != 0 ? q->nwait : 0));
	}
}

/*
 * Did a wave kill for another queue take work of `seq`'s? (hq_kill_mark) `q`
 * is the client's queue, not the ring it runs on. The front end asks in
 * order, so ranges older than `seq` are done with.
 */
bool
rdna2_hq_killed(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	bool killed;

	mtx_lock(&sc->hq_mtx);
	while (q->nkilled > 0 && (int32_t)(seq - q->killed[0].hi) > 0) {
		q->nkilled--;
		memmove(&q->killed[0], &q->killed[1],
		    q->nkilled * sizeof(q->killed[0]));
	}
	killed = hq_range_has(q->nkilled, q->killed, seq);
	mtx_unlock(&sc->hq_mtx);
	return (killed);
}

/*
 * Kill every wave of the queue's VM, in RLC safe mode with hq_mtx held
 * (amdgpu's gfx_v10 SQ_CMD kill, as RDNA4's amd_gfx12_sq_kill_vmid).
 * Dequeuing the HQD with DEQUEUE_RESET_WAVES alone stops the CP fetching
 * but left a spinning shader's waves running: GFX stayed at 2200 MHz and
 * 100% busy until the reset at detach (SMU metrics, 2026-12-21). It
 * kills the waves of the VM's other queues too, whose fences then land as if
 * their work were done: hq_kill_mark says first what must read failed. `self`
 * is the queue being stopped or reset, whose caller sees to its own work.
 */
static void
sq_kill_vmid(struct rdna2_softc *sc, u_int vmid, const struct rdna2_hq *self)
{
	if (vmid == 0 || vmid > 15)
		return;
	if ((sc->inject & RDNA2_INJECT_NO_KILL) != 0) {
		device_printf(sc->dev, "hq: inject: VMID %u's waves left\n",
		    vmid);
		return;
	}
	hq_kill_mark(sc, vmid, self);
	gc1_w(sc, GRBM_GFX_INDEX, GRBM_GFX_INDEX_BCAST);
	gc_w(sc, SQ_CMD, SQ_CMD_KILL_VMID(vmid));
}

/* The selected HQD goes inactive, bounded at 100 ms. */
static int
hqd_dequeue(struct rdna2_softc *sc, uint32_t how)
{
	int us;

	if ((gc_r(sc, CP_HQD_ACTIVE) & 1) == 0)
		return (0);
	gc_w(sc, CP_HQD_DEQUEUE_REQUEST, how);
	if (how == DEQUEUE_RESET_WAVES)
		gc_w(sc, SPI_COMPUTE_QUEUE_RESET, 1);
	for (us = 0; us < 100000; us++) {
		if ((gc_r(sc, CP_HQD_ACTIVE) & 1) == 0)
			break;
		DELAY(1);
	}
	gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 0);
	return (us == 100000 ? ETIMEDOUT : 0);
}

/*
 * The slot's HQD would not go inactive: no queue gets it again until a
 * GPU reset (rdna2_fe_q_new skips sc->hq_bad), which this asks the client
 * node's service task for (rdna2_recover.c). hq_mtx held.
 */
static void
hq_mark_bad(struct rdna2_softc *sc, struct rdna2_hq *q, const char *why,
    bool clients)
{
	u_int slot = q->pipe + q->queue * RDNA2_HQ_PIPES;
	int32_t blame = q->blame;
	uint32_t uid = q->blame_uid;
	bool ran = q->ran_gen == sc->gpu_resets + 1;

	mtx_assert(&sc->hq_mtx, MA_OWNED);	/* q->own's lifetime */
	/*
	 * The shared ring is no one client's: its oldest submission that did
	 * not land is what stuck it, and that one's owner owes the reset.
	 */
	if (q->own != NULL) {
		uint32_t next = hq_wb(q)[WB_FENCE / 4] + 1;
		const struct rdna2_hq_own *o;

		/*
		 * A GPU reset dropped (fence, dead_hi] and left the fence: that
		 * work never runs again, so it cannot be what is stuck now.
		 */
		for (u_int d = 0; d < q->ndead; d++)
			if ((int32_t)(next - q->dead[d].lo) >= 0 &&
			    (int32_t)(q->dead[d].hi - next) >= 0)
				next = q->dead[d].hi + 1;
		o = &q->own[next % RDNA2_HQ_OWN];
		blame = 0;
		if ((int32_t)(q->seq - next) >= 0 && o->seq == next) {
			blame = o->blame;
			uid = o->uid;
			ran = true;
			if (o->sw && !sc->gq_bad) {
				sc->switch_hangs++;
				device_printf(sc->dev, "hq: the switch sequence "
				    "hung, after uid %d's work\n", (int)uid);
			}
		}
	}
	/*
	 * Whose unlanded work reads failed by its own doing, not by another's:
	 * this queue's, or on the shared ring that account's queues. Also when
	 * nobody is charged (the client node's own hang).
	 */
	if (clients && q->own == NULL)
		q->owes = true;
	else if (clients)
		for (u_int c = 0; c < nitems(sc->hq_live); c++) {
			struct rdna2_hq *vq = sc->hq_live[c];

			if (vq != NULL && vq->ring == q &&
			    rdna2_same_account(vq->blame, vq->blame_uid, blame,
			    uid))
				vq->owes = true;
		}
	/* `clients`: the queue's own work stuck it, so its client owes the reset. */
	if (!clients || blame == 0 ||
	    (sc->inject & RDNA2_INJECT_NO_CHARGE) != 0)
		sc->recover_anon = true;
	else {
		u_int i;

		for (i = 0; i < sc->nculprits; i++)
			if (sc->culprit[i].jail == blame &&
			    sc->culprit[i].uid == uid)
				break;
		/* Room for every queue there is: a culprit is never dropped. */
		if (i == nitems(sc->culprit))
			sc->culprits_more = true;
		else if (i == sc->nculprits) {
			sc->culprit[i].jail = blame;
			sc->culprit[i].uid = uid;
			sc->culprit[i].ran = ran;
			sc->nculprits++;
		} else
			sc->culprit[i].ran |= ran;
	}

	if (q->gfx) {
		sc->gq_bad = true;
		device_printf(sc->dev, "hq: the graphics queue %s; a GPU reset "
		    "is owed\n", why);
	} else {
		sc->hq_bad |= 1u << slot;
		device_printf(sc->dev, "hq: pipe %u queue %u %s; its slot is "
		    "out of use until a GPU reset (%u slots out)\n", q->pipe,
		    q->queue, why, (u_int)bitcount32(sc->hq_bad));
	}
	rdna2_fe_kick(sc, 0);	/* the service task resets GFX */
}

static int	hq_create(struct rdna2_softc *, struct rdna2_hq *, u_int, u_int,
		    u_int);
static void	gq_me_halt(struct rdna2_softc *);
static int	gq_start(struct rdna2_softc *, struct rdna2_hq *);
static int	gq_unmap(struct rdna2_softc *, struct rdna2_hq *);
static int	hq_map(struct rdna2_softc *, struct rdna2_hq *);
static int	hq_unmap(struct rdna2_softc *, struct rdna2_hq *);

/*
 * Compute queues are mapped and unmapped by the KIQ from a filled MQD, as
 * amdgpu does. One programmed by registers loses its first job to RLC power
 * gating (14 of 14 against 0 of 14, 2026-12-30). Without a doorbell BAR there
 * is no GFXOFF either, and the registers are used.
 */
static bool
hq_by_kiq(const struct rdna2_softc *sc)
{
	return (sc->doorbell != NULL);
}

static void	gq_report(struct rdna2_softc *, struct rdna2_hq *, const char *);
static void	hq_kick(struct rdna2_softc *, struct rdna2_hq *, bool);
static void	hq_put(struct rdna2_softc *, struct rdna2_hq *, const uint32_t *,
		    u_int, struct rdna2_hq *);

/* The MEC runs (gfx_v10_0_cp_compute_enable) once a queue exists. */
void
rdna2_mec_enable(struct rdna2_softc *sc)
{
	if (sc->mec_on)
		return;
	/* gfx_v10_0_constants_init: a GRBM read with no answer times out. */
	gc_w(sc, GRBM_CNTL, (gc_r(sc, GRBM_CNTL) & ~0xffu) | 0xff);
	gc_w(sc, CP_MEC_CNTL, 0);
	sc->mec_on = true;
	if (sc->doorbell != NULL) {
		uint64_t b;

		/* nbio_v7_2_enable_doorbell_aperture, then the MEC's range. */
		if (rdna2_reg(&sc->ip.nbif, 2, NBIO72_DOORBELL_APER_EN, &b))
			rdna2_wreg(sc, b, rdna2_rreg(sc, b) | 1u);
		gc_w(sc, CP_MEC_DOORBELL_RANGE_LOWER, 0);
		gc_w(sc, CP_MEC_DOORBELL_RANGE_UPPER,
		    (DB_USERQUEUE_END * 2) << 2);
		gc_w(sc, CP_PQ_STATUS, gc_r(sc, CP_PQ_STATUS) |
		    CP_PQ_STATUS_DOORBELL_ENABLE);
		sc->db_on = true;
		device_printf(sc->dev, "hq: doorbells on (aperture %#x, "
		    "CP_PQ_STATUS %#x, CP_PQ_WPTR_POLL_CNTL %#x)\n",
		    rdna2_reg(&sc->ip.nbif, 2, NBIO72_DOORBELL_APER_EN, &b) ?
		    rdna2_rreg(sc, b) : 0, gc_r(sc, CP_PQ_STATUS),
		    gc_r(sc, CP_PQ_WPTR_POLL_CNTL));
	} else
		rdna2_wptr_poll(sc, true);
	DELAY(1000);
}

/*
 * The MEC's write-pointer polling, on or off; hq_mtx held. While it is on
 * the CP never idles: GFX stays at its top clock (2200 MHz), 100% busy,
 * about 5 C warmer, with no work queued (SMU metrics). So it is on
 * only while a queue has work outstanding: a submit turns it on, and the
 * client node's 100 ms tick (rdna2_hq_idle) turns it off once every live
 * queue's fence has landed and its read pointer has caught up. With
 * doorbells (sc->db_on) polling never turns on.
 */
void
rdna2_wptr_poll(struct rdna2_softc *sc, bool on)
{
	uint32_t v;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (!sc->mec_on || on == sc->wptr_poll_on || (on && sc->db_on))
		return;
	v = gc_r(sc, CP_PQ_WPTR_POLL_CNTL);
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, on ? v | CP_PQ_WPTR_POLL_EN :
	    v & ~CP_PQ_WPTR_POLL_EN);
	sc->wptr_poll_on = on;
	if (!on)
		sc->wptr_poll_offs++;
}

/* Every live queue idle? Then polling goes off. From the 100 ms tick. */
void
rdna2_hq_idle(struct rdna2_softc *sc)
{
	struct rdna2_hq *q;
	u_int i;

	mtx_lock(&sc->hq_mtx);
	if (sc->wptr_poll_on) {
		for (i = 0; i < nitems(sc->hq_live); i++) {
			if ((q = sc->hq_live[i]) == NULL)
				continue;
			if (!rdna2_hq_done(q, q->seq) || ((q->wptr -
			    hq_wb(q)[WB_RPTR / 4]) & (HQ_RING_DW - 1)) != 0)
				break;
		}
		if (i == nitems(sc->hq_live))
			rdna2_wptr_poll(sc, false);
	}
	mtx_unlock(&sc->hq_mtx);
}

void
rdna2_mec_disable(struct rdna2_softc *sc)
{
	u_int p;

	if (!sc->mec_on)
		return;
	if (sc->wptr_poll_offs != 0)
		device_printf(sc->dev, "hq: write-pointer polling was off "
		    "while idle %u times\n", sc->wptr_poll_offs);
	rdna2_wptr_poll(sc, false);
	for (p = 0; p < 4; p++)
		gc_w(sc, CP_ME1_PIPE0_INT_CNTL + p,
		    gc_r(sc, CP_ME1_PIPE0_INT_CNTL + p) &
		    ~TIME_STAMP_INT_ENABLE);
	gq_me_halt(sc);
	gc_w(sc, CP_MEC_CNTL, CP_MEC_HALTS);
	if (sc->db_on)
		gc_w(sc, CP_PQ_STATUS, gc_r(sc, CP_PQ_STATUS) &
		    ~CP_PQ_STATUS_DOORBELL_ENABLE);
	sc->db_on = false;
	sc->mec_on = false;
}

/* struct v10_compute_mqd (v10_structs.h), dword offsets: the CP_HQD part follows
 * the registers from CP_MQD_BASE_ADDR, which is dword 128. */
#define CMQD_HEADER		0
#define CMQD_PIPELINESTAT_ENABLE 11
#define CMQD_THREAD_MGMT_SE0	23
#define CMQD_THREAD_MGMT_SE1	24
#define CMQD_THREAD_MGMT_SE2	26
#define CMQD_THREAD_MGMT_SE3	27
#define CMQD_MISC_RESERVED	32
#define CMQD_REG(r)		(128 + (r) - CP_MQD_BASE_ADDR)
#define CMQD_DWORDS		512
CTASSERT(CMQD_DWORDS * 4 <= PAGE_SIZE);
CTASSERT(CMQD_REG(CP_HQD_PQ_WPTR_HI) == 183);

/*
 * gfx_v10_0_compute_mqd_init: everything MAP_QUEUES loads into the HQD, and what
 * the CP has to restore it from. The queue's HQD is selected and not active (its
 * registers give the fields amdgpu reads too); hq_mtx held.
 */
static void
hq_mqd_init(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t *m = q->page[HQ_MQD];
	uint64_t ring = hq_gart(q, HQ_RING), eop = hq_gart(q, HQ_EOP);
	uint64_t mqd = hq_gart(q, HQ_MQD), wbg = hq_gart(q, HQ_WB);
	uint32_t v;

	memset(m, 0, CMQD_DWORDS * 4);
	m[CMQD_HEADER] = 0xc0310800;
	m[CMQD_PIPELINESTAT_ENABLE] = 1;
	m[CMQD_THREAD_MGMT_SE0] = m[CMQD_THREAD_MGMT_SE1] = 0xffffffff;
	m[CMQD_THREAD_MGMT_SE2] = m[CMQD_THREAD_MGMT_SE3] = 0xffffffff;
	m[CMQD_MISC_RESERVED] = 3;
	m[CMQD_REG(CP_HQD_EOP_BASE_ADDR)] = (uint32_t)(eop >> 8);
	m[CMQD_REG(CP_HQD_EOP_BASE_ADDR_HI)] = (uint32_t)(eop >> 40);
	m[CMQD_REG(CP_HQD_EOP_CONTROL)] =
	    (gc_r(sc, CP_HQD_EOP_CONTROL) & ~0x3fu) |
	    (uint32_t)(ffs(GFX10_MEC_HPD_SIZE / 4) - 2);
	/* DOORBELL_SOURCE and DOORBELL_HIT cleared with the offset. */
	v = gc_r(sc, CP_HQD_PQ_DOORBELL_CONTROL) &
	    ~(0x0ffffffcu | 0x10000000u | HQD_DOORBELL_EN | 0x80000000u);
	m[CMQD_REG(CP_HQD_PQ_DOORBELL_CONTROL)] = sc->db_on ?
	    v | HQD_DOORBELL_OFFSET(q->db) | HQD_DOORBELL_EN : v;
	m[CMQD_REG(CP_MQD_BASE_ADDR)] = (uint32_t)mqd & 0xfffffffc;
	m[CMQD_REG(CP_MQD_BASE_ADDR_HI)] = (uint32_t)(mqd >> 32);
	m[CMQD_REG(CP_MQD_CONTROL)] = gc_r(sc, CP_MQD_CONTROL) & ~0xfu;
	m[CMQD_REG(CP_HQD_PQ_BASE)] = (uint32_t)(ring >> 8);
	m[CMQD_REG(CP_HQD_PQ_BASE_HI)] = (uint32_t)(ring >> 40);
	v = gc_r(sc, CP_HQD_PQ_CONTROL) & ~(0x3fu | 0x3f00u | 0xf0000000u);
	v |= (uint32_t)(ffs(HQ_RING_DW) - 2);		/* QUEUE_SIZE */
	v |= (uint32_t)(ffs(PAGE_SIZE / 4) - 2) << 8;	/* RPTR_BLOCK_SIZE */
	v |= 0x10000000 | 0x40000000 | 0x80000000;	/* UNORD, PRIV, KMD */
	m[CMQD_REG(CP_HQD_PQ_CONTROL)] = v;
	m[CMQD_REG(CP_HQD_PQ_RPTR_REPORT_ADDR)] =
	    (uint32_t)(wbg + WB_RPTR) & 0xfffffffc;
	m[CMQD_REG(CP_HQD_PQ_RPTR_REPORT_ADDR_HI)] =
	    (uint32_t)(wbg >> 32) & 0xffff;
	m[CMQD_REG(CP_HQD_PQ_WPTR_POLL_ADDR)] =
	    (uint32_t)(wbg + WB_WPTR) & 0xfffffff8;
	m[CMQD_REG(CP_HQD_PQ_WPTR_POLL_ADDR_HI)] =
	    (uint32_t)(wbg >> 32) & 0xffff;
	m[CMQD_REG(CP_HQD_PERSISTENT_STATE)] =
	    (gc_r(sc, CP_HQD_PERSISTENT_STATE) & ~0x3ff00u) | (0x53u << 8);
	/* MIN_IB_AVAIL_SIZE 3 */
	m[CMQD_REG(CP_HQD_IB_CONTROL)] = gc_r(sc, CP_HQD_IB_CONTROL) |
	    0x00300000u;
	m[CMQD_REG(CP_HQD_QUANTUM)] = 1u | (1u << 4) | (1u << 8);
	/* As in the graphics queue's MQD, which the KIQ maps with it set. */
	m[CMQD_REG(CP_HQD_ACTIVE)] = 1;
	wmb();
}

/* gfx_v10_0_kiq_init_register, the MQD's values inline, ring empty. */
static int
hq_program_once(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	volatile uint32_t *wb = hq_wb(q);
	uint64_t ring = hq_gart(q, HQ_RING), eop = hq_gart(q, HQ_EOP);
	uint64_t mqd = hq_gart(q, HQ_MQD), wbg = hq_gart(q, HQ_WB);
	const uint32_t *m = q->page[HQ_MQD];
	uint32_t v;
	int err;

	memset(q->page[HQ_RING], 0, PAGE_SIZE);
	wb[WB_RPTR / 4] = 0;
	wb[WB_WPTR / 4] = 0;
	wb[WB_WPTR / 4 + 1] = 0;
	q->wptr = 0;
	wmb();

	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	/*
	 * Never program an HQD that is still active: on the R9700 a write
	 * pointer posted to a live HQD wedged CPF until a reset.
	 */
	if ((err = hqd_dequeue(sc, DEQUEUE_DRAIN)) != 0) {
		grbm_select(sc, 0, 0, 0, 0);
		hq_mark_bad(sc, q, "would not drain before programming", false);
		return (err);
	}
	hq_mqd_init(sc, q);
	if (hq_by_kiq(sc) && !q->kiq) {
		grbm_select(sc, 0, 0, 0, 0);
		return (hq_map(sc, q));
	}
	gc_w(sc, CP_HQD_PQ_RPTR, 0);
	gc_w(sc, CP_HQD_PQ_DOORBELL_CONTROL, 0);
	gc_w(sc, CP_HQD_EOP_BASE_ADDR, (uint32_t)(eop >> 8));
	gc_w(sc, CP_HQD_EOP_BASE_ADDR_HI, (uint32_t)(eop >> 40));
	gc_w(sc, CP_HQD_EOP_CONTROL, (gc_r(sc, CP_HQD_EOP_CONTROL) & ~0x3fu) |
	    (uint32_t)(ffs(GFX10_MEC_HPD_SIZE / 4) - 2));
	/*
	 * The HQD keeps its EOP and IB pointers across a dequeue. A MAP_QUEUES
	 * (or KFD's hqd_load) loads them from a fresh MQD, as zero; programmed
	 * directly they must be cleared too, or a queue after a reset one
	 * starts with the old EOP read pointer, and its fences never land.
	 * The EOP fetcher then starts again from them (INIT_FETCHER, just
	 * before ACTIVE, as kgd_gfx_v10_hqd_load does); without that the
	 * cleared pointers and the fetcher disagree and no fence lands.
	 */
	q->eop_was[0] = gc_r(sc, CP_HQD_EOP_RPTR);
	q->eop_was[1] = gc_r(sc, CP_HQD_EOP_WPTR);
	gc_w(sc, CP_HQD_EOP_RPTR, 0);
	gc_w(sc, CP_HQD_EOP_WPTR, 0);
	gc_w(sc, CP_HQD_EOP_EVENTS, 0);
	gc_w(sc, CP_HQD_EOP_WPTR_MEM, 0);
	gc_w(sc, CP_HQD_IB_BASE_ADDR, 0);
	gc_w(sc, CP_HQD_IB_BASE_ADDR_HI, 0);
	gc_w(sc, CP_HQD_IB_RPTR, 0);
	gc_w(sc, CP_HQD_IB_CONTROL, 0);
	gc_w(sc, CP_MQD_BASE_ADDR, (uint32_t)mqd & 0xfffffffc);
	gc_w(sc, CP_MQD_BASE_ADDR_HI, (uint32_t)(mqd >> 32));
	gc_w(sc, CP_MQD_CONTROL, gc_r(sc, CP_MQD_CONTROL) & ~0xfu);
	gc_w(sc, CP_HQD_PQ_BASE, (uint32_t)(ring >> 8));
	gc_w(sc, CP_HQD_PQ_BASE_HI, (uint32_t)(ring >> 40));
	v = gc_r(sc, CP_HQD_PQ_CONTROL) & ~(0x3fu | 0x3f00u | 0xf0000000u);
	v |= (uint32_t)(ffs(HQ_RING_DW) - 2);		/* QUEUE_SIZE */
	v |= (uint32_t)(ffs(PAGE_SIZE / 4) - 2) << 8;	/* RPTR_BLOCK_SIZE */
	v |= 0x10000000 | 0x40000000 | 0x80000000;	/* UNORD, PRIV, KMD */
	gc_w(sc, CP_HQD_PQ_CONTROL, v);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR,
	    (uint32_t)(wbg + WB_RPTR) & 0xfffffffc);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR_HI, (uint32_t)(wbg >> 32));
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR,
	    (uint32_t)(wbg + WB_WPTR) & 0xfffffff8);
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR_HI, (uint32_t)(wbg >> 32));
	gc_w(sc, CP_HQD_PQ_DOORBELL_CONTROL, sc->db_on ?
	    HQD_DOORBELL_OFFSET(q->db) | HQD_DOORBELL_EN : 0);
	gc_w(sc, CP_HQD_PQ_WPTR_LO, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_HI, 0);
	gc_w(sc, CP_HQD_VMID, 0);
	gc_w(sc, CP_HQD_PERSISTENT_STATE, (gc_r(sc, CP_HQD_PERSISTENT_STATE) &
	    ~0x3ff00u) | (0x53u << 8));
	gc_w(sc, CP_HQD_IB_CONTROL, m[CMQD_REG(CP_HQD_IB_CONTROL)]);
	gc_w(sc, CP_HQD_QUANTUM, m[CMQD_REG(CP_HQD_QUANTUM)]);
	gc_w(sc, CP_HQD_EOP_RPTR, EOP_RPTR_INIT_FETCHER);
	gc_w(sc, CP_HQD_ACTIVE, 1);
	v = gc_r(sc, CP_HQD_ACTIVE);
	q->eop_made = gc_r(sc, CP_HQD_EOP_RPTR);
	if ((v & 1) == 0) {
		uint32_t dq = gc_r(sc, CP_HQD_DEQUEUE_REQUEST),
		    st = gc_r(sc, CP_HQD_HQ_STATUS0), er = gc_r(sc, CP_HQD_ERROR),
		    ds = gc_r(sc, CP_HQD_DEQUEUE_STATUS),
		    pc = gc_r(sc, CP_HQD_PQ_CONTROL),
		    sr = gc_r(sc, SPI_COMPUTE_QUEUE_RESET),
		    gs = gc_r(sc, GRBM_GFX_CNTL);

		DELAY(10);
		device_printf(sc->dev, "hq: pipe %u queue %u: ACTIVE read 0 "
		    "after programming (again %#x); DEQUEUE_REQUEST %#x "
		    "HQ_STATUS0 %#x ERROR %#x DEQUEUE_STATUS %#x PQ_CONTROL "
		    "%#x SPI_COMPUTE_QUEUE_RESET %#x GRBM_GFX_CNTL %#x\n",
		    q->pipe, q->queue, gc_r(sc, CP_HQD_ACTIVE), dq, st, er, ds,
		    pc, sr, gs);
	}
	grbm_select(sc, 0, 0, 0, 0);
	/* gfx_v10_0_set_compute_eop_interrupt_state(1, pipe, enable). */
	gc_w(sc, CP_ME1_PIPE0_INT_CNTL + q->pipe,
	    gc_r(sc, CP_ME1_PIPE0_INT_CNTL + q->pipe) | TIME_STAMP_INT_ENABLE);
	if ((v & 1) == 0)
		err = EIO;
	return (err);
}

/* hq_program_once, again after 1 ms if the HQD did not take ACTIVE. */
static int
hq_program(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	int err, tries;

	if (q->gfx) {
		rdna2_ga_act(sc, 0);
		if (sc->gfxoff_on && (sc->gfxoff_test & RDNA2_GT_SAFE) != 0)
			(void)rdna2_rlc_safe_mode(sc, true);
		err = gq_start(sc, q);
		if (sc->gfxoff_on && (sc->gfxoff_test & RDNA2_GT_SAFE) != 0)
			(void)rdna2_rlc_safe_mode(sc, false);
		q->fresh = err == 0;
		q->ready_t = sbinuptime();
		if (err == 0 && sc->gfxoff_on &&
		    (sc->gfxoff_test & RDNA2_GT_OFF_UNMAPPED) != 0)
			rdna2_gating_locked(sc, true);
		return (err);
	}
	if (q->kiq) {
		/* gfx_v10_0_kiq_setting: the RLC learns which HQD is the KIQ. */
		uint32_t v = gc1_r(sc, RLC_CP_SCHEDULERS) & 0xffffff00u;

		v |= (HQ_ME << 5) | (q->pipe << 3) | q->queue;
		gc1_w(sc, RLC_CP_SCHEDULERS, v);
		gc1_w(sc, RLC_CP_SCHEDULERS, v | 0x80);
		sc->kiq_res = false;	/* a KIQ made anew was told nothing */
	}
	for (tries = 1; ; tries++) {
		err = hq_program_once(sc, q);
		if (err != EIO || tries == 3)
			break;
		DELAY(1000);
	}
	if (tries > 1)
		device_printf(sc->dev, "hq: pipe %u queue %u: programmed in "
		    "%d tries (%d)\n", q->pipe, q->queue, tries, err);
	q->fresh = err == 0;
	q->ready_t = sbinuptime();
	return (err);
}

/*
 * A queue on MEC1 (pipe, queue). Pipe 0 queue 0 is the stage 3-4 check's
 * (and the KIQ slot RLC_CP_SCHEDULERS names), so it is refused here.
 */
int
rdna2_hq_create(struct rdna2_softc *sc, struct rdna2_hq *q, u_int pipe,
    u_int queue)
{
	if (pipe == 0 && queue == 0)
		return (EINVAL);
	return (hq_create(sc, q, pipe, queue, 0));
}

/*
 * kind: 0 a compute queue, 1 the KIQ (MEC1 pipe 0 queue 0), 2 the
 * graphics queue (ME pipe 0 queue 0, its own slot after MEC1's).
 */
static int
hq_create(struct rdna2_softc *sc, struct rdna2_hq *q, u_int pipe,
    u_int queue, u_int kind)
{
	u_int i;
	int err;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2 || pipe >= RDNA2_HQ_PIPES ||
	    queue >= rdna2_hq_queues(sc))
		return (EINVAL);
	if (kind == 0 && !rdna2_hq_slot_ok(sc, pipe + queue * RDNA2_HQ_PIPES)) {
		device_printf(sc->dev, "hq: pipe %u queue %u refused: the "
		    "KIQ's\n", pipe, queue);
		return (EINVAL);
	}
	memset(q, 0, sizeof(*q));
	q->pipe = pipe;
	q->queue = queue;
	q->kiq = kind == 1;
	q->gfx = kind == 2;
	/*
	 * This index (pages, doorbell, hq_live) counts by pipe first. The slot in
	 * hq_slots, hq_bad and rdna2_hq_slot_ok counts by queue first: pipe +
	 * queue * RDNA2_HQ_PIPES. Not the same number, except on the diagonal.
	 */
	q->slot = q->gfx ? RDNA2_HQ_GFX_SLOT : pipe * RDNA2_HQ_QUEUES + queue;
	q->db = q->gfx ? DB_GFX_RING0 * 2 : (DB_MEC_RING0 + q->slot) * 2;
	CTASSERT(DB_MEC_RING0 + RDNA2_HQ_PIPES * RDNA2_HQ_QUEUES <=
	    DB_USERQUEUE_END);
	/*
	 * The slot's pages are made once and stay mapped until detach. A
	 * slot is used by one queue at a time and its HQD is stopped before
	 * the next takes it, so the MEC does not read them while they are
	 * cleared.
	 */
	for (i = 0; i < HQ_NPAGES; i++) {
		void **pg = &sc->hq_page[q->slot][i];

		if (*pg == NULL) {
			*pg = contigmalloc(PAGE_SIZE, M_DEVBUF,
			    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
			err = rdna2_gart_map(sc, hq_gart(q, i), vtophys(*pg));
			if (err != 0) {
				contigfree(*pg, PAGE_SIZE, M_DEVBUF);
				*pg = NULL;
				return (err);
			}
		} else
			memset(*pg, 0, PAGE_SIZE);
		q->page[i] = *pg;
	}
	if ((err = rdna2_gart_flush(sc)) != 0)
		return (err);
	/* A compute queue is mapped by the KIQ, so that one comes first. */
	if (kind == 0 && hq_by_kiq(sc) &&
	    (err = rdna2_hq_kiq_ensure(sc)) != 0)
		return (err);
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_enable(sc);
	err = hq_program(sc, q);
	if (err == 0) {
		q->live = true;
		sc->hq_live[q->slot] = q;
	}
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

/*
 * A virtual graphics queue's fence page, for slot RDNA2_HQ_SLOTS or later: made
 * once and mapped until detach, as hq_create's. The caller owns the slot, and
 * nothing the ring still runs writes its fence: a queue leaves its slot only
 * once its work landed, and with a GPU reset owed no new queue is made.
 */
int
rdna2_vq_page(struct rdna2_softc *sc, struct rdna2_hq *q, u_int slot)
{
	void **pg;
	int err;

	KASSERT(slot >= RDNA2_HQ_SLOTS && slot < RDNA2_HQ_ALL,
	    ("rdna2: virtual queue slot %u", slot));
	pg = &sc->hq_page[slot][HQ_WB];
	q->slot = slot;
	if (*pg == NULL) {
		*pg = contigmalloc(PAGE_SIZE, M_DEVBUF, M_WAITOK | M_ZERO, 0,
		    ~(vm_paddr_t)0, PAGE_SIZE, 0);
		if ((err = rdna2_gart_map(sc, hq_gart(q, HQ_WB),
		    vtophys(*pg))) != 0) {
			contigfree(*pg, PAGE_SIZE, M_DEVBUF);
			*pg = NULL;
			return (err);
		}
	} else
		memset(*pg, 0, PAGE_SIZE);
	/* Every time, as hq_create: the flush for a new page may have failed. */
	if ((err = rdna2_gart_flush(sc)) != 0)
		return (err);
	q->page[HQ_WB] = *pg;
	return (0);
}

/*
 * MEC1's queues a pipe, by GC version: no register is known to say it. 0: not
 * in the table, and no queue is made.
 */
u_int
rdna2_hq_queues(const struct rdna2_softc *sc)
{
	static const struct { uint8_t major, minor, rev, queues; } t[] = {
		{ 10, 3, 0, 4 },	/* from amdgpu, not run on our hardware */
		{ 10, 3, 6, 4 },	/* measured: see rdna2.h */
	};
	u_int i;

	for (i = 0; i < nitems(t); i++)
		if (sc->ip.gc.major == t[i].major &&
		    sc->ip.gc.minor == t[i].minor && sc->ip.gc.rev == t[i].rev)
			return (MIN(t[i].queues, RDNA2_HQ_QUEUES));
	return (0);
}

/*
 * May a compute queue take this slot (pipe slot % 4, queue slot / 4)? Slot 0 is
 * the KIQ's. Where the KIQ unmaps the queues (hq_by_kiq), it never comes back
 * from unmapping one of its own pipe (2026-12-30: 0.1 hung, the 12 on pipes 1
 * to 3 did not), so all of pipe 0 is out.
 */
bool
rdna2_hq_slot_ok(const struct rdna2_softc *sc, u_int slot)
{
	return (hq_by_kiq(sc) ? slot % RDNA2_HQ_PIPES != 0 :
	    slot != 0);
}

/*
 * The PQ base of any queue number, there or not: a read only. hq_mtx, as for
 * every GRBM_GFX_CNTL select, and the select is back at 0 before it is
 * dropped: the kernel's own queues are live by now.
 */
static uint32_t
hq_probe_base(struct rdna2_softc *sc, u_int pipe, u_int queue)
{
	uint32_t v;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	gc_w(sc, GRBM_GFX_CNTL, (pipe & 3) | (HQ_ME << 2) | ((queue & 7) << 8));
	v = gc_r(sc, CP_HQD_PQ_BASE);
	grbm_select(sc, 0, 0, 0, 0);
	return (v);
}

/*
 * At attach, before the client node: every compute slot of the table takes a
 * queue (hq_create wants ACTIVE to read back). An error keeps the node from
 * being made. It also says whether selecting queue k + 4 reads queue k's
 * registers. That comparison means something only here: hq_create has just
 * given this slot a PQ_BASE no other slot has.
 */
int
rdna2_hq_slots_check(struct rdna2_softc *sc)
{
	const u_int n = RDNA2_HQ_PIPES * rdna2_hq_queues(sc);
	struct rdna2_hq *q;
	u_int slot, took = 0, same = 0;
	uint32_t own, past, act, deq, bell;
	int err = 0, inject;

	if (n == 0) {
		device_printf(sc->dev, "hq: GC %u.%u.%u is not in the table of "
		    "queues a pipe: no client queues\n", sc->ip.gc.major,
		    sc->ip.gc.minor, sc->ip.gc.rev);
		return (ENXIO);
	}
	q = malloc(sizeof(*q), M_DEVBUF, M_WAITOK | M_ZERO);
	inject = sc->inject;
	sc->inject &= ~RDNA2_INJECT_HQD_STUCK;	/* meant for a client's stop */
	for (slot = 1; slot < n; slot++) {
		if (!rdna2_hq_slot_ok(sc, slot))
			continue;
		if (slot == n - 1 && (inject & RDNA2_INJECT_SLOT_FAIL) != 0)
			err = EIO;
		else
			err = rdna2_hq_create(sc, q, slot % RDNA2_HQ_PIPES,
			    slot / RDNA2_HQ_PIPES);
		if (err != 0)
			break;
		mtx_lock(&sc->hq_mtx);
		own = hq_probe_base(sc, q->pipe, q->queue);
		past = hq_probe_base(sc, q->pipe, q->queue + 4);
		grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
		act = gc_r(sc, CP_HQD_ACTIVE);
		deq = gc_r(sc, CP_HQD_DEQUEUE_REQUEST);
		bell = gc_r(sc, CP_HQD_PQ_DOORBELL_CONTROL);
		grbm_select(sc, 0, 0, 0, 0);
		mtx_unlock(&sc->hq_mtx);
		same += own == past;
		took++;
		device_printf(sc->dev, "hq: slot check: pipe %u queue %u PQ_BASE "
		    "%#x; queue %u reads %#x; doorbell %u, control %#x, ACTIVE "
		    "%#x, DEQUEUE_REQUEST %#x\n", q->pipe, q->queue, own,
		    q->queue + 4, past, q->db, bell, act, deq);
		rdna2_hq_stop(sc, q);
		rdna2_hq_free(q);
		if (sc->hq_bad != 0) {
			err = EIO;
			break;
		}
	}
	sc->inject = inject;
	free(q, M_DEVBUF);
	sc->slot_check = err != 0 ? slot : 0;
	if (err != 0)
		device_printf(sc->dev, "hq: SLOT CHECK FAILED: pipe %u queue %u "
		    "(%d): no client queues\n", slot % RDNA2_HQ_PIPES,
		    slot / RDNA2_HQ_PIPES, err);
	else
		device_printf(sc->dev, "hq: slot check: %u compute slots took a "
		    "queue; queue k + 4 reads as queue k on %u of them\n",
		    took, same);
	return (err);
}

/*
 * The address the queue's fences are written to and the last fence's
 * number, for the cleaner to wait on (RDNA2_FENCE_WAIT). RDNA2_FENCE_NONE:
 * nothing to wait for: not live, all landed, or what had not landed was dropped
 * by a GPU reset (its fence never comes). RDNA2_FENCE_REFUSE: a GPU reset is
 * owed, as in rdna2_hq_skip: waves of the stuck work may still run, so nothing
 * may be taken as finished before it. hq_mtx held.
 */
int
rdna2_hq_fence(struct rdna2_softc *sc, struct rdna2_hq *q, uint64_t *va,
    uint32_t *seq)
{
	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (sc->hq_bad != 0 || sc->gq_bad || sc->clean_reset || sc->gpu_dead ||
	    (q != NULL && q->live && q->lost))
		return (RDNA2_FENCE_REFUSE);
	if (q == NULL || !q->live || !rdna2_hq_busy(q))
		return (RDNA2_FENCE_NONE);
	*va = hq_gart(q, HQ_WB) + WB_FENCE;
	*seq = q->seq;
	return (RDNA2_FENCE_WAIT);
}

/*
 * Queue `n` dwords and a fence after them; *seq gets the fence's number.
 * ENOSPC when the ring has no room (the caller waits on an earlier fence).
 */
/* Every submission in flight on a ring has a slot of q->own (n >= 1). */
#define HQ_FENCE_DW	8		/* hq_fence_pkt */
CTASSERT(HQ_RING_DW / (HQ_FENCE_DW + 1) < RDNA2_HQ_OWN);

int
rdna2_hq_submit(struct rdna2_softc *sc, struct rdna2_hq *q,
    const uint32_t *dw, u_int n, uint32_t *seq)
{
	return (rdna2_hq_submit_own(sc, q, dw, n, seq, NULL));
}

/*
 * The same, on the shared graphics ring for its virtual queue `vq`: under the
 * lock that numbers it on both, the submission is recorded as vq's owner's.
 * *seq is vq's number (a wave kill's marks, hq_kill_mark, can't miss it).
 */
static bool gq_read_all(struct rdna2_hq *q, int us);
static void gq_probe(struct rdna2_softc *sc, struct rdna2_hq *q,
    const char *when);

int
rdna2_hq_submit_own(struct rdna2_softc *sc, struct rdna2_hq *q,
    const uint32_t *dw, u_int n, uint32_t *seq, struct rdna2_hq *vq)
{
	int err;

	/*
	 * hq_mtx: rdna2_hq_idle sees wptr, seq and polling agree, and two
	 * clients of the shared graphics ring check room and write in turn.
	 */
	mtx_lock(&sc->hq_mtx);
	err = rdna2_hq_submit_locked(sc, q, dw, n, seq, vq);
	if (err == 0 && q->gfx && (sc->gfxoff_test & RDNA2_GT_PROBE) != 0 &&
	    !gq_read_all(q, 20000))
		gq_probe(sc, q, "submission");
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

int
rdna2_hq_submit_locked(struct rdna2_softc *sc, struct rdna2_hq *q,
    const uint32_t *dw, u_int n, uint32_t *seq, struct rdna2_hq *vq)
{
	volatile uint32_t *wb;
	u_int used;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (!q->live || (vq != NULL && !vq->live))
		return (EIO);	/* stopped, or lost to a GPU reset */
	wb = hq_wb(q);
	used = (q->wptr - wb[WB_RPTR / 4]) & (HQ_RING_DW - 1);
	if (n > HQ_RING_DW / 2 ||
	    used + n + (vq != NULL ? 2 : 1) * HQ_FENCE_DW >= HQ_RING_DW)
		return (ENOSPC);
	if (n == 0)
		return (EINVAL);
	hq_put(sc, q, dw, n, vq);
	*seq = vq != NULL ? vq->seq : q->seq;
	if (q->own != NULL) {
		struct rdna2_hq_own *o = &q->own[q->seq % RDNA2_HQ_OWN];

		o->seq = q->seq;
		o->blame = vq != NULL ? vq->blame : 0;
		o->uid = vq != NULL ? vq->blame_uid : RDNA2_NO_UID;
		o->sw = false;
	}
	return (0);
}

/* Is work written to the queue that neither landed nor was dropped? hq_mtx. */
bool
rdna2_hq_busy(const struct rdna2_hq *q)
{
	return (q->live && (int32_t)(rdna2_hq_landed(q) - q->seq) < 0 &&
	    !hq_range_has(q->ndead, q->dead, q->seq));
}

/*
 * The next `n` numbers are never written: they read failed, and the fence
 * moves past them. Refused (false, nothing changed) while the CP may still
 * write an older number after: work is outstanding, or a GPU reset is owed
 * (a stuck ring's dropped work reads as not busy, and its fence can still
 * land until that reset). The dead range is there before the fence moves, so
 * a reader that saw the fence sees the range. hq_mtx held.
 */
bool
rdna2_hq_skip(struct rdna2_softc *sc, struct rdna2_hq *q, u_int n)
{
	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (rdna2_hq_busy(q) || q->lost || sc->hq_bad != 0 || sc->gq_bad ||
	    sc->clean_reset || sc->gpu_dead)
		return (false);
	if (n == 0)
		return (true);
	hq_range_add(&q->ndead, q->dead, q->seq + 1, q->seq + n);
	q->seq += n;
	atomic_store_rel_32(&hq_wb(q)[WB_FENCE / 4], q->seq);
	return (true);
}

/*
 * The end-of-pipe write of `q`'s fence `seq`, caches written back first;
 * `irq`: with an interrupt once it is in memory.
 */
static void
hq_fence_pkt(uint32_t *f, const struct rdna2_hq *q, uint32_t seq, bool irq)
{
	uint64_t fence = hq_gart(q, HQ_WB) + WB_FENCE;

	f[0] = PACKET3(PACKET3_RELEASE_MEM, 6);
	f[1] = RELEASE_MEM_GCR | CACHE_FLUSH_AND_INV_TS_EVENT | (5u << 8);
	f[2] = RELEASE_MEM_DATA32 | (irq ? RELEASE_MEM_INT_CONFIRM : 0);
	f[3] = (uint32_t)fence;
	f[4] = (uint32_t)(fence >> 32);
	f[5] = seq;
	f[6] = 0;
	f[7] = 0;
}

/*
 * Queue `n` dwords and a fence; hq_mtx held, room checked by the caller. For a
 * virtual queue `vq` its own fence goes first, with no interrupt: whoever sees
 * the ring's sees the queue's. A `ping` (rdna2_kiq_ping) is polled for: its
 * fence raises no interrupt.
 */
static void
hq_put_as(struct rdna2_softc *sc, struct rdna2_hq *q, const uint32_t *dw,
    u_int n, struct rdna2_hq *vq, bool ping)
{
	uint32_t *ring = q->page[HQ_RING];
	uint32_t f[2 * HQ_FENCE_DW];
	u_int i, nf = 0;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	for (i = 0; i < n; i++)
		ring[(q->wptr + i) & (HQ_RING_DW - 1)] = dw[i];
	if (q->fresh && !q->kiq && !ping) {
		sbintime_t at = q->ready_t + sc->first_us * SBT_1US;
		u_int us;

		q->fresh = false;
		if (sc->first_us > 0 && sbinuptime() > at + 20 * SBT_1US)
			sc->first_late++;
		while (sc->first_us > 0 && sbinuptime() < at)
			DELAY(1);
		us = (u_int)((sbinuptime() - q->ready_t) / SBT_1US);
		sc->first_min = sc->first_n == 0 ? us : MIN(sc->first_min, us);
		sc->first_max = MAX(sc->first_max, us);
		sc->first_n++;
	}
	if (vq != NULL) {
		hq_fence_pkt(f, vq, ++vq->seq, false);
		nf = HQ_FENCE_DW;
	}
	hq_fence_pkt(f + nf, q, ++q->seq, !ping);
	nf += HQ_FENCE_DW;
	for (i = 0; i < nf; i++)
		ring[(q->wptr + n + i) & (HQ_RING_DW - 1)] = f[i];
	q->wptr += n + nf;
	hq_kick(sc, q, ping);
}

static void
hq_put(struct rdna2_softc *sc, struct rdna2_hq *q, const uint32_t *dw,
    u_int n, struct rdna2_hq *vq)
{
	hq_put_as(sc, q, dw, n, vq, false);
}

/*
 * The write pointer to the CP (gfx_v10_0_ring_set_wptr_compute/_gfx): the
 * doorbell; without one, polled memory (compute) or the HQD's register
 * (graphics). hq_mtx held.
 */
static void
hq_kick(struct rdna2_softc *sc, struct rdna2_hq *q, bool ping)
{
	volatile uint32_t *wb = hq_wb(q);

	wmb();
	wb[WB_WPTR / 4 + 1] = 0;
	wb[WB_WPTR / 4] = q->wptr;
	if (sc->db_on) {
		wmb();
		if ((sc->inject & RDNA2_INJECT_NO_DOORBELL) == 0 &&
		    !(ping && (sc->inject & RDNA2_INJECT_PING_LOST) != 0) &&
		    !(q->kiq && sc->kiq_mute))
			bus_write_8(sc->doorbell, (bus_size_t)q->db * 4,
			    q->wptr);
	} else if (q->gfx) {
		grbm_select(sc, 0, 0, 0, 0);
		gc_w(sc, CP_GFX_HQD_WPTR, q->wptr);
		gc_w(sc, CP_GFX_HQD_WPTR_HI, 0);
	} else
		rdna2_wptr_poll(sc, true);
}

/* Did a reset drop submission `seq`, or a failed one lose it (hq_lost)? */
bool
rdna2_hq_dead(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	bool lost;

	mtx_lock(&sc->hq_mtx);
	lost = q->lost && (int32_t)(seq - q->lost_lo) > 0 &&
	    (int32_t)(q->lost_hi - seq) >= 0;
	mtx_unlock(&sc->hq_mtx);
	return (lost || rdna2_hq_dropped(sc, q, seq));
}

/*
 * Work that reads dead: did a GPU reset drop it that its account did not owe?
 * On a ring that is stuck now, the reset still to come.
 */
bool
rdna2_hq_spared(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	bool spared;

	mtx_lock(&sc->hq_mtx);
	if (q->lost && (int32_t)(seq - q->lost_lo) > 0 &&
	    (int32_t)(q->lost_hi - seq) >= 0)
		spared = !q->owes;
	else
		spared = hq_range_has(q->nspared, q->spared, seq);
	mtx_unlock(&sc->hq_mtx);
	return (spared);
}

/* [lo, hi], just made dead, was lost to a reset q's account did not owe. */
static void
hq_spare(struct rdna2_hq *q, uint32_t lo, uint32_t hi)
{
	/* Forget the oldest, not merge: a merge could take in q's own fault. */
	if (q->nspared == RDNA2_HQ_DEAD_N) {
		q->nspared--;
		memmove(&q->spared[0], &q->spared[1],
		    q->nspared * sizeof(q->spared[0]));
	}
	hq_range_add(&q->nspared, q->spared, lo, hi);
}

/*
 * Is `seq` in a dead range: dropped by a reset that is over? (Work lost to
 * a queue reset that failed is not, until the GPU reset: a close still
 * waits for it and asks for that reset.)
 */
bool
rdna2_hq_dropped(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	bool dead;

	mtx_lock(&sc->hq_mtx);
	dead = hq_range_has(q->ndead, q->dead, seq);
	mtx_unlock(&sc->hq_mtx);
	return (dead);
}

/*
 * This queue's reset failed; `fence` is from before its wave kill. What had
 * not landed by then never counts as done, though the fence can still move
 * before the GPU reset. The first failure's fence stands. hq_mtx held.
 */
static void
hq_lost(struct rdna2_hq *q, uint32_t fence)
{
	if (!q->lost) {
		q->lost_lo = fence;
		q->lost_hi = fence;
	}
	if ((int32_t)(q->seq - q->lost_hi) > 0)
		q->lost_hi = q->seq;
	q->lost = true;
}

/*
 * [lo, hi] was dropped by a reset: it reads as failed from now on. Joined
 * to the newest range when it touches it; else a range of its own, so what
 * landed between two resets stays done. Out of ranges, the two oldest merge
 * (the work between them reads failed: the safe side). hq_mtx held.
 */
void
rdna2_hq_dead_add(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t lo,
    uint32_t hi)
{
	if ((sc->inject & RDNA2_INJECT_DEAD_WIDEN) != 0 && q->ndead > 0 &&
	    (int32_t)(hi - lo) >= 0) {
		q->dead[0].hi = hi;	/* the old way: one range, widened */
		return;
	}
	hq_range_add(&q->ndead, q->dead, lo, hi);
}

/*
 * After a GFX reset and the firmware reload (rdna2_recover.c): the MEC
 * starts again (doorbells too) and every live queue's HQD is programmed
 * afresh, empty. What a queue had submitted and not seen land is dropped
 * (its dead range, (fence, seq]); the queue takes new work. Slots that
 * had a stuck HQD are free again. Returns EIO if a queue would not take.
 */
int
rdna2_hq_restore(struct rdna2_softc *sc)
{
	struct rdna2_hq *q;
	uint32_t fence;
	u_int i;
	int err = 0;

	mtx_lock(&sc->hq_mtx);
	sc->mec_on = false;
	sc->db_on = false;
	sc->wptr_poll_on = false;
	sc->safe_depth = 0;		/* the RLC started afresh */
	sc->me_on = false;		/* the reset halted it */
	sc->hq_bad = 0;
	sc->gq_bad = false;
	sc->gq_valid = false;		/* the ring's state is gone */
	sc->gq_blame = 0;
	sc->clean_reset = false;	/* reset: a handover may clean again */
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((q = sc->hq_live[i]) == NULL)
			continue;
		fence = hq_wb(q)[WB_FENCE / 4];
		if (q->lost && (int32_t)(fence - q->lost_lo) > 0)
			fence = q->lost_lo;
		q->lost = false;
		if ((int32_t)(q->seq - fence) > 0) {
			rdna2_hq_dead_add(sc, q, fence + 1, q->seq);
			if (!q->owes) {
				hq_spare(q, fence + 1, q->seq);
				device_printf(sc->dev, "hq: %u job(s) of uid "
				    "%d's %s queue lost to a reset its account "
				    "did not owe: ECANCELED\n", q->seq - fence,
				    (int)q->blame_uid, q->gfx ? "graphics" :
				    "compute");
			}
		}
		q->owes = false;
	}
	rdna2_mec_enable(sc);
	/* The KIQ first: it maps the others. */
	for (i = 0; i <= nitems(sc->hq_live); i++) {
		q = i == 0 ? sc->kiq : sc->hq_live[i - 1];
		if (q == NULL || !q->live || (i != 0 && q == sc->kiq))
			continue;
		if (q->ring != NULL) {
			/* The ring's slot comes first: it took, or did not. */
			if (!q->ring->live) {
				sc->hq_live[q->slot] = NULL;
				q->live = false;
			}
			continue;
		}
		if (hq_program(sc, q) != 0) {
			hq_mark_bad(sc, q, "would not take after the GPU reset", false);
			sc->hq_live[q->slot] = NULL;
			q->live = false;
			err = EIO;
		}
	}
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

/* Has fence `seq` landed? (32-bit sequence, compared with wrap.) */
bool
rdna2_hq_done(struct rdna2_hq *q, uint32_t seq)
{
	return ((int32_t)(rdna2_hq_landed(q) - seq) >= 0);
}

/*
 * The hardware queue's fence, or a stopped queue's last. An atomic load:
 * the GPU writes the word.
 */
uint32_t
rdna2_hq_landed(const struct rdna2_hq *q)
{
	if (q->ended)
		return (q->end_fence);
	return (atomic_load_acq_32(&hq_wb(q)[WB_FENCE / 4]));
}

/*
 * `q` is stopped: work up to `fence` landed, the rest did not, whatever its
 * fence page says from now on. hq_mtx held.
 */
void
rdna2_hq_end(struct rdna2_hq *q, uint32_t fence)
{
	q->end_fence = fence;
	q->ended = true;
}

/*
 * Wait for fence `seq`, at most `ms` milliseconds: on the MSI if there is
 * one (rdna2_intr wakes sc->ih_irqs), else polling IH.
 */
int
rdna2_hq_wait(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq,
    u_int ms)
{
	int end = ticks + MAX(1, (int)((uint64_t)ms * hz / 1000));

	while (!rdna2_hq_done(q, seq)) {
		if (ticks - end >= 0)
			return (ETIMEDOUT);
		if (sc->msi) {
			if (tsleep(__DEVOLATILE(void *, &sc->ih_irqs), 0,
			    "rdna2hq", MAX(1, hz / 100)) == EWOULDBLOCK)
				sc->hq_wait_timeouts++;
		}
		else {
			pause("rdna2hq", MAX(1, hz / 100));
			(void)rdna2_ih_drain(sc, "hq poll");
		}
	}
	return (0);
}

#define	GQ_CLOSE_MS	1000	/* a closing graphics queue's work may finish */
#define	GQ_KILL_MS	200	/* after its waves are killed */

/* Did seq land, or a reset drop it, within ms? */
static bool
gq_settled(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq, u_int ms)
{
	return (rdna2_hq_dead(sc, q, seq) ||
	    rdna2_hq_wait(sc, q, seq, ms) == 0);
}

/*
 * The waves of `vmid` on a graphics queue are gone: the fault they latched is
 * unlatched before the next job runs there. Another VMID's is counted and left
 * to the service task. hq_mtx held.
 */
void
rdna2_hq_fault_unlatch(struct rdna2_softc *sc, u_int vmid)
{
	uint64_t page;
	uint32_t st;
	u_int i;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if ((st = rdna2_gfxhub_fault(sc, &page)) == 0)
		return;
	if (GFXHUB_FAULT_VMID(st) == vmid) {
		rdna2_gfxhub_fault_clear(sc);
		for (i = 0; i < 10 && (st = rdna2_gfxhub_fault(sc, &page)) != 0 &&
		    GFXHUB_FAULT_VMID(st) == vmid; i++)
			DELAY(1);
		if (st != 0 && GFXHUB_FAULT_VMID(st) == vmid) {
			sc->fault_left++;
			device_printf(sc->dev, "hq: VMID %u's fault stays "
			    "latched after a graphics queue reset: %#x at "
			    "%#jx\n", vmid, st, (uintmax_t)page);
		}
	}
	if (st != 0 && GFXHUB_FAULT_VMID(st) != vmid)
		sc->fault_other++;
}

/*
 * Reset one queue: its waves killed, then a compute queue's HQD dequeued and
 * programmed again, empty; a graphics queue's ring runs on to its end, or a
 * GPU reset is owed. Its unfinished work never reads done; q->seq goes on.
 */
int
rdna2_hq_reset(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t fence, seq;
	u_int i, resets __diagused;
	bool settled = false;
	int err, err2;

	if (!q->live)
		return (ENXIO);
	mtx_lock(&sc->hq_mtx);
	/*
	 * The dropped range starts after the fence as it stands before the
	 * waves are killed: killing a hung wave can let the CP run on to its
	 * end-of-pipe write, so a fence read after the kill can name work that
	 * never finished. Work whose fence lands between this read and the kill
	 * reads failed too (EIO for work that may have finished: the safe side,
	 * never done for work that did not). Both reads are atomic loads: the
	 * GPU writes the word, and the compiler must not merge them.
	 */
	fence = atomic_load_acq_32(&hq_wb(q)[WB_FENCE / 4]);
	q->rst_fence_pre = fence;
	if ((sc->inject & RDNA2_INJECT_DEAD_RACE) != 0)
		atomic_store_rel_32(&hq_wb(q)[WB_FENCE / 4], q->seq);
	err = rdna2_rlc_safe_mode(sc, true);
	sq_kill_vmid(sc, q->vmid, q);
	q->rst_fence_post = atomic_load_acq_32(&hq_wb(q)[WB_FENCE / 4]);
	if ((sc->inject & RDNA2_INJECT_DEAD_LATE) != 0)
		fence = q->rst_fence_post;
	if (q->gfx) {
		(void)rdna2_rlc_safe_mode(sc, false);
		/*
		 * With its waves gone the CP runs on: wait for the end-of-pipe
		 * fence of the newest submission (not the read pointer, which
		 * passes work whose waves still write), so nothing of the
		 * queue touches memory once its work reads failed. The queue
		 * is whole then, still mapped. Without that fence it is stuck
		 * and nothing else takes it off (RESET_QUEUES does nothing on
		 * this chip): a GPU reset is owed.
		 *
		 * The shared ring's callers have killed and waited already.
		 *
		 * hq_mtx is dropped for the wait. The caller's reset_sx keeps
		 * a GPU reset out, and its hold on q keeps q's pages and new
		 * submissions out.
		 */
		sx_assert(&sc->reset_sx, SA_LOCKED);
		seq = q->seq;
		if (q->own == NULL && !sc->gq_bad) {
			resets = sc->gpu_resets;
			mtx_unlock(&sc->hq_mtx);
			settled = rdna2_hq_dropped(sc, q, seq) ||
			    rdna2_hq_wait(sc, q, seq, GQ_KILL_MS) == 0;
			mtx_lock(&sc->hq_mtx);
			KASSERT(q->live && sc->gpu_resets == resets &&
			    q->seq == seq, ("rdna2: graphics queue reset: live "
			    "%d, GPU resets %u -> %u, seq %u -> %u", q->live,
			    resets, sc->gpu_resets, seq, q->seq));
		}
		if (settled) {
			/* What the kill took landed too: failed, not done. */
			if ((int32_t)(seq - fence) > 0)
				rdna2_hq_dead_add(sc, q, fence + 1, seq);
			/*
			 * After a VM fault: the VM's waves on this queue are
			 * gone, so what they latched since the service task's
			 * clear is unlatched before the next job runs here.
			 * Another VM's fault is the service task's to clear.
			 */
			rdna2_hq_fault_unlatch(sc, q->vmid);
		} else {
			hq_mark_bad(sc, q, "is stuck", true);
			q->owes = true;
			hq_lost(q, fence);
			/*
			 * The shared ring's clients lose what has not landed
			 * by now. What the kill took of its own client is in
			 * that queue's killed range already.
			 */
			for (i = 0; i < nitems(sc->hq_live); i++) {
				struct rdna2_hq *vq = sc->hq_live[i];
				uint32_t upto;

				if (vq == NULL || vq->ring != q ||
				    !rdna2_hq_busy(vq))
					continue;
				upto = rdna2_hq_landed(vq);
				/* Tests: its fence moves on before the reset. */
				if ((sc->inject & RDNA2_INJECT_DEAD_RACE) != 0)
					atomic_store_rel_32(
					    &hq_wb(vq)[WB_FENCE / 4], vq->seq);
				if ((sc->inject & RDNA2_INJECT_DEAD_LATE) != 0)
					upto = rdna2_hq_landed(vq);
				hq_lost(vq, upto);
			}
			err = ETIMEDOUT;
		}
		mtx_unlock(&sc->hq_mtx);
		q->resets++;
		device_printf(sc->dev, "hq: graphics queue reset (fence %u of "
		    "%u): waves killed, the ring %s\n", fence, seq,
		    settled ? "ran on" : "is stuck");
		if (!settled)
			rdna2_hq_report(sc, q, "after the kill");
		return (err);
	}
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	err2 = hqd_dequeue(sc, DEQUEUE_RESET_WAVES);
	grbm_select(sc, 0, 0, 0, 0);
	(void)rdna2_rlc_safe_mode(sc, false);
	if (err2 != 0)
		hq_mark_bad(sc, q, "would not reset", true);
	if (err == 0)
		err = err2;
	if (err == 0) {
		/*
		 * What had not landed never runs: a dead range first, then
		 * the fence moves past it, so that work reads failed, never
		 * done, whoever asks.
		 */
		if ((int32_t)(q->seq - fence) > 0 &&
		    (sc->inject & RDNA2_INJECT_DEAD_NONE) == 0)
			rdna2_hq_dead_add(sc, q, fence + 1, q->seq);
		hq_wb(q)[WB_FENCE / 4] = q->seq;
		err = hq_program(sc, q);
	} else {
		q->owes = true;		/* its own reset failed */
		hq_lost(q, fence);
	}
	mtx_unlock(&sc->hq_mtx);
	q->resets++;
	return (err);
}

/*
 * Before a graphics queue is unmapped: its newest work lands, else its
 * waves are killed and the CP runs on to its end. An inactive HQD does not
 * say that the CP can run the next queue, only a CP that got there does.
 * True: it did. *killed: *fence is the last fence from before the kill.
 */
static bool
gq_settle(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t *fence,
    bool *killed)
{
	uint32_t seq;
	bool ok;

	mtx_lock(&sc->hq_mtx);
	seq = q->seq;
	ok = !sc->gq_bad;
	mtx_unlock(&sc->hq_mtx);
	/* A reset is owed already: it won't move, so don't wait for it. */
	if (ok && gq_settled(sc, q, seq, GQ_CLOSE_MS))
		return (true);
	mtx_lock(&sc->hq_mtx);
	if (!q->live) {			/* a GPU reset took it meanwhile */
		mtx_unlock(&sc->hq_mtx);
		return (true);
	}
	*fence = rdna2_hq_landed(q);	/* before the kill */
	*killed = true;
	(void)rdna2_rlc_safe_mode(sc, true);
	sq_kill_vmid(sc, q->vmid, q);
	(void)rdna2_rlc_safe_mode(sc, false);
	mtx_unlock(&sc->hq_mtx);
	ok = ok && gq_settled(sc, q, seq, GQ_KILL_MS);
	mtx_lock(&sc->hq_mtx);
	if (q->blame != 0 && (sc->inject & RDNA2_INJECT_CLOSE_STUCK) != 0) {
		sc->inject &= ~RDNA2_INJECT_CLOSE_STUCK;
		device_printf(sc->dev, "hq: inject: this ring counts as "
		    "stuck\n");
		ok = false;
	}
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "hq: the graphics queue closed with work on it "
	    "(fence %u of %u): waves killed, the ring %s\n", *fence, seq,
	    ok ? "ran on" : "is stuck");
	return (ok);
}

/* Stop a queue (draining, then resetting its waves if it will not). */
void
rdna2_hq_stop(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t fence = 0;
	bool killed = false, settled = true, owed = false, beside = false;
	int err = 0, unmap;

	if (q->live && q->gfx)
		settled = gq_settle(sc, q, &fence, &killed);
	if (!q->live) {
		if (q->gfx) {
			mtx_lock(&sc->hq_mtx);
			if (sc->gq_owner == q)	/* lost to a GPU reset */
				sc->gq_owner = NULL;
			mtx_unlock(&sc->hq_mtx);
		}
		return;
	}
	mtx_lock(&sc->hq_mtx);
	if (q->gfx) {
		/* A stuck ring, or one the preempt left mapped: nothing else
		 * takes it off (RESET_QUEUES does nothing on this chip), so
		 * its owner owes a GPU reset. */
		if (settled && killed && q->blame != 0 &&
		    (sc->inject & RDNA2_INJECT_CLOSE_PREEMPT) != 0) {
			sc->inject &= ~RDNA2_INJECT_CLOSE_PREEMPT;
			device_printf(sc->dev, "hq: inject: this preempt "
			    "fails\n");
			unmap = ETIMEDOUT;
		} else
			unmap = settled ? gq_unmap(sc, q) : EBUSY;
		if (killed)
			sc->gq_close = RDNA2_GQCLOSE_KILLED |
			    (settled ? 0 : RDNA2_GQCLOSE_STUCK) |
			    (settled && unmap != 0 ? RDNA2_GQCLOSE_PREEMPT : 0) |
			    (unmap != 0 ? RDNA2_GQCLOSE_OWED : 0);
		grbm_select(sc, 0, 0, 0, 0);
		if (killed || unmap != 0)
			device_printf(sc->dev, "hq: graphics queue stop: ring "
			    "%s, preempt %d; HQD ACTIVE %#x "
			    "DEQUEUE_REQUEST %#x CP_STAT %#x\n", settled ?
			    "at its end" : "stuck", settled ? unmap : -1,
			    gc_r(sc, CP_GFX_HQD_ACTIVE),
			    gc_r(sc, CP_GFX_HQD_DEQUEUE_REQUEST),
			    gc_r(sc, CP_STAT));
		if (unmap != 0) {
			hq_mark_bad(sc, q, "would not stop", true);
			owed = true;
		}
		goto out;
	}
	/*
	 * An idle queue the KIQ mapped is unmapped by it. Whatever that leaves
	 * active, a queue with work on it and the KIQ itself go by registers.
	 */
	if (hq_by_kiq(sc) && !q->kiq && rdna2_hq_done(q, q->seq) &&
	    (unmap = hq_unmap(sc, q)) != 0) {
		device_printf(sc->dev, "hq: pipe %u queue %u: UNMAP_QUEUES "
		    "failed (%d)%s\n", q->pipe, q->queue, unmap,
		    unmap == EBUSY ? "; stopped by registers" : "");
		/* A silent KIQ may still unmap it later: only a reset settles it. */
		if (unmap != EBUSY) {
			if (!sc->gpu_dead) {
				hq_mark_bad(sc, q, "was not unmapped", false);
				owed = true;
			}
			goto out;
		}
	}
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	if (hqd_dequeue(sc, DEQUEUE_DRAIN) != 0) {
		fence = rdna2_hq_landed(q);	/* before the kill */
		beside = rdna2_turn_beside(sc, q);
		killed = true;
		(void)rdna2_rlc_safe_mode(sc, true);
		grbm_select(sc, 0, 0, 0, 0);
		sq_kill_vmid(sc, q->vmid, q);
		grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
		if ((sc->inject & RDNA2_INJECT_DEAD_RACE) != 0)
			atomic_store_rel_32(&hq_wb(q)[WB_FENCE / 4], q->seq);
		if ((sc->inject & RDNA2_INJECT_DEAD_LATE) != 0)
			fence = rdna2_hq_landed(q);
		err = hqd_dequeue(sc, DEQUEUE_RESET_WAVES);
		(void)rdna2_rlc_safe_mode(sc, false);
		device_printf(sc->dev, "hq: pipe %u queue %u stop: drain timed "
		    "out, waves reset (%d)\n", q->pipe, q->queue, err);
	}
	if ((sc->inject & RDNA2_INJECT_HQD_STUCK) != 0) {
		sc->inject &= ~RDNA2_INJECT_HQD_STUCK;
		device_printf(sc->dev, "hq: inject: this stop fails\n");
		err = ETIMEDOUT;
	}
	/* HQD_STUCK takes the first stop of any queue; this one an app's kill. */
	if (killed && q->blame != 0 &&
	    (sc->turn_test & RDNA2_TURN_TEST_STUCK) != 0) {
		sc->turn_test &= ~RDNA2_TURN_TEST_STUCK;
		device_printf(sc->dev, "hq: turns_test: this stop fails\n");
		err = ETIMEDOUT;
	}
	grbm_select(sc, 0, 0, 0, 0);
	if (err != 0) {
		hq_mark_bad(sc, q, "would not stop", true);
		owed = true;
	}
out:
	/* A reset owed is charged as one; a kill alone counts by itself. */
	if (killed && !owed)
		rdna2_kill_note(sc, q, beside);
	if (q->gfx && sc->gq_owner == q)
		sc->gq_owner = NULL;
	if (sc->hq_live[q->slot] == q)
		sc->hq_live[q->slot] = NULL;
	q->live = false;
	rdna2_hq_end(q, killed ? fence : rdna2_hq_landed(q));
	mtx_unlock(&sc->hq_mtx);
}

/* Kill VMID `vmid`'s waves (a virtual queue's hung or closing work). */
void
rdna2_hq_kill_vmid(struct rdna2_softc *sc, u_int vmid)
{
	mtx_lock(&sc->hq_mtx);
	(void)rdna2_rlc_safe_mode(sc, true);
	sq_kill_vmid(sc, vmid, NULL);
	(void)rdna2_rlc_safe_mode(sc, false);
	mtx_unlock(&sc->hq_mtx);
}

/*
 * The queue gives its slot's pages back to the slot (stopped first); they
 * stay mapped for the slot's next queue.
 */
void
rdna2_hq_free(struct rdna2_hq *q)
{
	u_int i;

	for (i = 0; i < HQ_NPAGES; i++)
		q->page[i] = NULL;
}

/* After bus mastering is off: every slot's pages back. */
void
rdna2_hq_pages_free(struct rdna2_softc *sc)
{
	u_int s, i;

	for (s = 0; s < nitems(sc->hq_page); s++)
		for (i = 0; i < HQ_NPAGES; i++) {
			if (sc->hq_page[s][i] != NULL)
				contigfree(sc->hq_page[s][i], PAGE_SIZE,
				    M_DEVBUF);
			sc->hq_page[s][i] = NULL;
		}
	if (sc->csb_page != NULL)
		contigfree(sc->csb_page, PAGE_SIZE, M_DEVBUF);
	sc->csb_page = NULL;
	rdna2_switch_free(sc);
}

/* The clear-state buffer's dwords, or 0 when they do not fit `cap`. */
u_int
rdna2_csb_copy(uint32_t *p, u_int cap)
{
	if (nitems(gfx10_csb) > cap)
		return (0);
	memcpy(p, gfx10_csb, sizeof(gfx10_csb));
	return (nitems(gfx10_csb));
}

/* An INDIRECT_BUFFER of `dw` dwords at `va` in `vmid`; 4 dwords. */
u_int
rdna2_pkt_ib(uint32_t *p, uint64_t va, u_int dw, u_int vmid)
{
	p[0] = PACKET3(PACKET3_INDIRECT_BUFFER, 2);
	p[1] = (uint32_t)va & 0xfffffffc;
	p[2] = (uint32_t)(va >> 32) & 0xffff;
	p[3] = INDIRECT_BUFFER_VALID | (dw & 0xfffff) | ((vmid & 0xf) << 24);
	return (4);
}

uint32_t
rdna2_hq_rptr(struct rdna2_hq *q)
{
	return (hq_wb(q)[WB_RPTR / 4]);
}

/* The queue's HQD and writeback state, for a queue that is lost or stuck. */
void
rdna2_hq_report(struct rdna2_softc *sc, struct rdna2_hq *q, const char *why)
{
	static const struct { const char *n; uint32_t r; } regs[] = {
		{ "CP_HQD_ACTIVE", CP_HQD_ACTIVE },
		{ "CP_HQD_PQ_RPTR", CP_HQD_PQ_RPTR },
		{ "CP_HQD_PQ_WPTR", CP_HQD_PQ_WPTR_LO },
		{ "CP_HQD_IB_RPTR", CP_HQD_IB_RPTR },
		{ "CP_HQD_IB_CONTROL", CP_HQD_IB_CONTROL },
		{ "CP_HQD_HQ_STATUS0", CP_HQD_HQ_STATUS0 },
		{ "CP_HQD_EOP_RPTR", CP_HQD_EOP_RPTR },
		{ "CP_HQD_EOP_WPTR", CP_HQD_EOP_WPTR },
		{ "CP_HQD_EOP_EVENTS", CP_HQD_EOP_EVENTS },
		{ "CP_HQD_ERROR", CP_HQD_ERROR },
		{ "CP_HQD_DEQUEUE_REQUEST", CP_HQD_DEQUEUE_REQUEST },
		{ "CP_HQD_DEQUEUE_STATUS", CP_HQD_DEQUEUE_STATUS },
		/* The whole chip's: is anything still busy, and which block? */
		{ "GRBM_STATUS", GRBM_STATUS }, { "GRBM_STATUS2", GRBM_STATUS2 },
		{ "GRBM_STATUS_SE0", GRBM_STATUS_SE0 },
		{ "CP_CPC_STATUS", CP_CPC_STATUS },
		{ "CP_CPC_BUSY_STAT", CP_CPC_BUSY_STAT },
		{ "CP_CPC_STALLED_STAT1", CP_CPC_STALLED_STAT1 },
	};
	volatile uint32_t *wb = hq_wb(q);
	uint32_t v[nitems(regs)];
	u_int i;

	if (!q->live)
		return;
	if (q->gfx) {
		gq_report(sc, q, why);
		return;
	}
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	for (i = 0; i < nitems(regs); i++)
		v[i] = gc_r(sc, regs[i].r);
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "hq: pipe %u queue %u %s: wptr %u, rptr report "
	    "%u, fence %u of %u, resets %u\n", q->pipe, q->queue, why, q->wptr,
	    wb[WB_RPTR / 4], wb[WB_FENCE / 4], q->seq, q->resets);
	device_printf(sc->dev, "hq:   when programmed: EOP_RPTR %#x EOP_WPTR "
	    "%#x found, EOP_RPTR %#x once active\n", q->eop_was[0],
	    q->eop_was[1], q->eop_made);
	for (i = 0; i < nitems(regs); i++)
		device_printf(sc->dev, "hq:   %s %#x\n", regs[i].n, v[i]);
}

/*
 * --- the graphics queue (stage 9b) ---
 *
 * ME pipe 0 queue 0, mapped by the KIQ from an MQD as
 * gfx_v10_0_gfx_mqd_init builds it (Linux gfx_v10_0.c, MIT). Programmed by
 * registers instead, the HQD went active and took the doorbell but the ME
 * sat in a PFP_SYNC_ME with the PFP busy (2026-12-24). Before the ME runs,
 * the RLC has the clear-state buffer (RLC_CSIB) and the CP its context
 * count: on the R9700 a gfx queue without them sat busy on its first
 * packet. After each map the ring starts with the clear-state preamble,
 * as gfx_v10_0_cp_gfx_start sends it.
 */
#define CP_INT_CNTL_RING0	0x1e0a
#define GFX10_MAX_HW_CONTEXTS	8	/* gfx_v10_0_gpu_early_init, GC 10.3 */
#define PACKET3_MAP_QUEUES	0xa2
#define PACKET3_UNMAP_QUEUES	0xa3
#define PACKET3_SET_RESOURCES	0xa0
/* struct v10_gfx_mqd (v10_structs.h), dword offsets. */
#define MQD_BASE_ADDR		128
#define MQD_BASE_ADDR_HI	129
#define MQD_HQD_ACTIVE		130
#define MQD_HQD_VMID		131
#define MQD_HQD_QUEUE_PRIORITY	134
#define MQD_HQD_QUANTUM		135
#define MQD_HQD_BASE		136
#define MQD_HQD_BASE_HI		137
#define MQD_HQD_RPTR		138
#define MQD_HQD_RPTR_ADDR	139
#define MQD_HQD_RPTR_ADDR_HI	140
#define MQD_WPTR_POLL_ADDR_LO	141
#define MQD_WPTR_POLL_ADDR_HI	142
#define MQD_DOORBELL_CONTROL	143
#define MQD_HQD_CNTL		145
#define MQD_HQD_WPTR		149
#define MQD_HQD_WPTR_HI		150
#define MQD_GFX_MQD_CONTROL	162
#define MQD_DWORDS		512
CTASSERT(MQD_DWORDS * 4 <= PAGE_SIZE);
/* gq_first_ib's IB: NOPs in the free end of the clear-state page. */
#define GQ_FIRST_IB		(PAGE_SIZE - 64)
#define GQ_FIRST_IB_DW		16
CTASSERT(sizeof(gfx10_csb) <= GQ_FIRST_IB);
CTASSERT(nitems(gfx10_csb) + 4 + 16 < HQ_RING_DW);

static struct rdna2_hq hq_kiq;

/* gfx_v10_0_cp_gfx_enable(false); hq_mtx held. */
static void
gq_me_halt(struct rdna2_softc *sc)
{
	if (!sc->me_on)
		return;
	gc_w(sc, CP_ME_CNTL, gc_r(sc, CP_ME_CNTL) | CP_ME_HALTS);
	sc->me_on = false;
}

/* gfx_v10_0_cp_gfx_enable(true): CP_STAT idles, bounded at 100 ms. */
static int
gq_me_start(struct rdna2_softc *sc)
{
	uint32_t v;
	int us;

	if (sc->me_on)
		return (0);
	/*
	 * The constant engine runs too, though nothing of ours uses it: with
	 * it halted the CP does not read the ring at all. Its RAM is cleared
	 * instead (rdna2_ce_put).
	 */
	v = gc_r(sc, CP_ME_CNTL) & ~CP_ME_HALTS;
	if ((sc->turn_test & RDNA2_TURN_TEST_CE_HALT) != 0)
		v |= CP_CE_HALT;
	gc_w(sc, CP_ME_CNTL, v);
	/* gfx_v10_0_set_gfx_eop_interrupt_state: fences by interrupt. */
	gc_w(sc, CP_INT_CNTL_RING0, gc_r(sc, CP_INT_CNTL_RING0) |
	    TIME_STAMP_INT_ENABLE);
	sc->me_on = true;
	for (us = 0; us < 100000; us++) {
		if (gc_r(sc, CP_STAT) == 0)
			return (0);
		DELAY(1);
	}
	device_printf(sc->dev, "hq: CP_STAT %#x after the ME started\n",
	    gc_r(sc, CP_STAT));
	return (0);
}

/*
 * `n` dwords on the KIQ and its fence, waited for by polling (hq_mtx held,
 * so no sleep), bounded at 100 ms.
 */
static int
kiq_send(struct rdna2_softc *sc, const uint32_t *dw, u_int n)
{
	struct rdna2_hq *k = sc->kiq;
	u_int used, us;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (k == NULL || !k->live)
		return (ENXIO);
	used = (k->wptr - hq_wb(k)[WB_RPTR / 4]) & (HQ_RING_DW - 1);
	if (used + n + 8 >= HQ_RING_DW)
		return (ENOSPC);
	hq_put(sc, k, dw, n, NULL);
	for (us = 0; us < 100000; us += 10) {
		if (rdna2_hq_done(k, k->seq))
			return (0);
		DELAY(10);
	}
	device_printf(sc->dev, "hq: KIQ fence %u missing (rptr %u of %u)\n",
	    k->seq, hq_wb(k)[WB_RPTR / 4], k->wptr);
	return (ETIMEDOUT);
}

/*
 * Is the CP running after a GFXOFF wake? A fence through the KIQ says so
 * without a GC register: the ring, the doorbell and the fence are memory and
 * the doorbell BAR. Sleeps, at most `ms`. ENXIO: no live KIQ to ask.
 */
int
rdna2_kiq_ping(struct rdna2_softc *sc, u_int ms, u_int *us)
{
	const uint32_t nop[2] = { PACKET3(PACKET3_NOP, 0), 0 };
	struct rdna2_hq *k;
	sbintime_t t0 = sbinuptime(), end = t0 + ms * SBT_1MS;
	uint32_t seq;
	u_int used;
	int err = 0;

	mtx_lock(&sc->hq_mtx);
	k = sc->kiq;
	if (k == NULL || !k->live || !sc->db_on) {
		mtx_unlock(&sc->hq_mtx);
		return (ENXIO);
	}
	used = (k->wptr - hq_wb(k)[WB_RPTR / 4]) & (HQ_RING_DW - 1);
	if (used + nitems(nop) + 8 >= HQ_RING_DW) {
		mtx_unlock(&sc->hq_mtx);
		return (ENOSPC);
	}
	hq_put_as(sc, k, nop, nitems(nop), NULL, true);
	seq = k->seq;
	while (!rdna2_hq_done(k, seq)) {
		if (sbinuptime() >= end) {
			err = ETIMEDOUT;
			break;
		}
		mtx_unlock(&sc->hq_mtx);
		if (sbinuptime() - t0 < SBT_1MS)
			DELAY(5);
		else
			pause("rdna2wk", 1);
		mtx_lock(&sc->hq_mtx);
		if (sc->kiq != k || !k->live) {	/* a GPU reset took it */
			err = ENXIO;
			break;
		}
	}
	mtx_unlock(&sc->hq_mtx);
	*us = (u_int)(sbttous(sbinuptime() - t0));
	return (err);
}

/*
 * ACQUIRE_MEM over all memory with ACQUIRE_MEM_GCR_ALL
 * (gfx_v10_0_emit_mem_sync): ACQUIRE_MEM_DW dwords at p.
 */
void
rdna2_pkt_acquire_all(uint32_t *p)
{
	p[0] = PACKET3(PACKET3_ACQUIRE_MEM, 6);
	p[1] = 0;		/* CP_COHER_CNTL */
	p[2] = 0xffffffffu;	/* CP_COHER_SIZE */
	p[3] = 0x00ffffffu;	/* CP_COHER_SIZE_HI */
	p[4] = 0;		/* CP_COHER_BASE */
	p[5] = 0;		/* CP_COHER_BASE_HI */
	p[6] = 0x0000000au;	/* POLL_INTERVAL */
	p[7] = ACQUIRE_MEM_GCR_ALL;
}

/*
 * One GL2 write-back and invalidate (and the caches above it): an
 * ACQUIRE_MEM on the KIQ, then its fence, waited for asleep (at most 1 s)
 * with hq_mtx dropped. ENXIO when the KIQ cannot take it (a GPU reset in
 * progress, or the device dead or stopping); ETIMEDOUT when the fence did
 * not land. The callers are fe_gl2_sync (rdna2_fe.c) and, with
 * in_recovery, rdna2_recover once the queues are back.
 */
int
rdna2_gl2_flush_once(struct rdna2_softc *sc, bool in_recovery)
{
	uint32_t p[ACQUIRE_MEM_DW], seq;
	struct rdna2_hq *k;
	u_int used;

	rdna2_pkt_acquire_all(p);
	mtx_lock(&sc->hq_mtx);
	k = (struct rdna2_hq *)atomic_load_acq_ptr((volatile uintptr_t *)&sc->kiq);
	if ((sc->recovering && !in_recovery) || sc->gpu_dead || k == NULL ||
	    !k->live) {
		/* hq_restore brings the KIQ back with the other live queues. */
		if (in_recovery)
			device_printf(sc->dev, "hq: no live KIQ after the reset "
			    "for its GL2 flush\n");
		mtx_unlock(&sc->hq_mtx);
		return (ENXIO);
	}
	used = (k->wptr - hq_wb(k)[WB_RPTR / 4]) & (HQ_RING_DW - 1);
	if (used + nitems(p) + 8 >= HQ_RING_DW) {
		mtx_unlock(&sc->hq_mtx);
		return (ETIMEDOUT);	/* the KIQ is not moving */
	}
	hq_put(sc, k, p, nitems(p), NULL);
	seq = k->seq;
	mtx_unlock(&sc->hq_mtx);
	return (rdna2_hq_wait(sc, k, seq, 1000));
}

/*
 * gfx10_kiq_set_resources: which compute queues the KIQ may map, once per KIQ,
 * before the first of them. Without it the KIQ stood still on MAP_QUEUES
 * (2026-12-30). One bit per queue, eight to a pipe, MEC1 first; none of the
 * KIQ's own pipe (rdna2_hq_slot_ok). hq_mtx held.
 */
static int
kiq_set_resources(struct rdna2_softc *sc)
{
	uint32_t p[8] = { PACKET3(PACKET3_SET_RESOURCES, 6) };
	u_int i;
	int err;

	if (sc->kiq_res)
		return (0);
	for (i = 1; i < RDNA2_HQ_PIPES; i++)	/* pipe 0 is the KIQ's */
		p[2] |= ((1u << rdna2_hq_queues(sc)) - 1) << (i * 8);
	err = kiq_send(sc, p, nitems(p));
	if (err == 0) {
		sc->kiq_res = true;
		device_printf(sc->dev, "hq: the KIQ took SET_RESOURCES, queue "
		    "mask %#x\n", p[2]);
	}
	return (err);
}

/*
 * gfx10_kiq_map_queues for a compute queue (engine 0, ME field 0 is MEC1): the
 * CP loads the HQD from the MQD and activates it. If the KIQ does not answer, it
 * may still map the queue later, so the slot is not used again before a GPU
 * reset. hq_mtx held.
 */
static int
hq_map(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint64_t mqd = hq_gart(q, HQ_MQD), wptr = hq_gart(q, HQ_WB) + WB_WPTR;
	sbintime_t t0 = sbinuptime();
	uint32_t p[7], active;
	int err;

	if (!sc->db_on)
		return (ENXIO);
	err = kiq_set_resources(sc);
	if (err != 0) {
		if (err == ETIMEDOUT)
			hq_mark_bad(sc, q, "the KIQ did not take its resources",
			    false);
		return (err);
	}
	p[0] = PACKET3(PACKET3_MAP_QUEUES, 5);
	p[1] = (q->queue << 13) | (q->pipe << 16) | (1u << 29);
	p[2] = (uint32_t)q->db << 2;
	p[3] = (uint32_t)mqd;
	p[4] = (uint32_t)(mqd >> 32);
	p[5] = (uint32_t)wptr;
	p[6] = (uint32_t)(wptr >> 32);
	err = kiq_send(sc, p, nitems(p));
	if (err != 0) {
		if (err == ETIMEDOUT)
			hq_mark_bad(sc, q, "the KIQ did not map it", false);
		return (err);
	}
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	active = gc_r(sc, CP_HQD_ACTIVE);
	q->eop_made = gc_r(sc, CP_HQD_EOP_RPTR);
	grbm_select(sc, 0, 0, 0, 0);
	if ((active & 1) == 0) {
		device_printf(sc->dev, "hq: pipe %u queue %u: not active after "
		    "MAP_QUEUES\n", q->pipe, q->queue);
		return (EIO);
	}
	/* gfx_v10_0_set_compute_eop_interrupt_state(1, pipe, enable). */
	gc_w(sc, CP_ME1_PIPE0_INT_CNTL + q->pipe,
	    gc_r(sc, CP_ME1_PIPE0_INT_CNTL + q->pipe) | TIME_STAMP_INT_ENABLE);
	sc->hq_maps++;
	sc->hq_map_us = MAX(sc->hq_map_us, (u_int)sbttous(sbinuptime() - t0));
	return (0);
}

/*
 * PREEMPT_QUEUES (action 0) for an idle compute queue. EBUSY: the KIQ answered
 * but the HQD stays active. Any other error: a GPU reset is owed.
 * hq_mtx held.
 */
static int
hq_unmap(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	sbintime_t t0 = sbinuptime();
	uint32_t p[6];
	int err, us;

	p[0] = PACKET3(PACKET3_UNMAP_QUEUES, 4);
	p[1] = 1u << 29;
	p[2] = (uint32_t)q->db << 2;
	p[3] = p[4] = p[5] = 0;
	if (q->blame != 0 && (sc->turn_test & RDNA2_TURN_TEST_KIQ) != 0) {
		sc->turn_test &= ~RDNA2_TURN_TEST_KIQ;
		sc->kiq_mute = true;
		device_printf(sc->dev, "hq: turns_test: the KIQ is silent for "
		    "this unmap\n");
	}
	err = kiq_send(sc, p, nitems(p));
	sc->kiq_mute = false;
	if (err != 0) {
		if (err == ETIMEDOUT) {
			uint32_t act, deq, st;

			grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
			act = gc_r(sc, CP_HQD_ACTIVE);
			deq = gc_r(sc, CP_HQD_DEQUEUE_REQUEST);
			st = gc_r(sc, CP_HQD_HQ_STATUS0);
			grbm_select(sc, 0, 0, 0, 0);
			device_printf(sc->dev, "hq: pipe %u queue %u not "
			    "unmapped: ACTIVE %#x DEQUEUE_REQUEST %#x "
			    "HQ_STATUS0 %#x\n", q->pipe, q->queue, act, deq, st);
		}
		return (err);
	}
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	for (us = 0; us < 10000; us++) {
		if ((gc_r(sc, CP_HQD_ACTIVE) & 1) == 0)
			break;
		DELAY(1);
	}
	grbm_select(sc, 0, 0, 0, 0);
	if (us == 10000)
		return (EBUSY);
	sc->hq_unmaps++;
	sc->hq_unmap_us = MAX(sc->hq_unmap_us,
	    (u_int)sbttous(sbinuptime() - t0));
	return (0);
}

/* gfx_v10_0_gfx_mqd_init, HQD reset values where amdgpu reads them. */
static void
gq_mqd_init(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t *m = q->page[HQ_MQD];
	uint64_t ring = hq_gart(q, HQ_RING), wb = hq_gart(q, HQ_WB);
	uint64_t mqd = hq_gart(q, HQ_MQD);
	uint32_t v;

	grbm_select(sc, 0, 0, 0, 0);
	memset(m, 0, MQD_DWORDS * 4);
	m[MQD_HQD_WPTR] = 0;
	m[MQD_HQD_WPTR_HI] = 0;
	m[MQD_BASE_ADDR] = (uint32_t)mqd & 0xfffffffc;
	m[MQD_BASE_ADDR_HI] = (uint32_t)(mqd >> 32);
	/* VMID 0, PRIV_STATE, CACHE_POLICY 0. */
	v = gc_r(sc, CP_GFX_MQD_CONTROL) & ~(0xfu | 0x03000000u);
	m[MQD_GFX_MQD_CONTROL] = v | 0x100u;
	m[MQD_HQD_VMID] = 0;
	m[MQD_HQD_QUEUE_PRIORITY] = gc_r(sc, CP_GFX_HQD_QUEUE_PRIORITY) &
	    ~0xfu;
	m[MQD_HQD_QUANTUM] = gc_r(sc, CP_GFX_HQD_QUANTUM) | 1u;
	m[MQD_HQD_BASE] = (uint32_t)(ring >> 8);
	m[MQD_HQD_BASE_HI] = (uint32_t)(ring >> 40);
	m[MQD_HQD_RPTR_ADDR] = (uint32_t)(wb + WB_RPTR) & 0xfffffffc;
	m[MQD_HQD_RPTR_ADDR_HI] = (uint32_t)(wb >> 32) & 0xffff;
	m[MQD_WPTR_POLL_ADDR_LO] = (uint32_t)(wb + WB_WPTR) & 0xfffffffc;
	m[MQD_WPTR_POLL_ADDR_HI] = (uint32_t)(wb >> 32) & 0xffff;
	/* RB_BUFSZ = log2(dwords) - 1, RB_BLKSZ = RB_BUFSZ - 2. */
	v = gc_r(sc, CP_GFX_HQD_CNTL) & ~(0x3fu | 0x3f00u);
	v |= (uint32_t)(ffs(HQ_RING_DW) - 2);
	v |= (uint32_t)(ffs(HQ_RING_DW) - 4) << 8;
	m[MQD_HQD_CNTL] = v;
	v = gc_r(sc, CP_RB_DOORBELL_CONTROL) & ~(0x0ffffffcu | RB_DOORBELL_EN);
	m[MQD_DOORBELL_CONTROL] = sc->db_on ? v | RB_DOORBELL_OFFSET(q->db) |
	    RB_DOORBELL_EN : v;
	m[MQD_HQD_RPTR] = 0;
	m[MQD_HQD_ACTIVE] = 1;
	wmb();
}

/* The selected gfx HQD went inactive? Bounded at 100 ms. */
static int
gq_wait_inactive(struct rdna2_softc *sc)
{
	int us;

	grbm_select(sc, 0, 0, 0, 0);
	for (us = 0; us < 100000; us++) {
		if ((gc_r(sc, CP_GFX_HQD_ACTIVE) & 1) == 0)
			return (0);
		DELAY(1);
	}
	return (ETIMEDOUT);
}

/*
 * gfx10_kiq_unmap_queues, engine 4, action 0: preempt an idle queue. Action
 * 1, RESET_QUEUES, does nothing on gfx1036 (run igpu-20261227T140510Z-resetqprobe).
 * hq_mtx held.
 */
static int
gq_unmap(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint32_t p[6];
	int err;

	p[0] = PACKET3(PACKET3_UNMAP_QUEUES, 4);
	p[1] = (0u << 4) | (4u << 26) | (1u << 29);
	p[2] = (uint32_t)q->db << 2;
	p[3] = p[4] = p[5] = 0;
	if (sc->gfxoff_on && (sc->gfxoff_test & RDNA2_GT_OFF_UNMAPPED) != 0)
		rdna2_gating_locked(sc, false);
	if (sc->gfxoff_on && (sc->gfxoff_test & RDNA2_GT_SAFE) != 0)
		(void)rdna2_rlc_safe_mode(sc, true);
	if ((err = kiq_send(sc, p, nitems(p))) == 0)
		err = gq_wait_inactive(sc);
	if (sc->gfxoff_on && (sc->gfxoff_test & RDNA2_GT_SAFE) != 0)
		(void)rdna2_rlc_safe_mode(sc, false);
	return (err);
}

/* Has the CP read the graphics ring to its end? Bounded at us. */
static bool
gq_read_all(struct rdna2_hq *q, int us)
{
	for (; us > 0; us -= 10) {
		if (((hq_wb(q)[WB_RPTR / 4] ^ q->wptr) & (HQ_RING_DW - 1)) == 0)
			return (true);
		DELAY(10);
	}
	return (false);
}

/*
 * Trial (RDNA2_GT_PROBE): the graphics ring has work the CP does not read. The
 * registers, then one push after another until it does. hq_mtx held.
 */
static void
gq_probe(struct rdna2_softc *sc, struct rdna2_hq *q, const char *when)
{
	const char *what;
	uint32_t before = hq_wb(q)[WB_RPTR / 4];
	u_int s;

	grbm_select(sc, 0, 0, 0, 0);
	device_printf(sc->dev, "gqprobe: %s: rptr %u of %u not read; HQD ACTIVE "
	    "%#x RPTR %#x WPTR %#x DB_CTL %#x DB_RANGE %#x POLL %#x ME_CNTL "
	    "%#x\n", when, before, q->wptr, gc_r(sc, 0x1e80), gc_r(sc, 0x1e88),
	    gc_r(sc, 0x1e91), gc_r(sc, 0x1e8d), gc_r(sc, 0x1dfa),
	    gc_r(sc, 0x0f62), gc_r(sc, CP_ME_CNTL));
	device_printf(sc->dev, "gqprobe: CP_STAT %#x BUSY %#x STALLED1 %#x "
	    "STALLED3 %#x CPF_STATUS %#x GRBM %#x INT_CNTL0 %#x INT_STATUS0 "
	    "%#x RLC_STAT %#x GPM_STAT %#x CGCG %#x PG %#x\n",
	    gc_r(sc, CP_STAT), gc_r(sc, 0x0f3f), gc_r(sc, 0x0f3d),
	    gc_r(sc, 0x0f3c), gc_r(sc, 0x0e27), gc_r(sc, 0x0da4),
	    gc_r(sc, 0x1e0a), gc_r(sc, 0x1e0d), gc1_r(sc, 0x4c04),
	    gc1_r(sc, 0x4e6e), gc1_r(sc, 0x4c49), gc1_r(sc, 0x4c43));
	for (s = 0; s < 3 + RDNA2_GT_STEPS; s++) {
		switch (s) {
		case 0:
			what = "the same doorbell again";
			hq_kick(sc, q, false);
			break;
		case 1:
			what = "RLC safe mode in and out";
			(void)rdna2_rlc_safe_mode(sc, true);
			(void)rdna2_rlc_safe_mode(sc, false);
			break;
		case 2:
			what = "the write pointer by register";
			grbm_select(sc, 0, 0, 0, 0);
			gc_w(sc, CP_GFX_HQD_WPTR, q->wptr);
			gc_w(sc, CP_GFX_HQD_WPTR_HI, 0);
			break;
		default:
			what = rdna2_gating_step(sc, s - 3);
			break;
		}
		if (gq_read_all(q, 10000)) {
			device_printf(sc->dev, "gqprobe: %s: READ after: %s\n",
			    when, what);
			return;
		}
		/* A step may only help together with a new doorbell. */
		if (s > 0) {
			hq_kick(sc, q, false);
			if (gq_read_all(q, 10000)) {
				device_printf(sc->dev, "gqprobe: %s: READ after: "
				    "%s and a new doorbell\n", when, what);
				return;
			}
		}
		device_printf(sc->dev, "gqprobe: %s: no: %s (rptr %u, HQD WPTR "
		    "%#x)\n", when, what, hq_wb(q)[WB_RPTR / 4],
		    gc_r(sc, CP_GFX_HQD_WPTR));
	}
	device_printf(sc->dev, "gqprobe: %s: NOTHING HELPED\n", when);
}

static bool
gq_landed(struct rdna2_hq *q, int us)
{
	for (; us > 0; us -= 10) {
		if (rdna2_hq_done(q, q->seq))
			return (true);
		DELAY(10);
	}
	return (false);
}

/*
 * Trial (RDNA2_GT_PROBE): a graphics job that has not landed in 50 ms (the tests
 * that use it have short jobs only). The state its IB fetch needs, then one push
 * after another until the fence lands. hq_mtx held.
 */
void
rdna2_gq_ib_probe(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	static const char *const name[] = { "the VMID's TLB flushed",
	    "the VMID's hub context written again and flushed",
	    "its SH_MEM registers written again", "RLC safe mode in and out" };
	const char *what;
	uint32_t cfg, bases;
	u_int s, v = q->vmid;
	bool ok;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if ((sc->gfxoff_test & RDNA2_GT_PROBE) == 0)
		return;
	/* The attach's first job that lands is the baseline for the stuck one. */
	ok = gq_landed(q, 50000);
	if (ok && sc->ibprobe_base)
		return;
	gc_w(sc, GRBM_GFX_CNTL, (v & 0xf) << 4);
	cfg = gc_r(sc, SH_MEM_CONFIG);
	bases = gc_r(sc, SH_MEM_BASES);
	grbm_select(sc, 0, 0, 0, 0);
	device_printf(sc->dev, "ibprobe: %s: fence %u of %u; HQD RPTR %#x of %#x; "
	    "CP_STAT %#x STALLED1 %#x STALLED3 %#x GRBM %#x; ME header %#x PFP "
	    "header %#x; VMID %u SH_MEM %#x %#x\n", ok ? "baseline" : "stuck",
	    rdna2_hq_landed(q), q->seq,
	    gc_r(sc, CP_GFX_HQD_RPTR), q->wptr, gc_r(sc, CP_STAT),
	    gc_r(sc, CP_STALLED_STAT1), gc_r(sc, 0x0f3c), gc_r(sc, GRBM_STATUS),
	    gc_r(sc, CP_ME_HEADER_DUMP), gc_r(sc, CP_PFP_HEADER_DUMP), v, cfg,
	    bases);
	/* CP_CPF_STATUS, _BUSY_STAT, _STALLED_STAT1 (bit 9: the GFX UTCL1 waits for a
	 * translation), _BUSY_STAT2, CP_STALLED_STAT2, CP_BUSY_STAT. */
	device_printf(sc->dev, "ibprobe: %s: CPF status %#x busy %#x stalled "
	    "%#x busy2 %#x; STALLED2 %#x CP_BUSY %#x\n",
	    ok ? "baseline" : "stuck", gc_r(sc, 0x0e27), gc_r(sc, 0x0e28),
	    gc_r(sc, 0x0e29), gc_r(sc, 0x0e33), gc_r(sc, 0x0f3e),
	    gc_r(sc, 0x0f3f));
	/* Five looks 1 ms apart: one alone can't tell a fetch that never began. */
	for (s = 0; s < 5; s++) {
		device_printf(sc->dev, "ibprobe: %s: look %u: STALLED %#x %#x "
		    "%#x CPF %#x busy %#x stalled %#x; IB1 %#x %#x size %#x; HQD "
		    "RPTR %#x WPTR %#x ACTIVE %#x; PFP header %#x ME %#x\n",
		    ok ? "baseline" : "stuck", s, gc_r(sc, CP_STALLED_STAT1),
		    gc_r(sc, 0x0f3e), gc_r(sc, 0x0f3c), gc_r(sc, 0x0e27),
		    gc_r(sc, 0x0e28), gc_r(sc, 0x0e29), gc1_r(sc, 0x20cd),
		    gc1_r(sc, 0x20cc), gc1_r(sc, 0x20ce),
		    gc_r(sc, CP_GFX_HQD_RPTR), gc_r(sc, CP_GFX_HQD_WPTR),
		    gc_r(sc, CP_GFX_HQD_ACTIVE), gc_r(sc, CP_PFP_HEADER_DUMP),
		    gc_r(sc, CP_ME_HEADER_DUMP));
		DELAY(1000);
	}
	rdna2_hub_ctx_say(sc, 0, ok ? "baseline" : "stuck");
	rdna2_hub_ctx_say(sc, v, ok ? "baseline" : "stuck");
	if (ok) {
		sc->ibprobe_base = true;
		return;
	}
	for (s = 0; s < nitems(name) + RDNA2_GT_STEPS; s++) {
		what = s < nitems(name) ? name[s] : NULL;
		switch (s) {
		case 1:
			rdna2_vm_again(sc, v);
			rdna2_hub_ctx_say(sc, v, "written again");
			/* FALLTHROUGH */
		case 0:
			(void)rdna2_hub_flush_vmid(sc, v);
			break;
		case 2:
			gc_w(sc, GRBM_GFX_CNTL, (v & 0xf) << 4);
			gc_w(sc, SH_MEM_CONFIG, SH_MEM_CONFIG_DEFAULT);
			gc_w(sc, SH_MEM_BASES, SH_MEM_BASES_CLIENT);
			grbm_select(sc, 0, 0, 0, 0);
			break;
		case 3:
			(void)rdna2_rlc_safe_mode(sc, true);
			(void)rdna2_rlc_safe_mode(sc, false);
			break;
		default:
			what = rdna2_gating_step(sc, s - nitems(name));
			break;
		}
		if (gq_landed(q, 10000)) {
			device_printf(sc->dev, "ibprobe: LANDED after: %s\n",
			    what);
			return;
		}
	}
	device_printf(sc->dev, "ibprobe: NOTHING HELPED\n");
}

/*
 * Map the queue, empty, and start it with the clear-state preamble
 * (gfx_v10_0_kgq_init_queue, amdgpu_gfx_enable_kgq, _cp_gfx_start).
 * hq_mtx held.
 */
static int
gq_program(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint64_t mqd = hq_gart(q, HQ_MQD), wptr = hq_gart(q, HQ_WB) + WB_WPTR;
	uint64_t csb = HQ_CSB_GART;
	volatile uint32_t *wb = hq_wb(q);
	uint32_t p[7], *ring = q->page[HQ_RING];
	u_int i;
	int err;

	memset(q->page[HQ_RING], 0, PAGE_SIZE);
	wb[WB_RPTR / 4] = 0;
	wb[WB_WPTR / 4] = 0;
	wb[WB_WPTR / 4 + 1] = 0;
	q->wptr = 0;
	/* gfx_v10_0_init_csb, then gfx_v10_0_cp_gfx_start's CP init. */
	gc1_w(sc, RLC_CSIB_ADDR_HI, (uint32_t)(csb >> 32));
	gc1_w(sc, RLC_CSIB_ADDR_LO, (uint32_t)csb & 0xfffffffc);
	gc1_w(sc, RLC_CSIB_LENGTH, (uint32_t)nitems(gfx10_csb));
	gc_w(sc, CP_MAX_CONTEXT, GFX10_MAX_HW_CONTEXTS - 1);
	gc_w(sc, CP_DEVICE_ID, 1);
	gc_w(sc, GRBM_CNTL, (gc_r(sc, GRBM_CNTL) & ~0xffu) | 0xff);
	gq_mqd_init(sc, q);
	/* gfx_v10_0_cp_gfx_set_doorbell, Sienna Cichlid's fields. */
	gc_w(sc, CP_RB_DOORBELL_RANGE_LOWER, (q->db << 2) & 0xffc);
	gc_w(sc, CP_RB_DOORBELL_RANGE_UPPER, 0xffc);
	/* gfx10_kiq_map_queues: ME field 1 is the gfx ME, engine 4. */
	p[0] = PACKET3(PACKET3_MAP_QUEUES, 5);
	p[1] = (1u << 18) | (4u << 26) | (1u << 29);
	p[2] = (uint32_t)q->db << 2;
	p[3] = (uint32_t)mqd;
	p[4] = (uint32_t)(mqd >> 32);
	p[5] = (uint32_t)wptr;
	p[6] = (uint32_t)(wptr >> 32);
	if ((err = kiq_send(sc, p, nitems(p))) != 0)
		return (err);
	grbm_select(sc, 0, 0, 0, 0);
	if ((gc_r(sc, CP_GFX_HQD_ACTIVE) & 1) == 0) {
		device_printf(sc->dev, "hq: the graphics HQD is not active "
		    "after MAP_QUEUES\n");
		return (EIO);
	}
	(void)gq_me_start(sc);
	for (i = 0; i < nitems(gfx10_csb); i++)
		ring[q->wptr++] = gfx10_csb[i];
	ring[q->wptr++] = PACKET3(PACKET3_SET_BASE, 2);
	ring[q->wptr++] = CE_PARTITION_BASE;
	ring[q->wptr++] = 0x8000;
	ring[q->wptr++] = 0x8000;
	q->wptr += rdna2_ce_put(sc, ring + q->wptr);
	hq_kick(sc, q, false);
	/*
	 * The preamble fills most of the ring: the first submission has room
	 * once the CP has read it, within 100 ms.
	 */
	for (i = 0; i < 100000; i += 10) {
		if (wb[WB_RPTR / 4] == q->wptr) {
			sc->gq_read_t = sbinuptime();
			return (0);
		}
		DELAY(10);
	}
	if ((sc->gfxoff_test & RDNA2_GT_PROBE) != 0)
		gq_probe(sc, q, "preamble");
	device_printf(sc->dev, "hq: the graphics queue did not read its "
	    "clear-state preamble (rptr %u of %u)\n", wb[WB_RPTR / 4],
	    q->wptr);
	return (EIO);
}

/*
 * An empty IB of the kernel's (VMID 0) on a queue whose preamble was read,
 * waited for. Its fence has a word of its own: the queue's numbers are its
 * user's.
 */
static int
gq_first_ib(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	uint64_t done = hq_gart(q, HQ_WB) + WB_FIRST;
	volatile uint32_t *wb = hq_wb(q);
	uint32_t p[ACQUIRE_MEM_DW + 4 + HQ_FENCE_DW];
	uint32_t *f = p + ACQUIRE_MEM_DW + 4, *ring = q->page[HQ_RING];
	u_int i;

	rdna2_pkt_acquire_all(p);
	(void)rdna2_pkt_ib(p + ACQUIRE_MEM_DW, HQ_CSB_GART + GQ_FIRST_IB,
	    GQ_FIRST_IB_DW, 0);
	/* The ME's INDIRECT_BUFFER has no VALID bit. */
	p[ACQUIRE_MEM_DW + 3] &= ~INDIRECT_BUFFER_VALID;
	hq_fence_pkt(f, q, 1, false);
	f[3] = (uint32_t)done;
	f[4] = (uint32_t)(done >> 32);
	wb[WB_FIRST / 4] = 0;
	/* The CP has read all before this, so the ring has room. */
	for (i = 0; i < nitems(p); i++)
		ring[q->wptr++ & (HQ_RING_DW - 1)] = p[i];
	if (sc->gq_first == RDNA2_GQ_FIRST_LOST)
		sc->gq_first = 1;	/* once: the CP is not told */
	else
		hq_kick(sc, q, false);
	for (i = 0; i < 100000; i += 10) {
		if (atomic_load_acq_32(&wb[WB_FIRST / 4]) == 1) {
			sc->gq_firsts++;
			return (0);
		}
		DELAY(10);
	}
	device_printf(sc->dev, "hq: the graphics queue's first IB did not land "
	    "(rptr %u of %u)\n", wb[WB_RPTR / 4], q->wptr);
	return (EIO);
}

/*
 * Every graphics HQD is programmed here. With GFXOFF in use, the RLC's power
 * gating stays off until the queue's first IB has landed: one that comes while
 * GFX is clock-gated, with power gating due but not done, is lost (the CP takes
 * the packet and never fetches the IB). Seen 130 to 325 us after the preamble,
 * and later with a longer RLC_PG_DELAY_3; 0 of 8400 later IBs were lost. Why
 * only the first is not known. A queue that fails here may still be mapped, with
 * nobody to unmap it: a GPU reset is asked for. hq_mtx held, GFX held on.
 */
static int
gq_start(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	bool paused;
	int err;

	if (sc->gfxoff_want == 0 || sc->gq_first == 0)
		return (gq_program(sc, q));
	if ((err = rdna2_pg_pause(sc, &paused)) == 0 &&
	    (err = gq_program(sc, q)) == 0)
		err = gq_first_ib(sc, q);
	if (paused)
		rdna2_pg_resume(sc);
	if (err != 0)
		hq_mark_bad(sc, q, "would not start", false);
	return (err);
}

static void
gq_report(struct rdna2_softc *sc, struct rdna2_hq *q, const char *why)
{
	volatile uint32_t *wb = hq_wb(q);
	uint32_t v[12];

	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, 0, 0, 0, 0);
	v[0] = gc_r(sc, CP_GFX_HQD_ACTIVE);
	v[1] = gc_r(sc, CP_GFX_HQD_RPTR);
	v[2] = gc_r(sc, CP_GFX_HQD_WPTR);
	v[3] = gc_r(sc, CP_GFX_HQD_CSMD_RPTR);
	v[4] = gc_r(sc, CP_ME_CNTL);
	v[5] = gc_r(sc, CP_STAT);
	v[6] = gc_r(sc, CP_BUSY_STAT);
	v[7] = gc_r(sc, CP_STALLED_STAT1);
	v[8] = gc_r(sc, GRBM_STATUS);
	v[9] = gc_r(sc, CP_ME_HEADER_DUMP);
	v[10] = gc_r(sc, CP_PFP_HEADER_DUMP);
	v[11] = gc_r(sc, CP_GFX_HQD_CNTL);
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "hq: graphics queue %s: wptr %u, rptr report "
	    "%u, fence %u of %u, resets %u\n", why, q->wptr, wb[WB_RPTR / 4],
	    wb[WB_FENCE / 4], q->seq, q->resets);
	device_printf(sc->dev, "hq:   HQD ACTIVE %#x RPTR %#x WPTR %#x "
	    "CSMD_RPTR %#x CNTL %#x; CP_ME_CNTL %#x CP_STAT %#x CP_BUSY_STAT "
	    "%#x CP_STALLED_STAT1 %#x GRBM_STATUS %#x ME header %#x PFP "
	    "header %#x\n", v[0], v[1], v[2], v[3], v[11], v[4], v[5], v[6],
	    v[7], v[8], v[9], v[10]);
}

/*
 * The graphics queue: one at a time. A new owner waits up to
 * RDNA2_GQ_WAIT_MS for the last one to stop (a process that probed the
 * device and is still exiting), then gets EUSERS: another client holds
 * it, which is not the EBUSY of a ban or of a queue owing a GPU reset
 * (gq_bad), so a client waits out only those. The KIQ and the
 * clear-state page are made on first use and kept until detach.
 */
#define	RDNA2_GQ_WAIT_MS	3000
int
rdna2_hq_create_gfx(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	u_int i;
	int err, waited;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2)
		return (EINVAL);
	mtx_lock(&sc->hq_mtx);
	for (waited = 0; sc->gq_owner != NULL && !sc->gq_bad &&
	    waited < RDNA2_GQ_WAIT_MS; waited += 20)
		(void)mtx_sleep(&sc->gq_owner, &sc->hq_mtx, 0, "rdna2gq",
		    MAX(1, hz / 50));
	if (sc->gq_bad || sc->gq_owner != NULL) {
		err = sc->gq_bad ? EBUSY : EUSERS;
		mtx_unlock(&sc->hq_mtx);
		return (err);
	}
	sc->gq_owner = q;
	mtx_unlock(&sc->hq_mtx);
	if (sc->csb_page == NULL) {
		sc->csb_page = contigmalloc(PAGE_SIZE, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
		memcpy(sc->csb_page, gfx10_csb, sizeof(gfx10_csb));
		for (i = 0; i < GQ_FIRST_IB_DW; i++)
			((uint32_t *)sc->csb_page)[GQ_FIRST_IB / 4 + i] =
			    PACKET3(PACKET3_NOP, 0x3fff);	/* one dword */
		wmb();
		if ((err = rdna2_gart_map(sc, HQ_CSB_GART,
		    vtophys(sc->csb_page))) != 0)
			goto fail;
	}
	if ((err = rdna2_ce_prepare(sc)) != 0)
		goto fail;
	if ((err = rdna2_hq_kiq_ensure(sc)) != 0)
		goto fail;
	if ((err = hq_create(sc, q, 0, 0, 2)) != 0)
		goto fail;
	return (0);
fail:
	mtx_lock(&sc->hq_mtx);
	sc->gq_owner = NULL;
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

/*
 * The KIQ, made on first use (the graphics queue maps through it; every
 * client queue needs it for the GL2 flushes of freed pages, fe_gl2_sync)
 * and kept until detach. Callers hold reset_sx shared and GFX on.
 */
int
rdna2_hq_kiq_ensure(struct rdna2_softc *sc)
{
	int err = 0;

	sx_xlock(&sc->kiq_sx);
	if (sc->kiq == NULL) {
		if ((err = hq_create(sc, &hq_kiq, 0, 0, 1)) != 0)
			device_printf(sc->dev, "hq: KIQ: %d\n", err);
		else	/* read without kiq_sx (rdna2_gl2_flush_once) */
			atomic_store_rel_ptr((volatile uintptr_t *)&sc->kiq,
			    (uintptr_t)&hq_kiq);
	}
	sx_xunlock(&sc->kiq_sx);
	return (err);
}

/* Before the MEC halts (detach): the KIQ goes. */
void
rdna2_hq_kiq_stop(struct rdna2_softc *sc)
{
	if (sc->kiq == NULL)
		return;
	rdna2_hq_stop(sc, sc->kiq);
	rdna2_hq_free(sc->kiq);
	sc->kiq = NULL;
}
