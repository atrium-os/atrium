/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * rdna2_cp.c — the first work on the RDNA2 iGPU's command processor, as the
 * stage 3-4 checks (docs/spec/atrium-gpu-amd-rdna2.md): one MEC compute queue
 * set up by registers the way amdgpu sets up its KIQ (gfx_v10_0.c, MIT),
 * in GART pages, running three WRITE_DATA packets:
 *
 *   1. to a mapped GART page    -> the value lands in system memory;
 *   2. to an unmapped GART page -> GCVM reports a write fault for VMID 0 at
 *                                  that page, and IH carries it;
 *   3. two more to the mapped page -> with the fault left out
 *                                  (hw.atrium_rdna2.cp_fault=0, the
 *                                  control) both land; after a fault the
 *                                  queue drops them.
 *
 * In the control run, level 3 adds a RELEASE_MEM fence that raises CP_EOP
 * through IH, and level 4 a shader dispatch ahead of it (cs_store_ids).
 *
 * The legacy gfx ring (CP_RB0) is not used: with PSP-loaded firmware its
 * PFP idles and never takes a CP_RB0_WPTR write (spec §5, stage 3).
 * Offsets are gc_10_3_0_offset.h's (segment 0 unless noted); packet
 * encodings are nvd.h's.
 */
#include "rdna2.h"
#include "rdna2_gc.h"

#include <vm/vm.h>
#include <vm/pmap.h>


/* gfx_v10_0_ring_emit_fence's cache actions (nvd.h). */
#define CP_FENCE		0x100		/* in the data page */
#define CP_FENCE_SEQ		0x00001234
#define CP_FENCE_A		0x104		/* VM A's own, in the fault run */
#define CP_FENCE_A_SEQ		0x00001235

/*
 * Stage 4's dispatch: one group of 64 wave32 threads, each storing
 * 0x600d0000 + its id to out[id]. User SGPRs s[0:1] = out; v0 = thread id.
 * Hand-assembled for gfx1036, encodings checked with llvm-mc -mcpu=gfx1036:
 *   v_lshlrev_b32 v1, 2, v0
 *   v_add_nc_u32 v2, 0x600d0000, v0
 *   global_store_dword v1, v2, s[0:1]
 *   s_waitcnt_vscnt null, 0x0
 *   s_endpgm
 */
static const uint32_t cs_store_ids[] = {
	0x34020082, 0x4a0400ff, 0x600d0000, 0xdc708000, 0x00000201,
	0xbbfd0000, 0xbf810000,
};
#define CS_THREADS		64
#define CS_OUT_BASE		0x600d0000
#define CP_CODE_GART		0x00104000ull	/* 256-byte aligned */
#define CP_OUT_GART		0x00105000ull

/* gc_10_3_0_offset.h, segment 0. */
#define COMPUTE_START_X		0x1ba4
#define COMPUTE_NUM_THREAD_X	0x1ba7
#define COMPUTE_PGM_LO		0x1bac
#define COMPUTE_PGM_RSRC1	0x1bb2
#define COMPUTE_PGM_RSRC2	0x1bb3
#define COMPUTE_RESOURCE_LIMITS	0x1bb5
#define COMPUTE_STATIC_THREAD_MGMT_SE0 0x1bb6
#define COMPUTE_TMPRING_SIZE	0x1bb8
#define COMPUTE_PGM_RSRC3	0x1bc8
#define COMPUTE_USER_DATA_0	0x1be0
/* COMPUTE_PGM_RSRC1: VGPRS 0 (8 in wave32), FLOAT_MODE 0xc0, MEM_ORDERED. */
#define CS_RSRC1		((0xc0u << 12) | 0x40000000u)
#define CS_RSRC2		(2u << 1)	/* USER_SGPR 2, TIDIG X only */
/* COMPUTE_DISPATCH_INITIATOR: SHADER_EN, FORCE_START_AT_000, ORDER_MODE,
 * CS_W32_EN. */
#define CS_INITIATOR		(0x1u | 0x4u | 0x40u | 0x8000u)

/*
 * Stage 5a (level 5): two VMs (rdna2_vm.c), each with its own IB, code and
 * out page at the SAME VAs, run from the VMID-0 queue by INDIRECT_BUFFER
 * with the VM's VMID (gfx_v10_0_ring_emit_ib_compute). Each VM's shader
 * stores its own base + id, so a VM that reached the other's pages shows.
 * In the fault run VM B's shader stores to a VA its VM does not map.
 */
#define VMT_IB_VA		0x0000000000400000ull
#define VMT_CODE_VA		0x0000000000401000ull
#define VMT_OUT_VA		0x0000000000402000ull
#define VMT_HOLE_VA		0x0000007000000000ull	/* PDB2 entry 14 */
#define VMT_N			2
static const uint32_t vmt_base[VMT_N] = { 0xa0000000, 0xb0000000 };
/* Each VM's pages: IB, code, out. */
struct vmt {
	struct rdna2_vm	vm;
	void		*page[3];
	u_int		ib_dw;		/* the IB at VMT_IB_VA */
	u_int		fib_dw;		/* the faulting one, VMT_FIB_VA */
};
#define VMT_FIB_VA		(VMT_IB_VA + 0x800)
static struct vmt vmt[VMT_N];
/* Stage 5b's two queues (rdna2_hq.c). */
static struct rdna2_hq hqt[2];

/* GART addresses (MC, VMID 0) of the test pages. */
#define CP_RING_GART		0x00100000ull
#define CP_DATA_GART		0x00101000ull
#define CP_HOLE_GART		0x10000000ull	/* inside the GART, unmapped */
#define CP_RING_BYTES		PAGE_SIZE
#define CP_RPTR_WB		0x800		/* in the data page */



