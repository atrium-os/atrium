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

#include <vm/vm.h>
#include <vm/pmap.h>

#define HQ_ME			1
/* AMDGPU_NAVI10_DOORBELL_*: 64-bit doorbells, so dword index = 2 * n. */
#define DB_MEC_RING0		0x003
#define DB_USERQUEUE_END	0x08a
/* NBIO 7.2 RCC_DEV0_EPF0_0_RCC_DOORBELL_APER_EN, segment 2. */
#define NBIO72_DOORBELL_APER_EN	0x00c0
#define HQ_GART_BASE		0x00200000ull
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

static uint64_t
hq_gart(const struct rdna2_hq *q, u_int page)
{
	return (HQ_GART_BASE + q->slot * HQ_GART_STRIDE +
	    (uint64_t)page * PAGE_SIZE);
}

static volatile uint32_t *
hq_wb(const struct rdna2_hq *q)
{
	return (q->page[HQ_WB]);
}

/*
 * RLC safe mode (gfx_v10_0_set_safe_mode, GC 10.3): bounded at 100 ms.
 * The exit is waited for too (amdgpu's unset_safe_mode does not): until
 * the RLC has taken the message it can still write GRBM_GFX_CNTL, and a
 * queue programmed right after another queue's reset read back all zero
 * with the select gone to 0 (two clients at once, 2026-12-21).
 */
int
rdna2_rlc_safe_mode(struct rdna2_softc *sc, bool on)
{
	int us;

	gc1_w(sc, RLC_SAFE_MODE, on ? 0x3 : 0x1);	/* CMD | MESSAGE */
	for (us = 0; us < 100000; us++) {
		if ((gc1_r(sc, RLC_SAFE_MODE) & 1) == 0)
			return (0);
		DELAY(1);
	}
	return (ETIMEDOUT);
}

/*
 * Kill every wave of the queue's VM, in RLC safe mode with hq_mtx held
 * (amdgpu's gfx_v10 SQ_CMD kill, as RDNA4's amd_gfx12_sq_kill_vmid).
 * Dequeuing the HQD with DEQUEUE_RESET_WAVES alone stops the CP fetching
 * but left a spinning shader's waves running: GFX stayed at 2200 MHz and
 * 100% busy until the reset at detach (SMU metrics, 2026-12-21). It
 * kills other queues' waves in the same VM too; their work then fails by
 * the hang check, which is the VM's own doing.
 */
static void
sq_kill_vmid(struct rdna2_softc *sc, u_int vmid)
{
	if (vmid == 0 || vmid > 15)
		return;
	if ((sc->inject & RDNA2_INJECT_NO_KILL) != 0) {
		device_printf(sc->dev, "hq: inject: VMID %u's waves left\n",
		    vmid);
		return;
	}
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
hq_mark_bad(struct rdna2_softc *sc, struct rdna2_hq *q, const char *why)
{
	u_int slot = q->pipe + q->queue * RDNA2_HQ_PIPES;

	sc->hq_bad |= 1u << slot;
	device_printf(sc->dev, "hq: pipe %u queue %u %s; its slot is out of "
	    "use until a GPU reset (%u slots out)\n", q->pipe,
	    q->queue, why, (u_int)bitcount32(sc->hq_bad));
	rdna2_fe_kick(sc, 0);	/* the service task resets GFX */
}

static int	hq_create(struct rdna2_softc *, struct rdna2_hq *, u_int, u_int,
		    bool);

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
	gc_w(sc, CP_MEC_CNTL, CP_MEC_HALTS);
	if (sc->db_on)
		gc_w(sc, CP_PQ_STATUS, gc_r(sc, CP_PQ_STATUS) &
		    ~CP_PQ_STATUS_DOORBELL_ENABLE);
	sc->db_on = false;
	sc->mec_on = false;
}

/* gfx_v10_0_kiq_init_register, the MQD's values inline, ring empty. */
static int
hq_program_once(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	volatile uint32_t *wb = hq_wb(q);
	uint64_t ring = hq_gart(q, HQ_RING), eop = hq_gart(q, HQ_EOP);
	uint64_t mqd = hq_gart(q, HQ_MQD), wbg = hq_gart(q, HQ_WB);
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
		hq_mark_bad(sc, q, "would not drain before programming");
		return (err);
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
	gc_w(sc, CP_HQD_EOP_RPTR, EOP_RPTR_INIT_FETCHER);
	gc_w(sc, CP_HQD_ACTIVE, 1);
	v = gc_r(sc, CP_HQD_ACTIVE);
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

	for (tries = 1; ; tries++) {
		err = hq_program_once(sc, q);
		if (err != EIO || tries == 3)
			break;
		DELAY(1000);
	}
	if (tries > 1)
		device_printf(sc->dev, "hq: pipe %u queue %u: programmed in "
		    "%d tries (%d)\n", q->pipe, q->queue, tries, err);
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
	return (hq_create(sc, q, pipe, queue, false));
}

