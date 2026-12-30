/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_switch.c — what the graphics front end keeps from one IB to the next,
 * put back to a known state before another owner's first job on the shared
 * graphics ring (docs/design/rdna2-shared-gfx-queue.md §3, §9.8). The cleaner
 * (rdna2_clean.c) sees to the shader cores; this is registers and CP state.
 *
 * One kernel IB in VMID 0, built at attach in GART pages no client can reach:
 *   1. the clear-state buffer, as when the ring is made: CONTEXT_CONTROL,
 *      every context register, CLEAR_STATE;
 *   2. the SH and uconfig registers a client's IB can set: zero, with every
 *      CU enabled. The ranges are those Mesa shadows for GFX10.3
 *      (ac_shadowed_regs.c, MIT), so what a client may count on being kept,
 *      with the two REQ_CTRL and COMPUTE_REQ_CTRL it leaves out and the
 *      scratch registers, which one owner could leave for the next to read;
 *   3. CP state: predication, index and indirect bases, the instance count,
 *      streamout and pipeline statistics.
 * It relies on nothing an earlier job or a GFXOFF exit left.
 *
 * Before it on the ring, and in every new ring's preamble (turns or not), goes
 * an IB for the constant engine that zeroes that engine's RAM (rdna2_ce_put):
 * a client's IB can write and read it, and it outlives the IB.
 *
 * Not here: VGT_PRIMITIVE_TYPE and VGT_INDEX_TYPE, which take a packet of
 * their own and every draw needs set; the performance counters, which the
 * handover stops (rdna2_clean.c), for compute queues too.
 *
 * It is a submission of its own on the ring, before the job it is for. That
 * job's hang check bounds it; the GPU reset is charged to the client whose work
 * the ring ran before, since only what that left can hang it (switch_hangs).
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>

#define SWITCH_GART		0x00630000ull
#define SWITCH_BYTES		(2 * PAGE_SIZE)
#define SWITCH_DW		(SWITCH_BYTES / 4)

#define PACKET3_INDEX_BUFFER_SIZE 0x13
#define PACKET3_SET_PREDICATION	0x20
#define PACKET3_INDEX_BASE	0x26
#define PACKET3_NUM_INSTANCES	0x2f
#define PACKET3_EVENT_WRITE	0x46
#define PACKET3_SET_CONTEXT_REG	0x69
#define PACKET3_SET_UCONFIG_REG	0x79
#define PACKET3_SET_SH_REG_INDEX 0x9b
#define SET_UCONFIG_REG_START	0xc000		/* absolute dword offset */
#define SH_INDEX_CU_MASK	(3u << 28)	/* and with the kernel's mask */
#define INDIRECT_BASE		1		/* SET_BASE's index */
#define PIPELINESTAT_STOP	26
#define VGT_STRMOUT_CONFIG	0x02e5		/* context; BUFFER_CONFIG next */

/*
 * The constant engine's RAM, the whole 64 KiB this chip reports, written in
 * packets of 2 KiB.
 */
#define CE_GART			0x00640000ull
#define CE_RAM_BYTES		0x10000u
#define CE_CHUNK_DW		512u
#define CE_CHUNKS		(CE_RAM_BYTES / 4 / CE_CHUNK_DW)
#define CE_IB_DW		(CE_CHUNKS * (2 + CE_CHUNK_DW))
#define CE_BYTES		roundup2(CE_IB_DW * 4, PAGE_SIZE)
#define PACKET3_WRITE_CONST_RAM	0x81
CTASSERT(CE_IB_DW % 8 == 0);

struct sw_range {
	uint16_t	reg, n;
};