static void
emit_write(uint32_t *ring, u_int *w, uint64_t addr, uint32_t v)
{
	ring[(*w)++] = PACKET3(PACKET3_WRITE_DATA, 3);
	ring[(*w)++] = WRITE_DATA_DST_MEM | WR_CONFIRM;	/* engine ME */
	ring[(*w)++] = (uint32_t)addr;
	ring[(*w)++] = (uint32_t)(addr >> 32);
	ring[(*w)++] = v;
}

/*
 * MEC1 (compute), pipe 3, queue 0: the HQD registers, by GRBM_GFX_CNTL. Not
 * pipe 0, whose queue 0 is the KIQ: the fault levels leave their queue hung.
 */
#define MEC_ME			1
#define MEC_PIPE		3
#define MEC_QUEUE		0
#define CP_EOP_GART		0x00102000ull
#define CP_MQD_GART		0x00103000ull
#define CP_WPTR_POLL		0x900		/* in the data page */

/* SET_SH_REG of n consecutive registers from GC segment-0 offset reg. */
static void
emit_sh(struct rdna2_softc *sc, uint32_t *ring, u_int *w, uint32_t reg,
    const uint32_t *v, u_int n)
{
	u_int i;

	ring[(*w)++] = PACKET3(PACKET3_SET_SH_REG, n);
	ring[(*w)++] = sc->ip.gc.base[0] + reg - SET_SH_REG_START;
	for (i = 0; i < n; i++)
		ring[(*w)++] = v[i];
}

/* A dispatch of cs_store_ids at `code` over `out` (addresses in the
 * VMID the packets run under). */
static void
emit_dispatch(struct rdna2_softc *sc, uint32_t *ring, u_int *w, uint64_t code,
    uint64_t out)
{
	const uint32_t pgm[2] = { (uint32_t)(code >> 8),
	    (uint32_t)(code >> 40) };
	const uint32_t rsrc[2] = { CS_RSRC1, CS_RSRC2 };
	const uint32_t zero1[1] = { 0 }, all2[2] = { ~0u, ~0u };
	const uint32_t start[6] = { 0, 0, 0, CS_THREADS, 1, 1 };
	const uint32_t ud[2] = { (uint32_t)out, (uint32_t)(out >> 32) };

	emit_sh(sc, ring, w, COMPUTE_PGM_LO, pgm, 2);
	emit_sh(sc, ring, w, COMPUTE_PGM_RSRC1, rsrc, 2);
	emit_sh(sc, ring, w, COMPUTE_PGM_RSRC3, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_RESOURCE_LIMITS, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_STATIC_THREAD_MGMT_SE0, all2, 2);
	emit_sh(sc, ring, w, COMPUTE_TMPRING_SIZE, zero1, 1);
	emit_sh(sc, ring, w, COMPUTE_START_X, start, 6);
	emit_sh(sc, ring, w, COMPUTE_USER_DATA_0, ud, 2);
	ring[(*w)++] = PACKET3(PACKET3_DISPATCH_DIRECT, 3) |
	    PACKET3_SHADER_COMPUTE;
	ring[(*w)++] = 1;
	ring[(*w)++] = 1;
	ring[(*w)++] = 1;
	ring[(*w)++] = CS_INITIATOR;
}


/*
 * A client VMID's shader memory config (gfx_v10_0_init_compute_vmid):
 * 64-bit addressing, unaligned, LDS/scratch apertures at 0x6000'....
 */
#define SH_MEM_CONFIG_DEFAULT	((3u << 2) | (3u << 14))
#define SH_MEM_BASES_CLIENT	0x60006000
void
rdna2_cp_vmid_init(struct rdna2_softc *sc, u_int vmid)
{
	/* hq_mtx: GRBM_GFX_CNTL selects for the HQD programming too. */
	mtx_lock(&sc->hq_mtx);
	gc_w(sc, GRBM_GFX_CNTL, (vmid & 0xf) << 4);
	gc_w(sc, SH_MEM_CONFIG, SH_MEM_CONFIG_DEFAULT);
	gc_w(sc, SH_MEM_BASES, SH_MEM_BASES_CLIENT);
	gc_w(sc, GRBM_GFX_CNTL, 0);
	mtx_unlock(&sc->hq_mtx);
}

/*
 * No client VMID reaches GDS, GWS or OA (gfx_v10_0_init_gds_vmid): they are
 * outside every page table and the cleaner does not clear them, so what one
 * owner put there the next would read. At attach and after every GPU reset,
 * before a client can run. A range that does not read back closed fails the
 * caller. The registers are not selected by GRBM_GFX_CNTL.
 *
 * gds_reach says whether a client may have a range. Whoever gives one out
 * must go through rdna2_gds_open: while it is set, no owner follows another
 * until GDS has been zeroed (rdna2_gds_retry).
 */
int
rdna2_gds_close(struct rdna2_softc *sc)
{
	uint32_t base, size, gws, oa;
	u_int v;
	int err = 0;

	if ((sc->inject & RDNA2_INJECT_GDS_OPEN) != 0) {
		device_printf(sc->dev, "gds: inject: clients' ranges left as "
		    "the reset gave them\n");
		sc->gds_reach = true;
		return (0);
	}
	for (v = 1; v < 16; v++) {
		gc_w(sc, GDS_VMID_BASE(v), 0);
		gc_w(sc, GDS_VMID_SIZE(v), 0);
		gc_w(sc, GDS_GWS_VMID(v), 0);
		gc_w(sc, GDS_OA_VMID(v), 0);
	}
	for (v = 1; v < 16; v++) {
		base = gc_r(sc, GDS_VMID_BASE(v));
		size = gc_r(sc, GDS_VMID_SIZE(v));
		gws = gc_r(sc, GDS_GWS_VMID(v));
		oa = gc_r(sc, GDS_OA_VMID(v));
		if ((base | size | gws | oa) == 0)
			continue;
		device_printf(sc->dev, "gds: VMID %u is not closed: base %#x "
		    "size %#x gws %#x oa %#x\n", v, base, size, gws, oa);
		err = EIO;
	}
	sc->gds_reach = err != 0;
	return (err);
}

