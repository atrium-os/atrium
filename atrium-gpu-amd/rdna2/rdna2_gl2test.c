/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * A GL2 self-test that does not rest on the page allocator (sysctl
 * dev.atrium_gpu_amd_rdna2.0.gl2_selftest=1, root): one page P moves from
 * VM A to VM B the way a freed page moves to its next owner, with the
 * driver's cache upkeep between (a GL2 flush, and the ACQUIRE_MEM before
 * every client IB), or without it under kenv hw.atrium_rdna2.inject=0x40.
 *
 *  stale-clean: the CPU writes P, A reads it and then waits forever, so
 *	its fence (which invalidates GL2) never runs; the queue is reset,
 *	the CPU zeroes P, P is mapped into B, B copies P out: any word not 0
 *	is a clean line GL2 kept from A.
 *  dirty: A fills P and then waits forever, so its RELEASE_MEM never
 *	runs; the queue is reset (waves killed, no GL2 write-back), the CPU
 *	zeroes P, P goes to B. B copies P out, reads RDNA2_GL2T_EVICT bytes
 *	of scratch (more than twice GL2) to push A's lines out, then the CPU
 *	reads P and B copies it out again: a word not 0 is A's dirty line
 *	written over the CPU's zeros, or read from GL2.
 *
 * With the upkeep every count must be 0. Without it, a count above 0 is
 * the negative control failing as it should. All 0 there is inconclusive
 * on its own: the GL2C request and miss counters around each of B's first
 * reads say which it was (a hit on zeros: the chip dropped or probed A's
 * lines; misses: they were gone before B read).
 *
 * The dirty case counts only if the CPU did not see A's fill after the
 * queue reset (the line was still dirty in GL2); the log says so. The
 * unmaps between owners flush the hubs' TLBs by MMIO (rdna2_vm_flush), not
 * through the KIQ, so they flush no GL2 lines of their own.
 *
 * Built only with RDNA2_SELFTEST=yes: it takes two VMIDs and 8 MiB,
 * evicts clients' lines and resets a queue while clients run.
 */
#include <sys/param.h>
#include <sys/systm.h>
#include <sys/bus.h>
#include <sys/kernel.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/mutex.h>
#include <sys/sx.h>
#include <sys/sysctl.h>

#include "rdna2.h"
#include "rdna2_gc.h"
#include "rdna2_fe.h"
#include "../tests/si_ops_gfx1036.h"

/* Bytes of scratch B reads to evict A's lines: GL2 is at most 4 MiB here. */
#define RDNA2_GL2T_EVICT	(8u << 20)
#define GL2T_IB_VA	0x100000ull
#define GL2T_CODE_VA	0x101000ull
#define GL2T_P_VA	0x200000ull
#define GL2T_Q_VA	0x201000ull
#define GL2T_R_VA	0x202000ull
#define GL2T_E_VA	0x1000000ull
#define GL2T_COPY	0u
#define GL2T_FILL	256u
#define GL2T_EVICT_CODE	512u
#define GL2T_WAIT_REG_MEM 0x3c

/*
 * GL2C performance counters (gfx103.json; dword offsets in GC segment 1):
 * counter 0 counts requests (PERF_SEL 0x3), counter 1 misses (0x2b, ac_spm.c
 * gfx103), per GL2C instance.
 */
#define GL2C_PERFCOUNTER0_LO	0x3380
#define GL2C_PERFCOUNTER1_LO	0x3382
#define GL2C_PERFCOUNTER0_SELECT 0x3b80
#define GL2C_PERFCOUNTER1_SELECT 0x3b82
#define CP_PERFMON_CNTL		0x3808
#define RLC_PERFMON_CLK_CNTL	0x3ce4
#define GL2C_SEL_REQ		0x3
#define GL2C_SEL_MISS		0x2b
#define PERFMON_RESET		0
#define PERFMON_START		1
#define PERFMON_STOP		2
#define PERFMON_SAMPLE_ENABLE	(1u << 10)
#define GL2T_GL2C_N		4	/* instances read (gfx1036 has at most 4) */

struct gl2t_pc {
	uint32_t req[GL2T_GL2C_N], miss[GL2T_GL2C_N];
};

static volatile u_int gl2t_running;