/* gc_10_3_0_offset.h, segment 0: the graphics stages'. */
static const struct sw_range sw_sh[] = {
	{ 0x19a6, 1 },		/* SPI_SHADER_PGM_CHKSUM_PS */
	{ 0x19a8, 36 },		/* PGM_LO_PS .. USER_DATA_PS_31 */
	{ 0x19d0, 1 },		/* REQ_CTRL_PS */
	{ 0x19d2, 4 },		/* USER_ACCUM_PS_0..3 */
	{ 0x19e5, 1 },		/* PGM_CHKSUM_VS */
	{ 0x19e7, 37 },		/* LATE_ALLOC_VS .. USER_DATA_VS_31 */
	{ 0x1a10, 1 },		/* REQ_CTRL_VS */
	{ 0x1a12, 4 },		/* USER_ACCUM_VS_0..3 */
	{ 0x1a20, 1 },		/* PGM_CHKSUM_GS */
	{ 0x1a22, 2 },		/* USER_DATA_ADDR_GS */
	{ 0x1a28, 36 },		/* PGM_LO_GS .. USER_DATA_GS_31 */
	{ 0x1a50, 1 },		/* REQ_CTRL_ESGS */
	{ 0x1a52, 4 },		/* USER_ACCUM_ESGS_0..3 */
	{ 0x1a68, 2 },		/* PGM_LO_ES, HI */
	{ 0x1aa0, 1 },		/* PGM_CHKSUM_HS */
	{ 0x1aa2, 2 },		/* USER_DATA_ADDR_HS */
	{ 0x1aa8, 36 },		/* PGM_LO_HS .. USER_DATA_HS_31 */
	{ 0x1ad0, 1 },		/* REQ_CTRL_LSHS */
	{ 0x1ad2, 4 },		/* USER_ACCUM_LSHS_0..3 */
	{ 0x1ae8, 2 },		/* PGM_LO_LS, HI */
};

/* Segment 0: compute on the graphics pipe. */
static const struct sw_range sw_cs[] = {
	{ 0x1ba4, 6 },		/* COMPUTE_START_X .. NUM_THREAD_Z */
	{ 0x1bab, 3 },		/* PERFCOUNT_ENABLE, PGM_LO, HI */
	{ 0x1bb2, 2 },		/* PGM_RSRC1, 2 */
	{ 0x1bb5, 1 },		/* RESOURCE_LIMITS */
	{ 0x1bb8, 1 },		/* TMPRING_SIZE */
	{ 0x1bbe, 1 },		/* THREAD_TRACE_ENABLE */
	{ 0x1bc2, 1 },		/* REQ_CTRL */
	{ 0x1bc4, 5 },		/* USER_ACCUM_0..3, PGM_RSRC3 */
	{ 0x1bca, 1 },		/* SHADER_CHKSUM */
	{ 0x1be0, 16 },		/* USER_DATA_0..15 */
	{ 0x1c1d, 1 },		/* DISPATCH_TUNNEL */
};

/* Segment 1. */
static const struct sw_range sw_uconfig[] = {
	{ 0x203f, 9 },		/* CP_STRMOUT_CNTL, SCRATCH_REG0..7 */
	{ 0x2241, 1 },		/* VGT_GSVS_RING_SIZE_UMD */
	{ 0x2249, 3 },		/* GE_MIN_VTX_INDX, INDX_OFFSET, IB_RESET_EN */
	{ 0x224d, 4 },		/* VGT_NUM_INSTANCES .. TF_MEMORY_BASE_UMD */
	{ 0x225a, 10 },		/* VGT_INSTANCE_BASE_ID .. 0x2263 */
	{ 0x2380, 2 },		/* TA_CS_BC_BASE_ADDR, HI */
};
#define GE_MAX_VTX_INDX		0x2259
#define CP_COHER_START_DELAY	0x207b		/* 0x20: Mesa's for GFX10 */