/* All of GDS to each client VMID in `vmids`: the control. GFX held on. */
void
rdna2_gds_open(struct rdna2_softc *sc, u_int vmids)
{
	u_int v;

	sc->gds_reach = true;
	for (v = 1; v < 16; v++) {
		if ((vmids & (1u << v)) == 0)
			continue;
		gc_w(sc, GDS_VMID_BASE(v), 0);
		gc_w(sc, GDS_VMID_SIZE(v), GDS_BYTES);
	}
}

/* r[16], VMID 0 included. GFX held on. */
void
rdna2_vmid_regs(struct rdna2_softc *sc, struct rdna2_vmid_regs *r)
{
	u_int v;

	for (v = 0; v < 16; v++) {
		r[v].gds_base = gc_r(sc, GDS_VMID_BASE(v));
		r[v].gds_size = gc_r(sc, GDS_VMID_SIZE(v));
		r[v].gws = gc_r(sc, GDS_GWS_VMID(v));
		r[v].oa = gc_r(sc, GDS_OA_VMID(v));
	}
	mtx_lock(&sc->hq_mtx);
	for (v = 0; v < 16; v++) {
		grbm_select(sc, 0, 0, 0, v);
		r[v].sh_mem_config = gc_r(sc, SH_MEM_CONFIG);
		r[v].sh_mem_bases = gc_r(sc, SH_MEM_BASES);
		r[v].tba[0] = gc_r(sc, SQ_SHADER_TBA_LO);
		r[v].tba[1] = gc_r(sc, SQ_SHADER_TBA_HI);
		r[v].tma[0] = gc_r(sc, SQ_SHADER_TMA_LO);
		r[v].tma[1] = gc_r(sc, SQ_SHADER_TMA_HI);
	}
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);
}

/* Build both VMs, each with a clean IB and one storing to a hole. */
static int
vmt_setup(struct rdna2_softc *sc)
{
	static const uint64_t va[3] = { VMT_IB_VA, VMT_CODE_VA, VMT_OUT_VA };
	static const uint64_t prot[3] = { RDNA2_VM_R | RDNA2_VM_X,
	    RDNA2_VM_R | RDNA2_VM_X, RDNA2_VM_R | RDNA2_VM_W };
	struct vmt *t;
	uint32_t *code, *out;
	u_int k, p, i;
	int err;

	if ((err = rdna2_vm_init(sc)) != 0)
		return (err);
	for (k = 0; k < VMT_N; k++) {
		t = &vmt[k];
		if ((err = rdna2_vm_create(sc, &t->vm, 0)) != 0)
			return (err);
		for (p = 0; p < 3; p++) {
			t->page[p] = contigmalloc(PAGE_SIZE, M_DEVBUF,
			    M_WAITOK | M_ZERO, 0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
			err = rdna2_vm_map(sc, &t->vm, va[p],
			    vtophys(t->page[p]), prot[p]);
			if (err != 0)
				return (err);
		}
		code = t->page[1];
		memcpy(code, cs_store_ids, sizeof(cs_store_ids));
		code[2] = vmt_base[k];		/* v_add_nc_u32's literal */
		out = t->page[2];
		for (i = 0; i < CS_THREADS; i++)
			out[i] = 0xffffffff;
		t->ib_dw = 0;
		emit_dispatch(sc, t->page[0], &t->ib_dw, VMT_CODE_VA,
		    VMT_OUT_VA);
		t->fib_dw = 0;
		emit_dispatch(sc, (uint32_t *)t->page[0] + 0x800 / 4,
		    &t->fib_dw, VMT_CODE_VA, VMT_HOLE_VA);
		if ((err = rdna2_vm_flush(sc, &t->vm)) != 0)
			return (err);
		device_printf(sc->dev, "vm: VM %c is VMID %u, %u table pages; "
		    "IB, code, out at %#jx %#jx %#jx\n", 'A' + k, t->vm.vmid,
		    t->vm.pages, (uintmax_t)VMT_IB_VA, (uintmax_t)VMT_CODE_VA,
		    (uintmax_t)VMT_OUT_VA);
	}
	wmb();
	return (0);
}


/* How many of VM k's threads stored their value. */
static u_int
vmt_good(u_int k)
{
	const uint32_t *out = vmt[k].page[2];
	u_int i, good = 0;

	for (i = 0; i < CS_THREADS; i++)
		if (out[i] == vmt_base[k] + i)
			good++;
	return (good);
}

static u_int
vmt_untouched(u_int k)
{
	const uint32_t *out = vmt[k].page[2];
	u_int i, n = 0;

	for (i = 0; i < CS_THREADS; i++)
		if (out[i] == 0xffffffff)
			n++;
	return (n);
}

/* After the MEC halted: contexts off, tables and pages back. */
static void
vmt_teardown(struct rdna2_softc *sc, bool free_pages)
{
	u_int k, p;

	for (k = 0; k < VMT_N; k++) {
		if (!free_pages) {
			rdna2_vm_destroy(sc, &vmt[k].vm);
			continue;
		}
		for (p = 0; p < 3; p++) {
			if (vmt[k].page[p] != NULL)
				contigfree(vmt[k].page[p], PAGE_SIZE,
				    M_DEVBUF);
			vmt[k].page[p] = NULL;
		}
	}
	/* rdna2_cp_free: the hubs and bus mastering are off (rdna2_gmc_stop). */
	if (free_pages)
		rdna2_vm_fini(sc);
}

static void
mec_report(struct rdna2_softc *sc, const char *when)
{
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE, 0);
	device_printf(sc->dev, "mec: %s: CP_MEC_CNTL %#x MEC1 ip %#x; CPC "
	    "status %#x busy %#x stalled %#x; HQD active %#x rptr %#x wptr "
	    "%#x PQ_CONTROL %#x\n", when, gc_r(sc, CP_MEC_CNTL),
	    gc_r(sc, CP_MEC1_INSTR_PNTR), gc_r(sc, CP_CPC_STATUS),
	    gc_r(sc, CP_CPC_BUSY_STAT), gc_r(sc, CP_CPC_STALLED_STAT1),
	    gc_r(sc, CP_HQD_ACTIVE), gc_r(sc, CP_HQD_PQ_RPTR),
	    gc_r(sc, CP_HQD_PQ_WPTR_LO), gc_r(sc, CP_HQD_PQ_CONTROL));
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);
}