/* Counters reset and started on every GL2C instance. hq_mtx: GRBM_GFX_INDEX. */
static void
gl2t_pc_start(struct rdna2_softc *sc)
{
	mtx_lock(&sc->hq_mtx);
	gc1_w(sc, RLC_PERFMON_CLK_CNTL, 1);	/* PERFMON_CLOCK_STATE */
	gc1_w(sc, GRBM_GFX_INDEX, GRBM_GFX_INDEX_BCAST);
	gc1_w(sc, CP_PERFMON_CNTL, PERFMON_RESET);
	gc1_w(sc, GL2C_PERFCOUNTER0_SELECT, GL2C_SEL_REQ);
	gc1_w(sc, GL2C_PERFCOUNTER1_SELECT, GL2C_SEL_MISS);
	gc1_w(sc, CP_PERFMON_CNTL, PERFMON_START);
	mtx_unlock(&sc->hq_mtx);
}

static void
gl2t_pc_stop(struct rdna2_softc *sc, struct gl2t_pc *pc)
{
	u_int i;

	mtx_lock(&sc->hq_mtx);
	gc1_w(sc, CP_PERFMON_CNTL, PERFMON_STOP | PERFMON_SAMPLE_ENABLE);
	for (i = 0; i < GL2T_GL2C_N; i++) {
		/* SE and SA broadcast, instance i. */
		gc1_w(sc, GRBM_GFX_INDEX, (GRBM_GFX_INDEX_BCAST &
		    ~(1u << 30)) | i);
		pc->req[i] = gc1_r(sc, GL2C_PERFCOUNTER0_LO);
		pc->miss[i] = gc1_r(sc, GL2C_PERFCOUNTER1_LO);
	}
	gc1_w(sc, GRBM_GFX_INDEX, GRBM_GFX_INDEX_BCAST);
	gc1_w(sc, CP_PERFMON_CNTL, PERFMON_RESET);
	gc1_w(sc, RLC_PERFMON_CLK_CNTL, 0);
	mtx_unlock(&sc->hq_mtx);
}

static void
gl2t_pc_print(struct rdna2_softc *sc, const char *what,
    const struct gl2t_pc *pc)
{
	device_printf(sc->dev, "gl2 selftest: GL2C around %s: requests "
	    "%u %u %u %u, misses %u %u %u %u (per instance)\n", what,
	    pc->req[0], pc->req[1], pc->req[2], pc->req[3], pc->miss[0],
	    pc->miss[1], pc->miss[2], pc->miss[3]);
}

/*
 * The evict shader, llvm-mc -mcpu=gfx1036: workgroup s5 reads 256 bytes
 * of src (USER_DATA_0/1) at s5 * 256 and stores them over dst
 * (USER_DATA_2/3).
 *	v_lshlrev_b32 v1, 2, v0
 *	s_lshl_b32 s6, s5, 8
 *	v_add_nc_u32 v3, s6, v1
 *	global_load_dword v2, v3, s[0:1]
 *	s_waitcnt vmcnt(0)
 *	global_store_dword v1, v2, s[2:3]
 *	s_waitcnt_vscnt null, 0
 *	s_endpgm
 */
static const uint32_t gl2t_evict[] = {
	0x34020082, 0x8f068805, 0x4a060206, 0xdc308000, 0x02000003,
	0xbf8c3f70, 0xdc708000, 0x00020201, 0xbbfd0000, 0xbf810000,
};

struct gl2t_vm {
	void	*vm, *q, *ib, *code;
	u_int	vmid;
};

/* One dispatch (si_ops_gfx1036.h's IB without its ACQUIRE_MEM) at ib[*n]. */
static void
gl2t_dispatch(uint32_t *ib, u_int *n, uint32_t code_off, uint64_t src,
    uint64_t dst, uint32_t value, uint32_t groups)
{
	uint64_t prm[4] = { GL2T_CODE_VA + code_off, src, dst, value };
	uint32_t *d = ib + *n;
	u_int i;

	memcpy(d, siops10_ib + SIOPS10_ACQ_DW,
	    (SIOPS10_IB_DW - SIOPS10_ACQ_DW) * 4);
	for (i = 0; i < SIOPS10_NPATCH; i++)
		d[siops10_patch[i].dw - SIOPS10_ACQ_DW] =
		    (uint32_t)(prm[siops10_patch[i].which] >>
		    siops10_patch[i].shift);
	if (groups > 1) {
		d[15 - SIOPS10_ACQ_DW] |= 1u << 7;	/* RSRC2 TGID_X_EN */
		d[45 - SIOPS10_ACQ_DW] = groups;	/* DISPATCH_DIRECT X */
	}
	*n += SIOPS10_IB_DW - SIOPS10_ACQ_DW;
}