/* CU enables, and no wave limit: as Mesa's preamble and our executor's. */
static const struct { uint16_t reg; uint32_t v; } sw_cu[] = {
	{ 0x19a1, 0xffff },			/* PGM_RSRC4_PS */
	{ 0x19a7, 0xffff | 0x3fu << 16 },	/* PGM_RSRC3_PS */
	{ 0x19e1, 0xffff },			/* PGM_RSRC4_VS */
	{ 0x19e6, 0xffff | 0x3fu << 16 },	/* PGM_RSRC3_VS */
	{ 0x1a21, 0xffff },			/* PGM_RSRC4_GS */
	{ 0x1a27, 0xffff | 0x3fu << 16 },	/* PGM_RSRC3_GS */
	{ 0x1aa1, 0xffff },			/* PGM_RSRC4_HS */
	{ 0x1aa7, 0x3f | 0xffffu << 16 },	/* PGM_RSRC3_HS */
};
/* COMPUTE_STATIC_THREAD_MGMT_SE0, 1 and SE2, 3. */
static const uint16_t sw_cs_cu[] = { 0x1bb6, 0x1bb9 };

struct sw_ib {
	uint32_t	*w;
	u_int		n;
	bool		over;	/* a write did not fit: the IB is not used */
};

static void
sw_put(struct sw_ib *ib, uint32_t v)
{
	if (ib->n < SWITCH_DW)
		ib->w[ib->n++] = v;
	else
		ib->over = true;
}

/* `n` registers from the packet's own offset `at`, all `v`. */
static void
sw_regs(struct sw_ib *ib, uint32_t hdr, uint32_t at, uint32_t v, u_int n)
{
	sw_put(ib, hdr | PACKET3(0, n));
	sw_put(ib, at);
	while (n-- > 0)
		sw_put(ib, v);
}

static void
sw_registers(struct rdna2_softc *sc, struct sw_ib *ib)
{
	const uint32_t sh = sc->ip.gc.base[0] - SET_SH_REG_START;
	const uint32_t uc = sc->ip.gc.base[1] - SET_UCONFIG_REG_START;
	const uint32_t cs = PACKET3(PACKET3_SET_SH_REG, 0) |
	    PACKET3_SHADER_COMPUTE;
	u_int i;

	for (i = 0; i < nitems(sw_sh); i++)
		sw_regs(ib, PACKET3(PACKET3_SET_SH_REG, 0), sh + sw_sh[i].reg,
		    0, sw_sh[i].n);
	for (i = 0; i < nitems(sw_cu); i++)
		sw_regs(ib, PACKET3(PACKET3_SET_SH_REG_INDEX, 0),
		    (sh + sw_cu[i].reg) | SH_INDEX_CU_MASK, sw_cu[i].v, 1);
	for (i = 0; i < nitems(sw_cs); i++)
		sw_regs(ib, cs, sh + sw_cs[i].reg, 0, sw_cs[i].n);
	for (i = 0; i < nitems(sw_cs_cu); i++)
		sw_regs(ib, cs, sh + sw_cs_cu[i], ~0u, 2);
	for (i = 0; i < nitems(sw_uconfig); i++)
		sw_regs(ib, PACKET3(PACKET3_SET_UCONFIG_REG, 0),
		    uc + sw_uconfig[i].reg, 0, sw_uconfig[i].n);
	sw_regs(ib, PACKET3(PACKET3_SET_UCONFIG_REG, 0), uc + GE_MAX_VTX_INDX,
	    ~0u, 1);
	sw_regs(ib, PACKET3(PACKET3_SET_UCONFIG_REG, 0),
	    uc + CP_COHER_START_DELAY, 0x20, 1);
}

/* After the registers: NUM_INSTANCES writes one of them. */
static void
sw_cp_state(struct sw_ib *ib)
{
	sw_put(ib, PACKET3(PACKET3_SET_PREDICATION, 2));	/* op 0: none */
	sw_put(ib, 0);
	sw_put(ib, 0);
	sw_put(ib, 0);
	/* The indirect base, for draws and for dispatches. */
	sw_regs(ib, PACKET3(PACKET3_SET_BASE, 0), INDIRECT_BASE, 0, 2);
	sw_regs(ib, PACKET3(PACKET3_SET_BASE, 0) | PACKET3_SHADER_COMPUTE,
	    INDIRECT_BASE, 0, 2);
	sw_put(ib, PACKET3(PACKET3_INDEX_BASE, 1));
	sw_put(ib, 0);
	sw_put(ib, 0);
	sw_put(ib, PACKET3(PACKET3_INDEX_BUFFER_SIZE, 0));
	sw_put(ib, 0);
	sw_put(ib, PACKET3(PACKET3_NUM_INSTANCES, 0));
	sw_put(ib, 1);
	sw_regs(ib, PACKET3(PACKET3_SET_CONTEXT_REG, 0), VGT_STRMOUT_CONFIG,
	    0, 2);
	sw_put(ib, PACKET3(PACKET3_EVENT_WRITE, 0));
	sw_put(ib, PIPELINESTAT_STOP);
}