static int
alloc_page(struct rdna2_softc *sc, u_int i, uint64_t gart)
{
	sc->cp_page[i] = contigmalloc(PAGE_SIZE, M_DEVBUF, M_WAITOK | M_ZERO,
	    0, ~(vm_paddr_t)0, PAGE_SIZE, 0);
	return (rdna2_gart_map(sc, gart, vtophys(sc->cp_page[i])));
}

/*
 * One compute queue set up by registers, as amdgpu sets up its KIQ
 * (gfx_v10_0_kiq_setting, _compute_mqd_init, _kiq_init_register), then
 * MEC un-halted (gfx_v10_0_cp_compute_enable). There is no doorbell: the
 * MEC polls the write pointer from memory (CP_PQ_WPTR_POLL_CNTL.EN).
 */
int
rdna2_cp_test(struct rdna2_softc *sc, int level)
{
	volatile uint32_t *data, *out;
	uint32_t *ring, v;
	bus_size_t g1;
	uint64_t page;
	uint32_t st;
	u_int w = 0, irqs0, eops0, ents0, faults0, nf, want_vmid;
	uint64_t want_page;
	bool fence_ok = true, ok = true, gart_fault, vm_fault, fenced;
	int fault = 1;
	int i, n, err;

	if (!sc->gmc_on || sc->ip.gc.nbase < 2)
		return (ENXIO);
	g1 = (bus_size_t)sc->ip.gc.base[1] * 4;
	if ((err = alloc_page(sc, 0, CP_RING_GART)) != 0 ||
	    (err = alloc_page(sc, 1, CP_DATA_GART)) != 0 ||
	    (err = alloc_page(sc, 2, CP_EOP_GART)) != 0 ||
	    (err = alloc_page(sc, 3, CP_MQD_GART)) != 0 ||
	    (err = alloc_page(sc, 4, CP_CODE_GART)) != 0 ||
	    (err = alloc_page(sc, 5, CP_OUT_GART)) != 0)
		return (err);
	memcpy(sc->cp_page[4], cs_store_ids, sizeof(cs_store_ids));
	out = sc->cp_page[5];
	for (i = 0; i < CS_THREADS; i++)
		out[i] = 0xffffffff;
	ring = sc->cp_page[0];
	data = sc->cp_page[1];
	data[0] = 0xffffffff;
	data[1] = 0xffffffff;
	data[2] = 0xffffffff;
	err = rdna2_gart_flush(sc);
	if (err != 0)
		return (err);

	/*
	 * kenv hw.atrium_rdna2.cp_fault=0 is the control run. Otherwise the
	 * fault is a write to the GART hole (levels 2-4), or VM B's shader
	 * storing to a VA its VM does not map (level 5).
	 */
	TUNABLE_INT_FETCH("hw.atrium_rdna2.cp_fault", &fault);
	gart_fault = fault && level < 5;
	vm_fault = fault && level >= 5;
	if (level >= 5 && (err = vmt_setup(sc)) != 0)
		return (err);

	emit_write(ring, &w, CP_DATA_GART, 0xcafe0042);
	if (gart_fault)
		emit_write(ring, &w, CP_HOLE_GART + 0x40, 0xdead0001);
	emit_write(ring, &w, CP_DATA_GART + 4, 0x600d0003);
	emit_write(ring, &w, CP_DATA_GART + 8, 0x600d0004);
	/* Level 4: a dispatch in VMID 0, over GART pages. */
	if (level >= 4 && !fault)
		emit_dispatch(sc, ring, &w, CP_CODE_GART, CP_OUT_GART);
	/* Level 5: each VM's IB under its own VMID. */
	if (level >= 5)
		for (i = 0; i < VMT_N; i++) {
			if (vm_fault && i == 1)
				w += rdna2_pkt_ib(&ring[w], VMT_FIB_VA,
				    vmt[i].fib_dw, vmt[i].vm.vmid);
			else
				w += rdna2_pkt_ib(&ring[w], VMT_IB_VA,
				    vmt[i].ib_dw, vmt[i].vm.vmid);
			/*
			 * VM B's fault holds back the fence after both, so VM
			 * A gets its own before B's IB: it writes GL2 back,
			 * where A's stores (NC pages) can still be when the
			 * CPU checks them. No interrupt.
			 */
			if (vm_fault && i == 0) {
				ring[w++] = PACKET3(PACKET3_RELEASE_MEM, 6);
				ring[w++] = RELEASE_MEM_GCR |
				    CACHE_FLUSH_AND_INV_TS_EVENT | (5u << 8);
				ring[w++] = RELEASE_MEM_DATA32;
				ring[w++] = (uint32_t)(CP_DATA_GART + CP_FENCE_A);
				ring[w++] = (uint32_t)((CP_DATA_GART +
				    CP_FENCE_A) >> 32);
				ring[w++] = CP_FENCE_A_SEQ;
				ring[w++] = 0;
				ring[w++] = 0;
			}
		}
	/*
	 * Level 3: a fence, as gfx_v10_0_ring_emit_fence writes it, that also
	 * raises CP_EOP; it waits for the dispatches before it.
	 */
	fenced = level >= 3 && !gart_fault;
	if (fenced) {
		ring[w++] = PACKET3(PACKET3_RELEASE_MEM, 6);
		ring[w++] = RELEASE_MEM_GCR | CACHE_FLUSH_AND_INV_TS_EVENT |
		    (5u << 8);
		ring[w++] = RELEASE_MEM_DATA32 | RELEASE_MEM_INT_CONFIRM;
		ring[w++] = (uint32_t)(CP_DATA_GART + CP_FENCE);
		ring[w++] = (uint32_t)((CP_DATA_GART + CP_FENCE) >> 32);
		ring[w++] = CP_FENCE_SEQ;
		ring[w++] = 0;
		ring[w++] = 0;
	}
	wmb();

	/* gfx_v10_0_constants_init: a GRBM read with no answer times out. */
	gc_w(sc, 0x0da0, (gc_r(sc, 0x0da0) & ~0xffu) | 0xff);
	mec_report(sc, "before");

	/* gfx_v10_0_kiq_setting: tell RLC which queue is the KIQ, if none is. */
	if (sc->kiq == NULL) {
		v = rdna2_gfx_rreg(sc, g1 + RLC_CP_SCHEDULERS * 4) & 0xffffff00;
		rdna2_gfx_wreg(sc, g1 + RLC_CP_SCHEDULERS * 4, v |
		    (MEC_ME << 5) | (MEC_PIPE << 3) | MEC_QUEUE | 0x80);
	}

	/* gfx_v10_0_kiq_init_register, with the MQD values inline. */
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE, 0);
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, gc_r(sc, CP_PQ_WPTR_POLL_CNTL) &
	    ~CP_PQ_WPTR_POLL_EN);
	if (gc_r(sc, CP_HQD_ACTIVE) & 1) {
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 1);
		for (i = 0; i < 100000 && (gc_r(sc, CP_HQD_ACTIVE) & 1); i++)
			DELAY(1);
		gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 0);
		gc_w(sc, CP_HQD_PQ_RPTR, 0);
	}
	gc_w(sc, CP_HQD_PQ_DOORBELL_CONTROL, 0);
	gc_w(sc, CP_HQD_EOP_BASE_ADDR, (uint32_t)(CP_EOP_GART >> 8));
	gc_w(sc, CP_HQD_EOP_BASE_ADDR_HI, (uint32_t)(CP_EOP_GART >> 40));
	gc_w(sc, CP_HQD_EOP_CONTROL, (gc_r(sc, CP_HQD_EOP_CONTROL) & ~0x3fu) |
	    (uint32_t)(ffs(GFX10_MEC_HPD_SIZE / 4) - 2));
	gc_w(sc, CP_MQD_BASE_ADDR, (uint32_t)CP_MQD_GART & 0xfffffffc);
	gc_w(sc, CP_MQD_BASE_ADDR_HI, (uint32_t)(CP_MQD_GART >> 32));
	gc_w(sc, CP_MQD_CONTROL, gc_r(sc, CP_MQD_CONTROL) & ~0xfu);
	gc_w(sc, CP_HQD_PQ_BASE, (uint32_t)(CP_RING_GART >> 8));
	gc_w(sc, CP_HQD_PQ_BASE_HI, (uint32_t)(CP_RING_GART >> 40));
	v = gc_r(sc, CP_HQD_PQ_CONTROL) & ~(0x3fu | 0x3f00u | 0xf0000000u);
	v |= (uint32_t)(ffs(CP_RING_BYTES / 4) - 2);		/* QUEUE_SIZE */
	v |= (uint32_t)(ffs(PAGE_SIZE / 4) - 2) << 8;	/* RPTR_BLOCK_SIZE */
	v |= 0x10000000 | 0x40000000 | 0x80000000;	/* UNORD, PRIV, KMD */
	gc_w(sc, CP_HQD_PQ_CONTROL, v);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR,
	    (uint32_t)(CP_DATA_GART + CP_RPTR_WB) & 0xfffffffc);
	gc_w(sc, CP_HQD_PQ_RPTR_REPORT_ADDR_HI, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR,
	    (uint32_t)(CP_DATA_GART + CP_WPTR_POLL) & 0xfffffffc);
	gc_w(sc, CP_HQD_PQ_WPTR_POLL_ADDR_HI, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_LO, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_HI, 0);
	gc_w(sc, CP_HQD_VMID, 0);
	gc_w(sc, CP_HQD_PERSISTENT_STATE, (gc_r(sc, CP_HQD_PERSISTENT_STATE) &
	    ~0x3ff00u) | (0x53u << 8));
	gc_w(sc, CP_HQD_ACTIVE, 1);
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);

	/* gfx_v10_0_set_compute_eop_interrupt_state(1, 0, enable). */
	if (level >= 3)
		gc_w(sc, CP_ME1_PIPE0_INT_CNTL + MEC_PIPE,
		    gc_r(sc, CP_ME1_PIPE0_INT_CNTL + MEC_PIPE) |
		    TIME_STAMP_INT_ENABLE);

	/* gfx_v10_0_cp_compute_enable(true). */
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_enable(sc);
	mtx_unlock(&sc->hq_mtx);
	sc->cp_on = true;
	DELAY(1000);
	mec_report(sc, "MEC un-halted, queue active");

	/* Submit: write pointer (dwords) to the poll address, then poll on. */
	mtx_lock(&sc->ih_mtx);
	irqs0 = sc->ih_irqs;
	eops0 = sc->ih_eops;
	ents0 = sc->ih_entries;
	faults0 = sc->ih_faults;
	sc->ih_fault_vmid = 0;
	sc->ih_fault_page = 0;
	mtx_unlock(&sc->ih_mtx);
	data[CP_WPTR_POLL / 4] = w;
	wmb();
	mtx_lock(&sc->hq_mtx);
	grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE, 0);
	gc_w(sc, CP_HQD_PQ_WPTR_LO, w);
	grbm_select(sc, 0, 0, 0, 0);
	mtx_unlock(&sc->hq_mtx);
	gc_w(sc, CP_PQ_WPTR_POLL_CNTL, gc_r(sc, CP_PQ_WPTR_POLL_CNTL) |
	    CP_PQ_WPTR_POLL_EN);
	for (i = 0; i < 1000; i++) {
		if (data[2] != 0xffffffff)
			break;
		pause("rdna2cp", MAX(1, hz / 1000));
	}
	if (fenced) {
		/* The fence: by MSI if there is one, else poll the ring. */
		for (i = 0; i < 100 && sc->ih_eops == eops0; i++) {
			if (sc->msi)
				tsleep(__DEVOLATILE(void *, &sc->ih_irqs), 0,
				    "rdna2fn", MAX(1, hz / 100));
			else {
				pause("rdna2fn", MAX(1, hz / 100));
				(void)rdna2_ih_drain(sc, "fence poll");
			}
		}
		device_printf(sc->dev, "mec: fence %#x (want %#x); CP_EOP "
		    "entries %u, MSIs %u, %s\n", data[CP_FENCE / 4],
		    CP_FENCE_SEQ, sc->ih_eops - eops0, sc->ih_irqs - irqs0,
		    sc->msi ? "MSI" : "polled");
		fence_ok = data[CP_FENCE / 4] == CP_FENCE_SEQ &&
		    sc->ih_eops != eops0 && (!sc->msi || sc->ih_irqs != irqs0);
	}
	if (level >= 4 && !fault) {
		u_int good = 0, first_bad = CS_THREADS;

		for (i = 0; i < CS_THREADS; i++) {
			if (out[i] == CS_OUT_BASE + (uint32_t)i)
				good++;
			else if (first_bad == CS_THREADS)
				first_bad = i;
		}
		device_printf(sc->dev, "mec: dispatch: %u of %u threads stored "
		    "their id; out[0] %#x out[63] %#x", good, CS_THREADS,
		    out[0], out[CS_THREADS - 1]);
		if (first_bad != CS_THREADS)
			printf(", first wrong out[%u] = %#x", first_bad,
			    out[first_bad]);
		printf("\n");
		ok = ok && good == CS_THREADS;
	}
	if (level >= 5) {
		u_int ga = vmt_good(0), gb = vmt_good(1), ub = vmt_untouched(1);

		device_printf(sc->dev, "vm: VM A (VMID %u): %u of %u threads "
		    "stored %#x + id; VM B (VMID %u): %u stored %#x + id, %u "
		    "untouched\n", vmt[0].vm.vmid, ga, CS_THREADS, vmt_base[0],
		    vmt[1].vm.vmid, gb, vmt_base[1], ub);
		if (vm_fault)
			device_printf(sc->dev, "vm: VM A's own fence %#x (want "
			    "%#x)\n", data[CP_FENCE_A / 4], CP_FENCE_A_SEQ);
		ok = ok && ga == CS_THREADS && (vm_fault ? ub == CS_THREADS &&
		    data[CP_FENCE_A / 4] == CP_FENCE_A_SEQ : gb == CS_THREADS);
	}
	mec_report(sc, "after submit");
	device_printf(sc->dev, "mec: WRITE_DATA results: %#x %#x %#x (want "
	    "0xcafe0042 0x600d0003 0x600d0004); rptr report %#x (want %#x)\n",
	    data[0], data[1], data[2], data[CP_RPTR_WB / 4], w);
	rdna2_gmc_report(sc, "after the CP test");
	(void)rdna2_ih_drain(sc, "after the CP test");
	n = (int)(sc->ih_entries - ents0);	/* by the handler or the poll */
	st = rdna2_gfxhub_fault(sc, &page);
	/*
	 * After VM B's fault its wave stops (SQ raises source 0xef for that
	 * VMID) and the dispatch never ends, so neither does the fence
	 * behind it: the queue is left for the reset at detach.
	 */
	ok = ok && data[0] == 0xcafe0042 && (fenced && !vm_fault ? fence_ok :
	    true);
	/*
	 * After a GART-hole fault (retry off) the queue drops what follows
	 * (amdgpu then resets it), so the later writes are not checked.
	 */
	if (!gart_fault)
		ok = ok && data[1] == 0x600d0003 && data[2] == 0x600d0004;
	if (!fault)	/* control: nothing faults */
		return (ok && st == 0 ? 0 : EIO);
	/*
	 * The fault: GCVM records a write fault for the right VMID at the
	 * right page, and IH carries it from UTCL2 (client 0x1b).
	 */
	want_vmid = vm_fault ? vmt[1].vm.vmid : 0;
	want_page = vm_fault ? VMT_HOLE_VA : CP_HOLE_GART;
	nf = sc->ih_faults - faults0;
	device_printf(sc->dev, "mec: fault check: GCVM %s at %#jx vmid %u; IH "
	    "%d entries, %u from UTCL2, the last vmid %u page %#jx (want vmid "
	    "%u page %#jx)\n", ((st >> 18) & 1) ? "write" : "read",
	    (uintmax_t)page, (st >> 20) & 0xf, n, nf, sc->ih_fault_vmid,
	    (uintmax_t)sc->ih_fault_page, want_vmid, (uintmax_t)want_page);
	return (ok && st != 0 && ((st >> 18) & 1) &&
	    ((st >> 20) & 0xf) == want_vmid && page == want_page && nf >= 1 &&
	    sc->ih_fault_vmid == want_vmid && sc->ih_fault_page == want_page ?
	    0 : EIO);
}