/* A WAIT_REG_MEM on P + 4092 for a value nothing writes: the IB never ends. */
static void
gl2t_hang(uint32_t *ib, u_int *n)
{
	ib[(*n)++] = PACKET3(GL2T_WAIT_REG_MEM, 5);
	ib[(*n)++] = 3u | (1u << 4);		/* equal, memory */
	ib[(*n)++] = (uint32_t)(GL2T_P_VA + 4092);
	ib[(*n)++] = (uint32_t)((GL2T_P_VA + 4092) >> 32);
	ib[(*n)++] = 0xdeadbeefu;
	ib[(*n)++] = 0xffffffffu;
	ib[(*n)++] = 4;
}

static int
gl2t_run(struct rdna2_softc *sc, struct gl2t_vm *v, u_int dw, bool wait)
{
	uint32_t seq;
	int err, i, st;

	if ((err = rdna2_fe_q_submit(sc, v->q, GL2T_IB_VA, dw, v->vmid,
	    &seq)) != 0)
		return (err);
	if (!wait)
		return (0);
	for (i = 0; i < 2000; i++) {
		st = rdna2_fe_q_state(sc, v->q, seq);
		if (st == RDNA2_FE_CQ_DONE)
			return (0);
		if (st == RDNA2_FE_CQ_DEAD)
			return (EIO);
		pause("rdna2gt", 1);
	}
	return (ETIMEDOUT);
}

static u_int
gl2t_equal(const uint32_t *p, uint32_t v)
{
	u_int i, n = 0;

	for (i = 0; i < SIOPS10_N; i++)
		n += p[i] == v;
	return (n);
}

static u_int
gl2t_nonzero(const uint32_t *p)
{
	u_int i, n = 0;

	for (i = 0; i < SIOPS10_N; i++)
		n += p[i] != 0;
	return (n);
}

static void
gl2t_close(struct rdna2_softc *sc, struct gl2t_vm *v)
{
	if (v->q != NULL)
		rdna2_fe_q_free(sc, v->q);
	if (v->vm != NULL) {
		(void)rdna2_fe_vm_map_bo(sc, v->vm, GL2T_IB_VA, NULL, 2, 0);
		rdna2_fe_vm_free(sc, v->vm);
	}
	if (v->ib != NULL)
		rdna2_fe_bo_free(v->ib);
	if (v->code != NULL)
		rdna2_fe_bo_free(v->code);
}

static int
gl2t_open(struct rdna2_softc *sc, struct gl2t_vm *v)
{
	uint8_t *code;
	int err;

	memset(v, 0, sizeof(*v));
	if ((v->vm = rdna2_fe_vm_new(sc, &err)) == NULL)
		return (err);
	v->vmid = rdna2_fe_vm_vmid(v->vm);
	if ((v->ib = rdna2_fe_bo_new(sc, 1)) == NULL ||
	    (v->code = rdna2_fe_bo_new(sc, 1)) == NULL)
		return (ENOMEM);
	code = rdna2_fe_bo_kva(v->code, 0);
	memcpy(code + GL2T_COPY, siops10_copy, sizeof(siops10_copy));
	memcpy(code + GL2T_FILL, siops10_fill, sizeof(siops10_fill));
	memcpy(code + GL2T_EVICT_CODE, gl2t_evict, sizeof(gl2t_evict));
	wmb();
	if ((err = rdna2_fe_vm_map_bo(sc, v->vm, GL2T_IB_VA, v->ib, 1,
	    RDNA2_VM_R | RDNA2_VM_X)) != 0 ||
	    (err = rdna2_fe_vm_map_bo(sc, v->vm, GL2T_CODE_VA, v->code, 1,
	    RDNA2_VM_R | RDNA2_VM_X)) != 0)
		return (err);
	if ((v->q = rdna2_fe_q_new(sc, false, v->vmid, 0,
	    RDNA2_NO_UID, RDNA2_FE_EXCL_NODE, 0, &err)) == NULL)
		return (err);
	return (0);
}

/* The driver's upkeep as P changes owner: unmap, then a GL2 flush. */
static int
gl2t_move(struct rdna2_softc *sc, struct gl2t_vm *from, struct gl2t_vm *to,
    void *p, uint64_t prot)
{
	int err;

	(void)rdna2_fe_vm_map_bo(sc, from->vm, GL2T_P_VA, NULL, 1, 0);
	if ((sc->inject & RDNA2_INJECT_NO_CACHE) == 0 &&
	    (err = rdna2_fe_gl2_sync(sc)) != 0)
		return (err);
	return (rdna2_fe_vm_map_bo(sc, to->vm, GL2T_P_VA, p, 1, prot));
}