/*
 * The KIQ: pipe 0 queue 0, named to the RLC first (gfx_v10_0_kiq_setting).
 * It maps the graphics queue (rdna2_gq.c).
 */
int
rdna2_hq_create_kiq(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	return (hq_create(sc, q, 0, 0, true));
}

static int
hq_create(struct rdna2_softc *sc, struct rdna2_hq *q, u_int pipe,
    u_int queue, bool kiq)
{
	u_int i;
	int err;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2 || pipe >= RDNA2_HQ_PIPES ||
	    queue >= RDNA2_HQ_QUEUES)
		return (EINVAL);
	memset(q, 0, sizeof(*q));
	q->pipe = pipe;
	q->queue = queue;
	q->slot = pipe * RDNA2_HQ_QUEUES + queue;
	q->db = (DB_MEC_RING0 + q->slot) * 2;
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
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_enable(sc);
	if (kiq) {
		uint32_t v = gc1_r(sc, RLC_CP_SCHEDULERS) & 0xffffff00u;

		v |= (HQ_ME << 5) | (pipe << 3) | queue;
		gc1_w(sc, RLC_CP_SCHEDULERS, v);
		gc1_w(sc, RLC_CP_SCHEDULERS, v | 0x80);
	}
	err = hq_program(sc, q);
	if (err == 0) {
		q->live = true;
		sc->hq_live[q->slot] = q;
	}
	mtx_unlock(&sc->hq_mtx);
	return (err);
}

/*
 * Queue `n` dwords and a fence after them; *seq gets the fence's number.
 * ENOSPC when the ring has no room (the caller waits on an earlier fence).
 */
int
rdna2_hq_submit(struct rdna2_softc *sc, struct rdna2_hq *q,
    const uint32_t *dw, u_int n, uint32_t *seq)
{
	volatile uint32_t *wb = hq_wb(q);
	uint32_t *ring = q->page[HQ_RING];
	uint64_t fence = hq_gart(q, HQ_WB) + WB_FENCE;
	uint32_t f[8];
	u_int i, used;

	if (!q->live)
		return (EIO);	/* stopped, or lost to a GPU reset */
	used = (q->wptr - wb[WB_RPTR / 4]) & (HQ_RING_DW - 1);
	if (n > HQ_RING_DW / 2 || used + n + nitems(f) >= HQ_RING_DW)
		return (ENOSPC);
	/* hq_mtx: rdna2_hq_idle sees wptr, seq and polling agree. */
	mtx_lock(&sc->hq_mtx);
	for (i = 0; i < n; i++)
		ring[(q->wptr + i) & (HQ_RING_DW - 1)] = dw[i];
	q->seq++;
	f[0] = PACKET3(PACKET3_RELEASE_MEM, 6);
	f[1] = RELEASE_MEM_GCR | CACHE_FLUSH_AND_INV_TS_EVENT | (5u << 8);
	f[2] = RELEASE_MEM_DATA32 | RELEASE_MEM_INT_CONFIRM;
	f[3] = (uint32_t)fence;
	f[4] = (uint32_t)(fence >> 32);
	f[5] = q->seq;
	f[6] = 0;
	f[7] = 0;
	for (i = 0; i < nitems(f); i++)
		ring[(q->wptr + n + i) & (HQ_RING_DW - 1)] = f[i];
	q->wptr += n + nitems(f);
	wmb();
	/* gfx_v10_0_ring_set_wptr_compute: the doorbell, or polled memory. */
	wb[WB_WPTR / 4 + 1] = 0;
	wb[WB_WPTR / 4] = q->wptr;
	if (sc->db_on) {
		wmb();
		if ((sc->inject & RDNA2_INJECT_NO_DOORBELL) == 0)
			bus_write_8(sc->doorbell, (bus_size_t)q->db * 4,
			    q->wptr);
	} else
		rdna2_wptr_poll(sc, true);
	mtx_unlock(&sc->hq_mtx);
	*seq = q->seq;
	return (0);
}