static void
vmt_clear_out(u_int k)
{
	uint32_t *out = vmt[k].page[2];
	u_int i;

	for (i = 0; i < CS_THREADS; i++)
		out[i] = 0xffffffff;
	wmb();
}

/*
 * Stage 5b (level 6, after the level-5 control): two queues of their own
 * (rdna2_hq.c), queue A on pipe 2 and queue B on pipe 1. B runs VM B's
 * faulting IB and A runs VM A's clean one at the same time: A's fence
 * lands, B's does not, and GCVM names VMID 2. Then B alone is reset; after
 * that B runs VM B's clean IB and A runs on, with no fault and no whole-GPU
 * reset.
 */
int
rdna2_hq_test(struct rdna2_softc *sc)
{
	struct rdna2_hq *qa = &hqt[0], *qb = &hqt[1];
	uint32_t ib[4], sa, sb, sb1, sb2, st;
	uint64_t page;
	u_int f0;
	int ea, eb, err, t0, ms;
	bool ok;

	if (vmt[0].vm.vmid == 0 || vmt[1].vm.vmid == 0)
		return (ENXIO);
	if ((err = rdna2_hq_create(sc, qa, 2, 0)) != 0 ||
	    (err = rdna2_hq_create(sc, qb, 1, 0)) != 0) {
		device_printf(sc->dev, "hq: queue create: %d\n", err);
		return (err);
	}
	vmt_clear_out(0);
	vmt_clear_out(1);
	rdna2_gmc_fault_clear(sc);
	f0 = sc->ih_faults;

	rdna2_pkt_ib(ib, VMT_FIB_VA, vmt[1].fib_dw, vmt[1].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qb, ib, 4, &sb)) != 0)
		return (err);
	rdna2_pkt_ib(ib, VMT_IB_VA, vmt[0].ib_dw, vmt[0].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qa, ib, 4, &sa)) != 0)
		return (err);
	ea = rdna2_hq_wait(sc, qa, sa, 1000);
	eb = rdna2_hq_wait(sc, qb, sb, 200);
	(void)rdna2_ih_drain(sc, "hq fault");
	st = rdna2_gfxhub_fault(sc, &page);
	device_printf(sc->dev, "hq: A (pipe 0 queue 1, VM A): fence %s, %u of "
	    "%u threads; B (pipe 1 queue 0, VM B storing to a hole): fence %s; "
	    "GCVM %s vmid %u at %#jx; UTCL2 entries %u\n",
	    ea == 0 ? "landed" : "MISSING", vmt_good(0), CS_THREADS,
	    eb == 0 ? "LANDED" : "pending", st ? "fault" : "no fault",
	    (st >> 20) & 0xf, (uintmax_t)page, sc->ih_faults - f0);
	ok = ea == 0 && vmt_good(0) == CS_THREADS && eb == ETIMEDOUT &&
	    st != 0 && ((st >> 20) & 0xf) == vmt[1].vm.vmid &&
	    page == VMT_HOLE_VA && sc->ih_faults != f0;

	t0 = ticks;
	err = rdna2_hq_reset(sc, qb);
	ms = (ticks - t0) * 1000 / hz;
	device_printf(sc->dev, "hq: B reset alone: %d, in %d ms; its fence "
	    "%s\n", err, ms, rdna2_hq_done(qb, sb) ? "retired" : "still owed");
	ok = ok && err == 0 && rdna2_hq_done(qb, sb);
	sb1 = sb;
	device_printf(sc->dev, "hq: dead ranges: B's hung work %s (seq %u; "
	    "fence %u before the wave kill, %u after)\n",
	    rdna2_hq_dead(sc, qb, sb1) ? "reads failed" : "READS DONE", sb1,
	    qb->rst_fence_pre, qb->rst_fence_post);
	ok = ok && rdna2_hq_dead(sc, qb, sb1);

	vmt_clear_out(0);
	vmt_clear_out(1);
	rdna2_gmc_fault_clear(sc);
	rdna2_pkt_ib(ib, VMT_IB_VA, vmt[1].ib_dw, vmt[1].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qb, ib, 4, &sb)) != 0)
		return (err);
	rdna2_pkt_ib(ib, VMT_IB_VA, vmt[0].ib_dw, vmt[0].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qa, ib, 4, &sa)) != 0)
		return (err);
	eb = rdna2_hq_wait(sc, qb, sb, 1000);
	ea = rdna2_hq_wait(sc, qa, sa, 1000);
	(void)rdna2_ih_drain(sc, "hq after reset");
	st = rdna2_gfxhub_fault(sc, &page);
	device_printf(sc->dev, "hq: after the reset: B (VM B, clean IB): fence "
	    "%s, %u of %u threads; A: fence %s, %u of %u; GCVM %s\n",
	    eb == 0 ? "landed" : "MISSING", vmt_good(1), CS_THREADS,
	    ea == 0 ? "landed" : "MISSING", vmt_good(0), CS_THREADS,
	    st ? "FAULT" : "no fault");
	ok = ok && eb == 0 && ea == 0 && vmt_good(0) == CS_THREADS &&
	    vmt_good(1) == CS_THREADS && st == 0;

	/*
	 * A second hang and reset on B, with landed work between: the first
	 * hang and the second read failed, and what landed between reads done.
	 */
	sb2 = sb;
	rdna2_gmc_fault_clear(sc);
	rdna2_pkt_ib(ib, VMT_FIB_VA, vmt[1].fib_dw, vmt[1].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qb, ib, 4, &sb)) != 0)
		return (err);
	eb = rdna2_hq_wait(sc, qb, sb, 200);
	(void)rdna2_ih_drain(sc, "hq fault 2");
	err = rdna2_hq_reset(sc, qb);
	rdna2_gmc_fault_clear(sc);
	device_printf(sc->dev, "hq: dead ranges: the second hang seq %u; fence "
	    "%u before the wave kill, %u after\n", sb, qb->rst_fence_pre,
	    qb->rst_fence_post);
	device_printf(sc->dev, "hq: dead ranges after a second reset: %d; the "
	    "first hang %s, the work between %s, the second hang %s (%u "
	    "range(s))\n", err,
	    rdna2_hq_dead(sc, qb, sb1) ? "failed" : "DONE",
	    rdna2_hq_dead(sc, qb, sb2) ? "FAILED" : "done",
	    rdna2_hq_dead(sc, qb, sb) ? "failed" : "DONE", qb->ndead);
	sc->dead_check =
	    (rdna2_hq_dead(sc, qb, sb1) ? RDNA2_DEADCK_HANG1 : 0) |
	    (rdna2_hq_dead(sc, qb, sb2) ? 0 : RDNA2_DEADCK_BETWEEN) |
	    (rdna2_hq_dead(sc, qb, sb) ? RDNA2_DEADCK_HANG2 : 0);
	ok = ok && eb == ETIMEDOUT && err == 0 && rdna2_hq_dead(sc, qb, sb1) &&
	    !rdna2_hq_dead(sc, qb, sb2) && rdna2_hq_dead(sc, qb, sb);

	/*
	 * B stopped with a third hang on it, landed work before that: the stop
	 * kills the waves, and what they were running must not read done.
	 */
	rdna2_pkt_ib(ib, VMT_IB_VA, vmt[1].ib_dw, vmt[1].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qb, ib, 4, &sb2)) != 0)
		return (err);
	ea = rdna2_hq_wait(sc, qb, sb2, 1000);
	rdna2_pkt_ib(ib, VMT_FIB_VA, vmt[1].fib_dw, vmt[1].vm.vmid);
	if ((err = rdna2_hq_submit(sc, qb, ib, 4, &sb)) != 0)
		return (err);
	eb = rdna2_hq_wait(sc, qb, sb, 200);
	(void)rdna2_ih_drain(sc, "hq fault 3");
	rdna2_hq_stop(sc, qb);
	rdna2_gmc_fault_clear(sc);
	device_printf(sc->dev, "hq: a stop with hung work: the work before it "
	    "%s, the hang %s (seq %u, fence at the stop %u)\n",
	    rdna2_hq_done(qb, sb2) ? "done" : "NOT DONE",
	    rdna2_hq_done(qb, sb) ? "DONE" : "not done", sb,
	    rdna2_hq_landed(qb));
	sc->dead_check |= RDNA2_DEADCK_RAN |
	    (rdna2_hq_done(qb, sb2) ? RDNA2_DEADCK_STOP_DONE : 0) |
	    (rdna2_hq_done(qb, sb) ? 0 : RDNA2_DEADCK_STOP_HANG);
	ok = ok && ea == 0 && eb == ETIMEDOUT && rdna2_hq_done(qb, sb2) &&
	    !rdna2_hq_done(qb, sb);
	return (ok ? 0 : EIO);
}