static int	gl2t_body(struct rdna2_softc *sc);

/*
 * Held for the whole test: reset_sx shared (no recovery under it) and GFX
 * on; one run at a time. EBUSY if a run is going, EAGAIN if a GPU reset
 * happened during it (the queue reset escalated: the result means nothing).
 */
int
rdna2_gl2_selftest(struct rdna2_softc *sc)
{
	u_int r0;
	int err;

	if (!atomic_cmpset_int(&gl2t_running, 0, 1))
		return (EBUSY);
	sx_slock(&sc->reset_sx);
	rdna2_gfx_get(sc);
	r0 = sc->gpu_resets;
	err = sc->gpu_dead ? EIO : gl2t_body(sc);
	if (err == 0 || err == EIO) {
		if (sc->gpu_resets != r0) {
			device_printf(sc->dev, "gl2 selftest: a GPU reset ran "
			    "during it: no result\n");
			err = EAGAIN;
		}
	}
	rdna2_gfx_put(sc);
	sx_sunlock(&sc->reset_sx);
	atomic_store_rel_int(&gl2t_running, 0);
	return (err);
}

static int
gl2t_body(struct rdna2_softc *sc)
{
	struct gl2t_vm a, b;
	struct gl2t_pc pc1, pc2;
	void *p = NULL, *qr = NULL, *e = NULL;
	uint32_t *pk, *ib, *q;
	u_int n, stale = 0, landed = 0, first = 0, mem = 0, second = 0,
	    killed_seen = 0, early_seen = 0, epages = RDNA2_GL2T_EVICT / PAGE_SIZE;
	const uint32_t m1 = 0x5a1e0001, m2 = 0xd1e70002;
	bool off = (sc->inject & RDNA2_INJECT_NO_CACHE) != 0;
	int err;

	memset(&b, 0, sizeof(b));
	if ((err = gl2t_open(sc, &a)) != 0 || (err = gl2t_open(sc, &b)) != 0)
		goto out;
	/* P; Q (copy out) and R (evict out) in B; E, B's scratch. */
	if ((p = rdna2_fe_bo_new(sc, 1)) == NULL ||
	    (qr = rdna2_fe_bo_new(sc, 2)) == NULL ||
	    (e = rdna2_fe_bo_new(sc, epages)) == NULL) {
		err = ENOMEM;
		goto out;
	}
	if ((err = rdna2_fe_vm_map_bo(sc, b.vm, GL2T_Q_VA, qr, 2,
	    RDNA2_VM_R | RDNA2_VM_W)) != 0 ||
	    (err = rdna2_fe_vm_map_bo(sc, b.vm, GL2T_E_VA, e, epages,
	    RDNA2_VM_R)) != 0 ||
	    (err = rdna2_fe_vm_map_bo(sc, a.vm, GL2T_P_VA, p, 1,
	    RDNA2_VM_R | RDNA2_VM_W)) != 0)
		goto out;
	pk = rdna2_fe_bo_kva(p, 0);
	q = rdna2_fe_bo_kva(qr, 0);

	/*
	 * stale-clean: the CPU writes m1 to P; A reads it (into P + 2048, so
	 * its lines are clean in GL2) and then waits forever, so its fence,
	 * which would write back and invalidate GL2, never runs; its queue
	 * is reset. A completed IB can leave no lines behind: every fence
	 * invalidates GL2 (RELEASE_MEM_GCR, as amdgpu's).
	 */
	for (n = 0; n < PAGE_SIZE / 4; n++)
		pk[n] = m1;
	wmb();
	ib = rdna2_fe_bo_kva(a.ib, 0);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_COPY, GL2T_P_VA, GL2T_P_VA + 2048, 0, 1);
	gl2t_hang(ib, &n);
	wmb();
	if ((err = gl2t_run(sc, &a, n, false)) != 0)
		goto out;
	pause("rdna2gt", MAX(1, hz / 20));
	landed = gl2t_equal(pk + 512, m1);
	if ((err = rdna2_fe_q_reset(sc, a.q)) != 0)
		goto out;
	memset(pk, 0, PAGE_SIZE);
	wmb();
	if ((err = gl2t_move(sc, &a, &b, p, RDNA2_VM_R)) != 0)
		goto out;
	ib = rdna2_fe_bo_kva(b.ib, 0);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_COPY, GL2T_P_VA, GL2T_Q_VA, 0, 1);
	memset(q, 0, PAGE_SIZE);
	wmb();
	gl2t_pc_start(sc);
	err = gl2t_run(sc, &b, n, true);
	gl2t_pc_stop(sc, &pc1);
	if (err != 0)
		goto out;
	stale = gl2t_nonzero(q);
	gl2t_pc_print(sc, "B's stale-clean read", &pc1);

	/* dirty: A's fill, then a wait that never ends; the queue reset. */
	if ((err = gl2t_move(sc, &b, &a, p, RDNA2_VM_R | RDNA2_VM_W)) != 0)
		goto out;
	ib = rdna2_fe_bo_kva(a.ib, 0);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_FILL, 0, GL2T_P_VA, m2, 1);
	gl2t_hang(ib, &n);
	wmb();
	if ((err = gl2t_run(sc, &a, n, false)) != 0)
		goto out;
	pause("rdna2gt", MAX(1, hz / 20));
	early_seen = gl2t_equal(pk, m2);
	if ((err = rdna2_fe_q_reset(sc, a.q)) != 0)
		goto out;
	killed_seen = gl2t_equal(pk, m2);
	memset(pk, 0, PAGE_SIZE);
	wmb();
	if ((err = gl2t_move(sc, &a, &b, p, RDNA2_VM_R)) != 0)
		goto out;
	ib = rdna2_fe_bo_kva(b.ib, 0);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_COPY, GL2T_P_VA, GL2T_Q_VA, 0, 1);
	memset(q, 0, PAGE_SIZE);
	wmb();
	gl2t_pc_start(sc);
	err = gl2t_run(sc, &b, n, true);
	gl2t_pc_stop(sc, &pc2);
	if (err != 0)
		goto out;
	first = gl2t_nonzero(q);
	gl2t_pc_print(sc, "B's first dirty-case read", &pc2);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_EVICT_CODE, GL2T_E_VA, GL2T_R_VA, 0,
	    RDNA2_GL2T_EVICT / 256);
	wmb();
	if ((err = gl2t_run(sc, &b, n, true)) != 0)
		goto out;
	mem = gl2t_nonzero(pk);
	n = 0;
	gl2t_dispatch(ib, &n, GL2T_COPY, GL2T_P_VA, GL2T_Q_VA, 0, 1);
	memset(q, 0, PAGE_SIZE);
	wmb();
	if ((err = gl2t_run(sc, &b, n, true)) != 0)
		goto out;
	second = gl2t_nonzero(q);