/* Did a GPU reset drop submission `seq` (rdna2_hq_restore)? */
bool
rdna2_hq_dead(struct rdna2_softc *sc, struct rdna2_hq *q, uint32_t seq)
{
	bool dead;

	mtx_lock(&sc->hq_mtx);
	dead = q->dead && (int32_t)(seq - q->dead_lo) >= 0 &&
	    (int32_t)(q->dead_hi - seq) >= 0;
	mtx_unlock(&sc->hq_mtx);
	return (dead);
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
	sc->hq_bad = 0;
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((q = sc->hq_live[i]) == NULL)
			continue;
		fence = hq_wb(q)[WB_FENCE / 4];
		if ((int32_t)(q->seq - fence) > 0) {
			q->dead = true;
			q->dead_lo = fence + 1;
			q->dead_hi = q->seq;
		}
	}
	rdna2_mec_enable(sc);
	for (i = 0; i < nitems(sc->hq_live); i++) {
		if ((q = sc->hq_live[i]) == NULL)
			continue;
		if (hq_program(sc, q) != 0) {
			hq_mark_bad(sc, q, "would not take after the GPU reset");
			sc->hq_live[i] = NULL;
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
	return ((int32_t)(hq_wb(q)[WB_FENCE / 4] - seq) >= 0);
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
		if (sc->msi)
			tsleep(__DEVOLATILE(void *, &sc->ih_irqs), 0,
			    "rdna2hq", MAX(1, hz / 100));
		else {
			pause("rdna2hq", MAX(1, hz / 100));
			(void)rdna2_ih_drain(sc, "hq poll");
		}
	}
	return (0);
}

/*
 * Reset one queue: its waves killed, its HQD dequeued, then programmed
 * again, empty. Its unfinished fences never land; q->seq goes on.
 */
int
rdna2_hq_reset(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	int err, err2;

	if (!q->live)
		return (ENXIO);
	mtx_lock(&sc->hq_mtx);
	err = rdna2_rlc_safe_mode(sc, true);
	sq_kill_vmid(sc, q->vmid);
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	err2 = hqd_dequeue(sc, DEQUEUE_RESET_WAVES);
	grbm_select(sc, 0, 0, 0, 0);
	(void)rdna2_rlc_safe_mode(sc, false);
	if (err2 != 0)
		hq_mark_bad(sc, q, "would not reset");
	if (err == 0)
		err = err2;
	if (err == 0) {
		/* Fences up to now are void: mark them done, as failed. */
		hq_wb(q)[WB_FENCE / 4] = q->seq;
		err = hq_program(sc, q);
	}
	mtx_unlock(&sc->hq_mtx);
	q->resets++;
	return (err);
}

/* Stop a queue (draining, then resetting its waves if it will not). */
void
rdna2_hq_stop(struct rdna2_softc *sc, struct rdna2_hq *q)
{
	int err = 0;

	if (!q->live)
		return;
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	if (hqd_dequeue(sc, DEQUEUE_DRAIN) != 0) {
		(void)rdna2_rlc_safe_mode(sc, true);
		grbm_select(sc, 0, 0, 0, 0);
		sq_kill_vmid(sc, q->vmid);
		grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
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
	grbm_select(sc, 0, 0, 0, 0);
	if (err != 0)
		hq_mark_bad(sc, q, "would not stop");
	if (sc->hq_live[q->slot] == q)
		sc->hq_live[q->slot] = NULL;
	q->live = false;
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
		{ "ACTIVE", CP_HQD_ACTIVE }, { "PQ_RPTR", CP_HQD_PQ_RPTR },
		{ "PQ_WPTR", CP_HQD_PQ_WPTR_LO }, { "IB_RPTR", CP_HQD_IB_RPTR },
		{ "IB_CONTROL", CP_HQD_IB_CONTROL },
		{ "HQ_STATUS0", CP_HQD_HQ_STATUS0 },
		{ "EOP_RPTR", CP_HQD_EOP_RPTR }, { "EOP_WPTR", CP_HQD_EOP_WPTR },
		{ "EOP_EVENTS", CP_HQD_EOP_EVENTS }, { "ERROR", CP_HQD_ERROR },
		{ "DEQUEUE_STATUS", CP_HQD_DEQUEUE_STATUS },
	};
	volatile uint32_t *wb = hq_wb(q);
	uint32_t v[nitems(regs)];
	u_int i;

	if (!q->live)
		return;
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, HQ_ME, q->pipe, q->queue, 0);
	for (i = 0; i < nitems(regs); i++)
		v[i] = gc_r(sc, regs[i].r);
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);
	device_printf(sc->dev, "hq: pipe %u queue %u %s: wptr %u, rptr report "
	    "%u, fence %u of %u, resets %u\n", q->pipe, q->queue, why, q->wptr,
	    wb[WB_RPTR / 4], wb[WB_FENCE / 4], q->seq, q->resets);
	for (i = 0; i < nitems(regs); i++)
		device_printf(sc->dev, "hq:   CP_HQD_%s %#x\n", regs[i].n, v[i]);
}