/* Halt the MEC (before the hubs go and bus mastering stops). */
void
rdna2_cp_stop(struct rdna2_softc *sc)
{
	u_int k;

	for (k = 0; k < nitems(hqt); k++)
		rdna2_hq_stop(sc, &hqt[k]);
	if (sc->cp_on) {
		mtx_lock(&sc->hq_mtx);
		grbm_select(sc, MEC_ME, MEC_PIPE, MEC_QUEUE, 0);
		if (gc_r(sc, CP_HQD_ACTIVE) & 1) {
			int i;

			gc_w(sc, CP_HQD_DEQUEUE_REQUEST, DEQUEUE_DRAIN);
			for (i = 0; i < 100000 &&
			    (gc_r(sc, CP_HQD_ACTIVE) & 1); i++)
				DELAY(1);
			gc_w(sc, CP_HQD_DEQUEUE_REQUEST, 0);
		}
		grbm_select(sc, 0, 0, 0, 0);
		mtx_unlock(&sc->hq_mtx);
		sc->cp_on = false;
	}
	rdna2_hq_kiq_stop(sc);
	mtx_lock(&sc->hq_mtx);
	rdna2_mec_disable(sc);
	mtx_unlock(&sc->hq_mtx);
	vmt_teardown(sc, false);
}

/* After bus mastering is off. */
void
rdna2_cp_free(struct rdna2_softc *sc)
{
	u_int i;

	vmt_teardown(sc, true);
	for (i = 0; i < nitems(hqt); i++)
		rdna2_hq_free(&hqt[i]);
	rdna2_hq_pages_free(sc);
	for (i = 0; i < nitems(sc->cp_page); i++) {
		if (sc->cp_page[i] != NULL)
			contigfree(sc->cp_page[i], PAGE_SIZE, M_DEVBUF);
		sc->cp_page[i] = NULL;
	}
}