out:
	device_printf(sc->dev, "gl2 selftest (upkeep %s): error %d; "
	    "stale-clean: A's read copied %u/64, B read %u/64 not 0; dirty: "
	    "the CPU saw %u/64 of the fill before the queue reset and %u/64 "
	    "after (dirty case exercised: %s), B's first read %u/64 not 0, "
	    "after %u MiB of eviction memory %u/64 and B's read %u/64\n",
	    off ? "OFF (inject 0x40)" : "on", err, landed, stale, early_seen,
	    killed_seen, killed_seen == 0 ? "yes" : "NO, written back",
	    first, RDNA2_GL2T_EVICT >> 20, mem, second);
	if (a.vm != NULL)
		(void)rdna2_fe_vm_map_bo(sc, a.vm, GL2T_P_VA, NULL, 1, 0);
	gl2t_close(sc, &a);
	if (b.vm != NULL)
		(void)rdna2_fe_vm_map_bo(sc, b.vm, GL2T_P_VA, NULL, 1, 0);
	if (b.vm != NULL && qr != NULL)
		(void)rdna2_fe_vm_map_bo(sc, b.vm, GL2T_Q_VA, NULL, 2, 0);
	if (b.vm != NULL && e != NULL)
		(void)rdna2_fe_vm_map_bo(sc, b.vm, GL2T_E_VA, NULL, epages, 0);
	gl2t_close(sc, &b);
	if (p != NULL)
		rdna2_fe_bo_free(p);
	if (qr != NULL)
		rdna2_fe_bo_free(qr);
	if (e != NULL)
		rdna2_fe_bo_free(e);
	if (err != 0)
		return (err);
	return (stale + first + mem + second != 0 ? EIO : 0);
}