/*
 * Build it, at attach, before any client node exists. On an error there is
 * no sequence (switch_dw 0), and no virtual graphics queue is made. The pages
 * are kept until detach (rdna2_switch_free).
 */
int
rdna2_switch_prepare(struct rdna2_softc *sc)
{
	struct sw_ib ib = { 0 };
	u_int i;
	int err = 0;

	KASSERT(sc->switch_page == NULL, ("rdna2: the switch made twice"));
	if (sc->ip.gc.nbase < 2)
		return (EINVAL);
	sc->switch_page = contigmalloc(SWITCH_BYTES, M_DEVBUF,
	    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	ib.w = sc->switch_page;
	if ((sc->turn_test & RDNA2_TURN_TEST_SW_CONTEXT) == 0) {
		ib.n = rdna2_csb_copy(ib.w, SWITCH_DW);
		ib.over = ib.n == 0;
	}
	if ((sc->turn_test & RDNA2_TURN_TEST_SW_REGS) == 0)
		sw_registers(sc, &ib);
	if ((sc->turn_test & RDNA2_TURN_TEST_SW_CP) == 0)
		sw_cp_state(&ib);
	if (ib.n == 0)		/* the tests left every part out */
		sw_put(&ib, PACKET3(PACKET3_NOP, 0x3fff));
	wmb();
	if (ib.over)
		err = ENOSPC;
	for (i = 0; i < SWITCH_BYTES / PAGE_SIZE && err == 0; i++)
		err = rdna2_gart_map(sc, SWITCH_GART + i * PAGE_SIZE,
		    vtophys((char *)sc->switch_page + i * PAGE_SIZE));
	if (err == 0)
		err = rdna2_gart_flush(sc);
	if (err != 0) {
		device_printf(sc->dev, "switch: the sequence was not made (%d): "
		    "no shared graphics queues\n", err);
		return (err);
	}
	sc->switch_dw = ib.n;
	return (0);
}

/*
 * The constant engine's IB, made with the first graphics queue (at attach),
 * before its preamble, and kept until detach. An error: no graphics queue.
 */
int
rdna2_ce_prepare(struct rdna2_softc *sc)
{
	uint32_t *w;
	u_int i;
	int err = 0;

	if (sc->ce_dw != 0)
		return (0);
	if (sc->ce_page == NULL)
		sc->ce_page = contigmalloc(CE_BYTES, M_DEVBUF,
		    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	w = sc->ce_page;
	for (i = 0; i < CE_CHUNKS; i++, w += 2 + CE_CHUNK_DW) {
		w[0] = PACKET3(PACKET3_WRITE_CONST_RAM, CE_CHUNK_DW);
		w[1] = i * CE_CHUNK_DW * 4;	/* the values are 0 */
	}
	wmb();
	for (i = 0; i < CE_BYTES / PAGE_SIZE && err == 0; i++)
		err = rdna2_gart_map(sc, CE_GART + i * PAGE_SIZE,
		    vtophys((char *)sc->ce_page + i * PAGE_SIZE));
	if (err == 0)
		err = rdna2_gart_flush(sc);
	if (err != 0) {
		device_printf(sc->dev, "switch: the constant engine's IB was "
		    "not mapped (%d)\n", err);
		return (err);
	}
	sc->ce_dw = CE_IB_DW;
	return (0);
}

/*
 * The packet that runs it, into `p`: 4 dwords, or none for the control. The
 * engine reads the ring in order and by itself, so it is after every IB of the
 * owner before and before every IB of the next; no wait for the ME is needed.
 */
u_int
rdna2_ce_put(struct rdna2_softc *sc, uint32_t *p)
{
	if ((sc->turn_test & RDNA2_TURN_TEST_CE) != 0)
		return (0);
	p[0] = PACKET3(PACKET3_INDIRECT_BUFFER_CNST, 2);
	p[1] = (uint32_t)CE_GART;
	p[2] = 0;
	p[3] = sc->ce_dw;		/* VMID 0 */
	return (4);
}

/* After bus mastering is off. */
void
rdna2_switch_free(struct rdna2_softc *sc)
{
	sc->switch_dw = 0;
	if (sc->switch_page != NULL)
		contigfree(sc->switch_page, SWITCH_BYTES, M_DEVBUF);
	sc->switch_page = NULL;
	sc->ce_dw = 0;
	if (sc->ce_page != NULL)
		contigfree(sc->ce_page, CE_BYTES, M_DEVBUF);
	sc->ce_page = NULL;
}

/*
 * Before a job of virtual queue `q` is written: the sequence, unless the ring's
 * state is already `q`'s owner's (gq_valid: no handover, GPU reset or new ring
 * since its last job). An error, and the job must not be written. If the job
 * then does not fit, the state stands for the owner's next try (of the same
 * client, or of its owner's: the charge is the same account's). hq_mtx held.
 */
int
rdna2_switch_put(struct rdna2_softc *sc, const struct rdna2_hq *q)
{
	struct rdna2_hq_own *o;
	uint32_t p[4 + 7 + 4], seq;
	u_int n = 0;
	bool hang = false;
	int err;

	mtx_assert(&sc->hq_mtx, MA_OWNED);
	if (sc->gq_valid && sc->gq_kind == q->owner_kind &&
	    sc->gq_state_owner == q->owner)
		return (0);
	if (sc->switch_dw == 0 || sc->ce_dw == 0)
		return (EIO);
	n = rdna2_ce_put(sc, p);
	if ((sc->turn_test & RDNA2_TURN_TEST_SW_HANG) != 0 &&
	    sc->gq_blame != 0 && sc->switch_dw < SWITCH_DW) {
		/* The page's last word is 0 for good: wait for it to be 1. */
		hang = true;
		p[n++] = PACKET3(PACKET3_WAIT_REG_MEM, 5);
		p[n++] = 3u | 1u << 4;		/* ==, memory, ME */
		p[n++] = (uint32_t)(SWITCH_GART + SWITCH_BYTES - 4);
		p[n++] = 0;
		p[n++] = 1;
		p[n++] = ~0u;
		p[n++] = 4;
	}
	(void)rdna2_pkt_ib(p + n, SWITCH_GART, sc->switch_dw, 0);
	p[n + 3] &= ~INDIRECT_BUFFER_VALID;	/* the ME's has none */
	if ((err = rdna2_hq_submit_locked(sc, q->ring, p, n + 4, &seq,
	    NULL)) != 0)
		return (err);
	if (hang) {
		sc->turn_test &= ~RDNA2_TURN_TEST_SW_HANG;
		device_printf(sc->dev, "switch: turns_test: this one hangs\n");
	}
	if (q->ring->own != NULL) {
		o = &q->ring->own[q->ring->seq % RDNA2_HQ_OWN];
		o->blame = sc->gq_blame;
		o->uid = sc->gq_blame_uid;
		o->sw = true;
	}
	sc->gq_blame = q->blame;	/* its job is next */
	sc->gq_blame_uid = q->blame_uid;
	sc->gq_valid = true;
	sc->gq_kind = q->owner_kind;
	sc->gq_state_owner = q->owner;
	sc->switches++;
	return (0);
}

/* CP_ME_CNTL, for sysctl me_cntl: does the constant engine run? GFX is on. */
uint32_t
rdna2_me_cntl(struct rdna2_softc *sc)
{
	return (gc_r(sc, CP_ME_CNTL));
}
