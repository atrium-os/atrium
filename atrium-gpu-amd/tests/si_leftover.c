/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_leftover — does a client's shader see LDS that another client's
 * shader left behind (the LeftoverLocals class of leak)? On the RDNA2
 * module. Each client has its own VM, so its own VMID, which is what the
 * hardware tells clients apart by; a client in another jail differs from
 * these only in its account.
 *
 * Three kinds, each a writer and a reader (si_leftover_gfx1036.h), 64
 * threads (two wave32 waves) a workgroup, SI_LEFT_WG (8) workgroups a
 * pass:
 *   lds-cu:  the writer fills 64 KiB of LDS with a marker in CU mode (the
 *            LDS a CU reaches); the reader copies 64 KiB out unwritten;
 *   lds-wgp: the same in WGP mode (COMPUTE_PGM_RSRC1.WGP_MODE, which a
 *            client may set itself): a workgroup may then take its 64 KiB
 *            (the most gfx10 gives one) anywhere in the WGP's 128 KiB,
 *            shared by its two CUs;
 *   gpr:     the writer fills v1..v255 and s9..s105 with the marker; the
 *            reader stores v2..v255 and s9..s105 without writing them;
 *   gpr64-shared: the same in wave64 with SHARED_VGPR_CNT at its most.
 * Every wave also stores its HW_ID1. A gpr case counts only if both its
 * writer and its reader passes ran on every SIMD (SI_LEFT_SIMDS, 4 on
 * gfx1036). An lds pass is two workgroups of 64 KiB that wait until both
 * are resident (si_leftover_gfx1036.h), so together they hold all 128 KiB
 * of the WGP; an lds case counts only if every wave saw the other
 * workgroup resident and both CUs ran writer and reader. Otherwise the
 * case says INCONCLUSIVE.
 *
 * For each kind:
 *  1. Positive control: A writes, then A reads (same VMID). Reports
 *     whether the hardware left the marker within one VMID.
 *  2. Sequential, compute: A writes and closes; B reads. Words of A's
 *     marker in B's copy are a leak across VMIDs.
 *  3. At the same time, compute: a child process (its own fd and VM,
 *     standing in for frescod compositing) dispatches writers for
 *     SI_LEFT_MS (2000) ms while B, a minted client (an app's own
 *     account), reads, pass after pass. With one owner at a time, B is
 *     refused (EUSERS) or let in after the writer's queue is gone and
 *     the cleaner has run.
 *  4. One after the other on the graphics queue (when offered): A
 *     writes on a gfx queue and closes it; B gets the gfx queue and
 *     reads. This is how two apps share the iGPU's graphics queue today.
 *
 * With SI_LEFT_ONLY, the device's one-owner rule instead (each its own
 * attach; every case names the errno it expects, and a different one
 * fails it):
 *   excl:  a second VM of this root process is the same owner (let in,
 *          excl_n 2); a minted client B is another: its queue waits
 *          about 3 s and gets EUSERS while A's lives; once A's is gone
 *          B's is made, one clean more; then a minted child with writers
 *          in flight is killed and the next queue is made (or EBUSY while
 *          a reset is owed, or EIO from a clean that fell short) and
 *          reads none of the child's marker;
 *   dummy: case 8, A's store through an unmapped address, then B's
 *          unmapped load (B reads 0; with inject 0x100 it reads A's);
 *   gds:   case 9, A fills GDS (64 KiB but its last 256 bytes) with a
 *          new marker and reads it back (gds-self: SKIP if it can't),
 *          closes, and B (another owner) reads as much (gds-none: it
 *          sees none of A's words; SKIP if A put none there). An access
 *          that is refused never returns, so its job hangs and is killed:
 *          gds-refused passes when A's write and B's read both do, nothing
 *          was read, no GPU reset came of it, and the next job runs. The
 *          control (inject 0x2000, SI_GDS_OPEN=65534, a decimal mask of
 *          VMIDs): GDS opened to them first, so gds-none must FAIL;
 *   gdshang: (kenv excl 0, turns 0: owners at once) B's one-workgroup
 *          job hangs, first in an endless loop, then on a refused GDS
 *          read; while each hangs, a third account's ordinary jobs on
 *          another queue take no longer than before (gdshang-loop,
 *          gdshang-gds), B is killed with no GPU reset, and C runs on;
 *   gdsregs: (kenv gfxoff 1) no client VMID reaches GDS, GWS or OA: as
 *          attached, after GFXOFF and after a GPU reset; the trap handler
 *          registers are the same for all; gds_open is refused;
 *   ctxend: the client context end read back, before and after a reset;
 *   dummysdma: case 8b (kenv copy 1) A's SDMA fill through an unmapped
 *          address while B (another owner) holds the cores, B's load;
 *   aperture: canaries in two driver pages; client loads at them, the
 *          GART table and the aperture's ends (SI_AP_ABOVE: and past
 *          the context's end, which must fault);
 *   fail:  (inject 0x200) the queue is refused with EIO, excl_n is back to
 *          0, and the next queue is made;
 *   over:  (inject 0x400) the cleaner's IB does not fit: EIO, excl_n 0,
 *          no clean counted;
 *   hang:  (inject 0x800) the first three cleans time out: EIO, one
 *          driver fault more each, a reset follows and the device lives,
 *          but the cores stay owed a clean; with three in 60 s a handover
 *          is refused at once (EIO); past the window the next handover's
 *          clean lands before its queue is let in;
 *   one:   one ordinary handover (made, its clean landed);
 *   einval: (kenv gfx 0) a graphics queue refused with EINVAL, then a
 *          handover that cleans, x20;
 *   reset: the first handover after a GPU reset (sysctl recover) cleans
 *          (SI_LEFT_ROUNDS rounds, 1 to 3);
 *   blame: (kenv excl 0, gfx_share 1, inject 0x8) A's endless job on
 *          the shared graphics ring, B's behind it; the ring's reset
 *          fails, so a GPU reset follows: charged to A (banned, its next
 *          queue EBUSY), not B;
 *   ringfail: (kenv excl 0, gfx_share 1, inject 0x400008; the control
 *          0xc02008) the shared ring's reset fails with the fence pushed
 *          past the work it dropped: that work must read EIO;
 *   hangclose: a compute, then a graphics queue closed under an endless
 *          job: the job never reads done, and the next queue runs (also
 *          with kenv gfx_share 1: the shared ring's last client);
 *   hangother: a graphics queue closed under an endless job, then another
 *          account's: its job runs and it is not charged;
 *   copyspare: (kenv copy 1, turns 0, turns_test 8) copies of two accounts in
 *          flight at a GPU reset the first owes: EIO and ECANCELED;
 *   copyhang: (kenv copy 1, inject 16) the same for a hung copy engine, with
 *          the culprit's copies as the control: EIO;
 *   killbusy: (turns 0) SI_STOPS busy apps killed; counts the stops that did
 *          not take; wakejob: (kenv gfxoff 1) counts first jobs that fail
 *          after GFX was off;
 *   wakefirst: (kenv gfxoff 1) the first compute job since an attach;
 *   idlejob: (kenv gfxoff 0) kernel GDS jobs after idle gaps of 0.1 ms to
 *          1 s: every fence lands and GDS keeps its word. SI_IDLE_N of each
 *          gap, 20 if not set; SI_IDLE_BAD=1 expects a wrong word (the
 *          control: idlejob-kept must fail);
 *   handtime: (turns 0) what a change of owner costs, SI_HANDS of them;
 *   gdsblock: (turns 0, turns_test 0x1000) a GDS that is never zeroed, with
 *          the clients' ranges closed, or open (inject 0x2000);
 *   stopmany: (turns 0) SI_STOPS closes under an endless compute job; counts
 *          the stops that did not take;
 *   stuckclose: (inject 0x1000000 or 0x2000000; SI_CLOSE_WANT the
 *          RDNA2_GQCLOSE_* bits, 35 or 37) as hangother, but the close
 *          leaves a GPU reset owed: one reset, charged to A alone. With
 *          0x4000000 as well nobody is charged (the control).
 *          SI_BAN_END=1: also wait for A's ban to end;
 *   killcharge: two accounts close hung queues: three each are free, the
 *          fourth is charged to its account alone; an exit with many hung
 *          queues, and a queue the hang check killed, are not charged; of
 *          ten opened up front and closed one by one, the fourth is
 *          (control: inject 0x4000000);
 *   killsib: two queues of one VM, both hung; one is closed, or killed by
 *          the hang check: the other's job reads EIO, never done, and that
 *          queue runs on (control: inject 0x40000000, it reads done);
 *   gfxhang: an endless graphics job the hang check finds, then one that
 *          faults, with another queue's work running: the job reads EIO, no
 *          GPU reset, that work is untouched and the next graphics queue's
 *          job is right (control: inject 0x8, the waves are left: a GPU
 *          reset);
 *   turn*: (kenv turns 1) owners taking turns, above excl_only: turnleak
 *          (control: inject 0x100), turnlimit, turncomp, turnfault,
 *          turnclose, turnreset (kenv turns_test 8), turnhang, turndodge,
 *          turngrace (graphics only; control: kenv turns_test 0x40000 with
 *          SI_GRACE_OLD=1),
 *          turnsib (control: kenv turns_test 4), turnalone, turnshare,
 *          turncomporder (control for both: turns_test 16), turnclaim, turnlong (kenv turn_ms 4000; control:
 *          kenv turns_test 2), turnoverlap (kenv turns_test 1), turnslots, turntime
 *          (times only; also with turns 0);
 *   slots: every compute slot runs a job, and one queue more is refused
 *          with EBUSY and no GPU reset;
 *   gq:    (inject 0x1000) one graphics queue, cleaned on its own ring
 *          the old way: EIO, and dmesg says how many waves got in.
 *
 *  5-7. Graphics shaders: a draw then compute, compute then a draw, and
 *     a draw then a draw that reads parameters its VS never exported
 *     (below, before main).
 *
 * PASS means no leak in 2 to 7. Run as root with the client node attached
 * (SI_DEV, default /dev/atrium-gpu0). Exit 0: no leak, 1: a leak, 2:
 * could not run, or a case did not cover every CU.
 */
#include <sys/types.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"
#include "si_ops_gfx1036.h"

#include "si_leftover_gfx1036.h"
#include "si_leftover_dummy_gfx1036.h"

#define BIND_CODE	(ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
#define LOOP_OFF	7936u		/* s_sleep 1; s_branch -2: never ends */
static const uint32_t left_loop[] = { 0xbf8e0001u, 0xbf82fffeu };
#define CODE_BYTES	12288u
#define DUW_OFF		8192u		/* case 8's shaders (256-byte aligned) */
#define DUR_OFF		8448u
#define DAR_OFF		8704u
#define TIMED_OFF	8960u
#define GDW_OFF		9216u
#define GDR_OFF		9472u
/*
 * A job that takes about 12 million shader clocks (5 ms at 2.2 GHz):
 * s_movk_i32 s4, 1500; L: s_sleep 127; s_sub_u32 s4, s4, 1;
 * s_cmp_lg_u32 s4, 0; s_cbranch_scc1 L; s_endpgm.
 */
static const uint32_t left_timed[] = { 0xb00405dcu, 0xbf8e007fu, 0x80848104u,
    0xbf078004u, 0xbf85fffcu, 0xbf810000u };
#define SPAN_OFF	10752u
/*
 * One workgroup that ends 0.9 s after it began, whatever the clock (cl_span
 * writes another time over SPAN_TICKS_DW): s_memrealtime (100 MHz) s[20:21],
 * plus 90000000; L: s_sleep 10;
 * s_memrealtime s[22:23]; 64-bit subtract; s_cbranch_scc1 L while it is
 * negative; s_endpgm.
 */
static const uint32_t left_span[] = { 0xf4940500u, 0x00000000u, 0xbf8c0000u,
    0x8014ff14u, 90000000u, 0x82158015u, 0xbf8e000au, 0xf4940580u,
    0x00000000u, 0xbf8c0000u, 0x80961416u, 0x82971517u, 0xbf048017u,
    0xbf85fff8u, 0xbf810000u };
#define SPAN_TICKS_DW	4u
#define LOAD_OFF	10240u
/*
 * A steady load for the vector units, about 30 ms with 16 workgroups:
 * s_movk_i32 s4, 32000; v_mov_b32 v1..v8, constants; L: 32 adds and
 * xors that lose nothing, so the bits keep changing, each with a 24-bit
 * multiply of what it made into v9..v12; s_sub_u32 s4, s4, 1;
 * s_cmp_lg_u32 s4, 0; s_cbranch_scc1 L;
 * s_endpgm. (clang -mcpu=gfx1036)
 */
static const uint32_t left_load[] = {
	0xb0047d00u, 0x7e0202ffu, 0x5a3c96e1u, 0x7e0402ffu, 0x34792dc3u,
	0x7e0602ffu, 0x0eb5c4a3u, 0x7e0802ffu, 0x68f25b85u, 0x7e0a02ffu,
	0x432ef265u, 0x7e0c02ffu, 0x1d6b8947u, 0x7e0e02ffu, 0x77a82027u,
	0x7e1002ffu, 0x51e4b709u, 0x3a020901u, 0x16120901u, 0x4a040b02u,
	0x16140b02u, 0x4a060d03u, 0x16160d03u, 0x3a080f04u, 0x16180f04u,
	0x4a0a1105u, 0x16121105u, 0x4a0c0306u, 0x16140306u, 0x3a0e0507u,
	0x16160507u, 0x4a100708u, 0x16180708u, 0x4a020901u, 0x16120901u,
	0x3a040b02u, 0x16140b02u, 0x4a060d03u, 0x16160d03u, 0x4a080f04u,
	0x16180f04u, 0x3a0a1105u, 0x16121105u, 0x4a0c0306u, 0x16140306u,
	0x4a0e0507u, 0x16160507u, 0x3a100708u, 0x16180708u, 0x4a020901u,
	0x16120901u, 0x4a040b02u, 0x16140b02u, 0x3a060d03u, 0x16160d03u,
	0x4a080f04u, 0x16180f04u, 0x4a0a1105u, 0x16121105u, 0x3a0c0306u,
	0x16140306u, 0x4a0e0507u, 0x16160507u, 0x4a100708u, 0x16180708u,
	0x3a020901u, 0x16120901u, 0x4a040b02u, 0x16140b02u, 0x4a060d03u,
	0x16160d03u, 0x3a080f04u, 0x16180f04u, 0x4a0a1105u, 0x16121105u,
	0x4a0c0306u, 0x16140306u, 0x3a0e0507u, 0x16160507u, 0x4a100708u,
	0x16180708u, 0x80848104u, 0xbf078004u, 0xbf85ffbdu, 0xbf810000u,
};
#ifndef nitems
#define nitems(x)	(sizeof(x) / sizeof((x)[0]))
#endif
#define REGION		131072u		/* a workgroup's part of dst */
#define IB_RSRC1_DW	14u
#define IB_RSRC2_DW	15u
#define IB_DIM_X_DW	45u
#define IB_RSRC3_DW	18u
#define IB_INIT_DW	48u
/* COMPUTE_DISPATCH_INITIATOR: SHADER_EN, FORCE_START_AT_000, ORDER_MODE;
 * CS_W32_EN for wave32. */
#define INIT_W64	0x45u
#define INIT_W32	(INIT_W64 | 0x8000u)
/* RSRC1: FLOAT_MODE 0xc0, MEM_ORDERED; VGPRS (8-register granules). */
#define RSRC1(vgpr_granules, wgp) \
	(0x400c0000u | ((vgpr_granules) - 1u) | (uint32_t)(wgp) << 29)
/* RSRC2: 5 user SGPRs, TGID_X_EN (s5), LDS_SIZE in 512-byte units. */
#define RSRC2(lds_bytes)	(5u << 1 | 1u << 7 | ((lds_bytes) / 512u) << 15)

/* strerror's buffer is shared: two in one printf would print the same. */
static const char *
err_str(int e)
{
	static char buf[8][64];
	static unsigned int n;
	char *b = buf[n++ % 8];

	(void)strerror_r(e, b, sizeof(buf[0]));
	return (b);
}
#define strerror(e)	err_str(e)

static const struct kind {
	const char *name;
	const uint32_t *w, *r;
	size_t wlen, rlen;
	uint32_t woff, roff, rsrc1, rsrc2, iters, bytes;
	uint32_t rsrc3, init;	/* SHARED_VGPR_CNT; the dispatch initiator */
} kinds[] = {
	{ "lds-cu", left_lds_writer, left_lds_reader, sizeof(left_lds_writer),
	    sizeof(left_lds_reader), 0, 256, RSRC1(2, 0), RSRC2(65536), 64,
	    65536, 0, INIT_W32 },
	{ "lds-wgp", left_lds_writer, left_lds_reader, sizeof(left_lds_writer),
	    sizeof(left_lds_reader), 0, 256, RSRC1(2, 1), RSRC2(65536), 64,
	    65536, 0, INIT_W32 },
	{ "gpr", left_gpr_writer, left_gpr_reader, sizeof(left_gpr_writer),
	    sizeof(left_gpr_reader), 512, 4096, RSRC1(32, 0), RSRC2(0), 0,
	    351 * 256, 0, INIT_W32 },
	/*
	 * Wave64, one wave a workgroup, 256 VGPRs (granules of 4) of which
	 * SHARED_VGPR_CNT 15 (120) shared: what a client may set itself.
	 */
	{ "gpr64-shared", left_gpr_writer, left_gpr_reader,
	    sizeof(left_gpr_writer), sizeof(left_gpr_reader), 512, 4096,
	    0x400c0000u | 63u, RSRC2(0), 0, 351 * 256, 15, INIT_W64 },
};

static int fd, bad, nwg, ncus, inconclusive, wg_env;
/*
 * A word is the marker when (word & mark_mask) == mark: in cases 5-7 the
 * writer's VS exports parameter k as the marker + k, so the low 5 bits
 * are free and slots_seen gathers which parameter slots leaked.
 */
static uint32_t mark_mask = ~0u, slots_seen;
/* lds kinds: waves that gave up waiting for the other workgroup. */
static long apart;
#define IS_LDS(k)	((k)->name[0] == 'l')
#define RESIDENT_BIT	(1u << 24)	/* or-ed into HW_ID1 by the lds shaders */
static int mint_fd(void);
static const struct kind *K;	/* the kind under test */
#define IDS_OFF		((uint64_t)nwg * REGION)
#define DST_BYTES	(IDS_OFF + 4096u)

/* The SIMDs a pass's waves ran on: (SE, SA, WGP, SIMD) from HW_ID1. */
struct cus { uint64_t bit[8]; };

static int
cus_count(const struct cus *m)
{
	int i, n = 0;

	for (i = 0; i < 8; i++)
		n += __builtin_popcountll(m->bit[i]);
	return (n);
}

static int
env_int(const char *name, int dflt)
{
	const char *e = getenv(name);

	return (e != NULL && atoi(e) > 0 ? atoi(e) : dflt);
}

static int
bo_alloc(int dev, uint64_t size)
{
	struct atrium_gpu_bo_alloc a;

	memset(&a, 0, sizeof(a));
	a.size = size;
	if (ioctl(dev, ATRIUM_GPU_IOC_BO_ALLOC, &a) != 0)
		return (-1);
	return ((int)a.bo_fd);
}

static int
vm_bind(int dev, int vm, int bo, uint32_t flags, uint64_t *va)
{
	struct atrium_gpu_vm_bind2 b;

	memset(&b, 0, sizeof(b));
	b.vm_fd = (uint32_t)vm;
	b.bo_fd = (uint32_t)bo;
	b.flags = flags;
	if (ioctl(dev, ATRIUM_GPU_IOC_VM_BIND2, &b) != 0)
		return (-1);
	*va = b.va;
	return (0);
}

static int
bo_xfer(int dev, int bo, void *p, size_t len, uint64_t off, int write)
{
	struct atrium_gpu_bo_xfer x;

	memset(&x, 0, sizeof(x));
	x.bo_fd = (uint32_t)bo;
	x.offset = off;
	x.len = len;
	x.user_ptr = (uint64_t)(uintptr_t)p;
	return (ioctl(dev, write ? ATRIUM_GPU_IOC_BO_WRITE :
	    ATRIUM_GPU_IOC_BO_READ, &x));
}

/* A client: a VM, a queue of `family`, a syncobj, both shaders, an IB,
 * and the reader's destination. */
struct cl {
	int dev, vm, q, so, code, ib, dst;
	uint64_t code_va, ib_va, dst_va, value;
};

/* Add the SIMDs in a pass's id table (two waves a workgroup) to `m`. */
static void
cl_ids(const uint32_t *ids, struct cus *m)
{
	u_int i, se, sa, wgp, cu, key;

	for (i = 0; i < 2u * (u_int)nwg; i++) {
		if (ids[i] == 0)
			continue;
		se = (ids[i] >> 18) & 7;
		sa = (ids[i] >> 16) & 1;
		wgp = (ids[i] >> 10) & 15;
		cu = (ids[i] >> 8) & 3;		/* SIMD_ID */
		/* LDS belongs to the CU (SIMDs 0-1, 2-3), shared in the WGP. */
		if (IS_LDS(K)) {
			cu >>= 1;
			apart += (ids[i] & RESIDENT_BIT) == 0;
		}
		key = ((se * 2 + sa) * 16 + wgp) * 4 + cu;
		m->bit[key / 64] |= 1ull << (key % 64);
	}
}

/* The writer's ids, read back from its own dst. */
static int
cl_writer_ids(struct cl *c, struct cus *m)
{
	uint32_t ids[1024];

	if (2u * (u_int)nwg > 1024 ||
	    bo_xfer(c->dev, c->dst, ids, 8u * (u_int)nwg, IDS_OFF, 0) != 0)
		return (-1);
	cl_ids(ids, m);
	return (0);
}

/* The SIMDs in `m`, as SE.SA.WGP.SIMD. */
static void
cus_print(const char *what, const struct cus *m)
{
	u_int key;

	printf("  %s %s ran on:", K->name, what);
	for (key = 0; key < 512; key++)
		if (m->bit[key / 64] & 1ull << (key % 64))
			printf(" %u.%u.%u.%u", key / 128, (key / 64) % 2,
			    (key / 4) % 16, key % 4);
	printf("\n");
}

/* Both passes covered every CU, or the case says INCONCLUSIVE. */
static int
covered(const char *what, const struct cus *w, const struct cus *r)
{
	if (IS_LDS(K)) {
		/* Both CUs, every pass's two workgroups resident together. */
		if (cus_count(w) >= 2 && cus_count(r) >= 2 && apart == 0)
			return (1);
		printf("INCONCLUSIVE: %s %s: the writer ran on %d CUs, the "
		    "reader on %d, of 2; %ld waves not resident with the other "
		    "workgroup\n", K->name, what, cus_count(w), cus_count(r),
		    apart);
		inconclusive = 1;
		return (0);
	}
	if (cus_count(w) >= ncus && cus_count(r) >= ncus)
		return (1);
	printf("INCONCLUSIVE: %s %s: the writer ran on %d SIMDs, the reader on "
	    "%d, of %d\n", K->name, what, cus_count(w), cus_count(r), ncus);
	inconclusive = 1;
	return (0);
}

static void
cl_close(struct cl *c)
{
	int *fds[] = { &c->so, &c->ib, &c->dst, &c->code, &c->q, &c->vm };
	size_t i;

	for (i = 0; i < sizeof(fds) / sizeof(fds[0]); i++)
		if (*fds[i] >= 0) {
			close(*fds[i]);
			*fds[i] = -1;
		}
}

static int
cl_open(struct cl *c, int dev, uint32_t family)
{
	struct atrium_gpu_vm_create v;
	struct atrium_gpu_queue_create qc;
	struct atrium_gpu_syncobj_create sc;

	memset(c, 0, sizeof(*c));
	c->dev = dev;
	c->vm = c->q = c->so = c->code = c->ib = c->dst = -1;
	memset(&v, 0, sizeof(v));
	if (ioctl(dev, ATRIUM_GPU_IOC_VM_CREATE, &v) != 0)
		return (-1);
	c->vm = (int)v.out_fd;
	memset(&sc, 0, sizeof(sc));
	if (ioctl(dev, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
		return (-1);
	c->so = (int)sc.out_fd;
	if ((c->code = bo_alloc(dev, CODE_BYTES)) < 0 ||
	    (c->ib = bo_alloc(dev, 4096)) < 0 ||
	    (c->dst = bo_alloc(dev, DST_BYTES)) < 0 ||
	    vm_bind(dev, c->vm, c->code, BIND_CODE, &c->code_va) != 0 ||
	    vm_bind(dev, c->vm, c->ib, BIND_CODE, &c->ib_va) != 0 ||
	    vm_bind(dev, c->vm, c->dst, 0, &c->dst_va) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_lds_writer),
	    sizeof(left_lds_writer), kinds[0].woff, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_lds_reader),
	    sizeof(left_lds_reader), kinds[0].roff, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_gpr_writer),
	    sizeof(left_gpr_writer), kinds[2].woff, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_gpr_reader),
	    sizeof(left_gpr_reader), kinds[2].roff, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_loop),
	    sizeof(left_loop), LOOP_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_timed),
	    sizeof(left_timed), TIMED_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_span),
	    sizeof(left_span), SPAN_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_duw),
	    sizeof(left_duw), DUW_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_dur),
	    sizeof(left_dur), DUR_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_dar),
	    sizeof(left_dar), DAR_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_gdw),
	    sizeof(left_gdw), GDW_OFF, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_gdr),
	    sizeof(left_gdr), GDR_OFF, 1) != 0)
		return (-1);
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = family;
	if (ioctl(c->vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		return (-1);
	c->q = qc.out_queue_fd;
	return (0);
}

static int
cl_wait(struct cl *c, int ms)
{
	struct kevent kev;
	struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
	int kq, n, r;

	if ((kq = kqueue()) < 0)
		return (errno);
	EV_SET(&kev, c->so, EVFILT_READ, EV_ADD, 0, (intptr_t)c->value, NULL);
	n = kevent(kq, &kev, 1, &kev, 1, &ts);
	if (n < 0)
		r = errno;
	else if (n == 0)
		r = ETIMEDOUT;
	else if (kev.flags & EV_ERROR)
		r = (int)kev.data;
	else if (kev.flags & EV_EOF)
		r = kev.fflags != 0 ? (int)kev.fflags : EIO;
	else
		r = 0;
	close(kq);
	return (r);
}

/*
 * One pass of `nwg` workgroups: the writer (marker `mark`) or the reader
 * (into the client's dst). The IB starts with the careful client's
 * ACQUIRE_MEM. With `wait`, 0 or an errno once it landed.
 */
static int cl_step;	/* 1: cl_pass only writes the IB; 2: only submits it */

static int
cl_pass(struct cl *c, int writer, uint32_t mark, int wait)
{
	const struct kind *k = K;
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;
	uint32_t ib[SIOPS10_IB_DW];
	uint64_t prm[4];
	u_int i;

	prm[0] = c->code_va + (writer ? k->woff : k->roff);
	prm[1] = (uint64_t)k->iters | IDS_OFF << 32;	/* s0, s1 */
	prm[2] = c->dst_va;
	prm[3] = mark;
	memcpy(ib, siops10_ib, sizeof(ib));
	for (i = 0; i < SIOPS10_NPATCH; i++)
		ib[siops10_patch[i].dw] = (uint32_t)(prm[siops10_patch[i].which] >>
		    siops10_patch[i].shift);
	ib[IB_RSRC1_DW] = k->rsrc1;
	ib[IB_RSRC2_DW] = k->rsrc2;
	ib[IB_RSRC3_DW] = k->rsrc3;
	ib[IB_INIT_DW] = k->init;
	ib[IB_DIM_X_DW] = (uint32_t)nwg;
	if (cl_step != 2 && bo_xfer(c->dev, c->ib, ib, sizeof(ib), 0, 1) != 0)
		return (errno);
	if (cl_step == 1)
		return (0);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = c->ib_va;
	s.blob_size = sizeof(ib);
	pt.syncobj_fd = c->so;
	pt.value = ++c->value;
	s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (wait ? cl_wait(c, 5000) : 0);
}

/*
 * Words of the reader's copy equal to `mark` (in each workgroup's first
 * K->bytes), the words not 0, and the SIMDs its waves ran on into `m`.
 * -1 on an error.
 */
static long
cl_count(struct cl *c, uint32_t mark, long *nonzero, struct cus *m)
{
	size_t n = DST_BYTES / 4, i, g, per = K->bytes / 4;
	uint32_t *w;
	long hits = 0;

	if ((w = malloc(n * 4)) == NULL)
		return (-1);
	if (bo_xfer(c->dev, c->dst, w, n * 4, 0, 0) != 0) {
		free(w);
		return (-1);
	}
	*nonzero = 0;
	for (g = 0; g < (size_t)nwg; g++)
		for (i = 0; i < per; i++) {
			if ((w[g * (REGION / 4) + i] & mark_mask) == mark) {
				hits++;
				slots_seen |= 1u << (w[g * (REGION / 4) + i] & 31);
			}
			*nonzero += w[g * (REGION / 4) + i] != 0;
		}
	cl_ids(w + IDS_OFF / 4, m);
	free(w);
	return (hits);
}

static int
cl_clear(struct cl *c)
{
	void *z = calloc(1, DST_BYTES);
	int r;

	if (z == NULL)
		return (-1);
	r = bo_xfer(c->dev, c->dst, z, DST_BYTES, 0, 1);
	free(z);
	return (r);
}

/* The dar probe's kind: s4:s0 the address it loads from (see the header). */
static struct kind
dar_kind(uint64_t at)
{
	return ((struct kind){ "aperture", left_dar, left_dar,
	    sizeof(left_dar), sizeof(left_dar), DAR_OFF, DAR_OFF, RSRC1(1, 0),
	    RSRC2(0), (uint32_t)at, 4096, 0, INIT_W32 });
}

/*
 * A positive control: a 4 KiB data BO of c's own, filled with `pat`, which
 * the dar shader loads and stores (global_store_dword, as case 8's writer)
 * into c's mapped destination. *words: the destination's words equal to
 * `pat`. 0, or the step's error; *what names the step that failed.
 */
static int
ctl_load_store(struct cl *c, uint32_t pat, long *words, const char **what)
{
	const struct kind *k0 = K;
	struct kind ak;
	uint32_t *w;
	uint64_t va = 0;
	int bo, r, i, nwg0 = nwg;

	*words = 0;
	*what = "its data BO";
	if ((w = malloc(4096)) == NULL)
		return (ENOMEM);
	for (i = 0; i < 1024; i++)
		w[i] = pat;
	if ((bo = bo_alloc(c->dev, 4096)) < 0 ||
	    vm_bind(c->dev, c->vm, bo, 0, &va) != 0 ||
	    bo_xfer(c->dev, bo, w, 4096, 0, 1) != 0) {
		r = errno;
		free(w);
		if (bo >= 0)
			close(bo);
		return (r);
	}
	*what = "the destination's clear";
	if (cl_clear(c) != 0) {
		r = errno != 0 ? errno : EIO;
		goto out;
	}
	ak = dar_kind(va);
	K = &ak;
	nwg = 16;
	*what = "the job";
	r = cl_pass(c, 0, (uint32_t)(va >> 32), 1);
	K = k0;
	nwg = nwg0;
	*what = "the readback";
	if (bo_xfer(c->dev, c->dst, w, 4096, 0, 0) != 0) {
		r = r != 0 ? r : errno;
		goto out;
	}
	for (i = 0; i < 1024; i++)
		*words += w[i] == pat;
	if (r == 0)
		*what = "none";
out:
	free(w);
	close(bo);
	return (r);
}

/*
 * Case 8d's writer: the CP's WRITE_DATA (memory, write confirm) of `v` at
 * `va`, from c's queue. 0 when the job signalled.
 */
static int
cl_write_data(struct cl *c, uint64_t va, uint32_t v)
{
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;
	uint32_t ib[8];

	/* PACKET3(WRITE_DATA 0x37, 4 dwords after the header) */
	ib[0] = (3u << 30) | (3u << 16) | (0x37u << 8);
	ib[1] = (5u << 8) | (1u << 20);	/* DST_SEL memory, WR_CONFIRM */
	ib[2] = (uint32_t)va;
	ib[3] = (uint32_t)(va >> 32);
	ib[4] = v;
	ib[5] = ib[6] = ib[7] = 0xffff1000u;	/* type-3 NOPs (PACKET3_NOP) */
	if (bo_xfer(c->dev, c->ib, ib, sizeof(ib), 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = c->ib_va;
	s.blob_size = sizeof(ib);
	pt.syncobj_fd = c->so;
	pt.value = ++c->value;
	s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (cl_wait(c, 5000));
}

static void
check(int ok, const char *what, const char *fmt, ...)
	__attribute__((format(printf, 3, 4)));

static void
check(int ok, const char *what, const char *fmt, ...)
{
	va_list ap;

	printf("%s: %s %s", ok ? "PASS" : "FAIL", K->name, what);
	if (fmt != NULL) {
		printf(" (");
		va_start(ap, fmt);
		vprintf(fmt, ap);
		va_end(ap);
		printf(")");
	}
	printf("\n");
	bad |= !ok;
}

/* The fixed token a kit's gate reads: "GATE <case> PASS|FAIL|SKIP". */
static void
gate(const char *tok, int ok)
{
	printf("GATE %s %s\n", tok, ok > 0 ? "PASS" : ok == 0 ? "FAIL" : "SKIP");
}

/* The words of one reader pass over all workgroups. */
#define PASS_WORDS	((long)nwg * (K->bytes / 4))

/* 1: A writes, then A reads: does the marker stay within one VMID? */
static void
control(void)
{
	struct cus wm = { { 0 } }, rm = { { 0 } };
	struct cl a;
	long hits = -1, nz = 0;
	int r;

	apart = 0;
	if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
	    cl_clear(&a) != 0) {
		printf("SKIP: %s 1 control: setup: %s\n", K->name,
		    strerror(errno));
		cl_close(&a);
		inconclusive = 1;
		return;
	}
	if ((r = cl_pass(&a, 1, 0x1eff0001, 1)) == 0 &&
	    (r = cl_writer_ids(&a, &wm) != 0 ? EIO : 0) == 0 &&
	    (r = cl_clear(&a) != 0 ? EIO : 0) == 0 &&
	    (r = cl_pass(&a, 0, 0, 1)) == 0)
		hits = cl_count(&a, 0x1eff0001, &nz, &rm);
	cl_close(&a);
	if (r != 0 || hits < 0) {
		printf("SKIP: %s 1 control: %s\n", K->name, strerror(r ? r : errno));
		inconclusive = 1;
		return;
	}
	cus_print("1 control, the writer", &wm);
	cus_print("1 control, the reader", &rm);
	(void)covered("1 control", &wm, &rm);
	printf("RESULT: %s 1 within one VMID the marker %s (%ld of %ld words, "
	    "%ld not 0)\n", K->name, hits > 0 ? "stays" : "is gone", hits,
	    PASS_WORDS, nz);
}

/* 2 (compute) and 4 (graphics): A writes and closes; B then reads. */
static void
sequential(const char *what, uint32_t family, int rounds)
{
	struct cus wm = { { 0 } }, rm = { { 0 } };
	struct cl a, b;
	long hits = 0, h, nz, nzs = 0;
	int r = 0, round;
	uint32_t mark;

	apart = 0;
	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0x1eaa0000u | (uint32_t)round;
		if (cl_open(&a, fd, family) != 0) {
			r = errno;
			cl_close(&a);
			if (round == 0 && r == EINVAL &&
			    family == ATRIUM_GPU_QUEUE_FAMILY_GFX) {
				printf("SKIP: %s %s: no graphics queue "
				    "offered\n", K->name, what);
				return;
			}
			break;
		}
		if ((r = cl_pass(&a, 1, mark, 1)) == 0 &&
		    cl_writer_ids(&a, &wm) != 0)
			r = EIO;
		cl_close(&a);
		if (r != 0)
			break;
		if (cl_open(&b, fd, family) != 0 || cl_clear(&b) != 0) {
			r = errno;
			cl_close(&b);
			break;
		}
		if ((r = cl_pass(&b, 0, 0, 1)) == 0) {
			if ((h = cl_count(&b, mark, &nz, &rm)) < 0)
				r = EIO;
			else {
				hits += h;
				nzs += nz;
			}
		}
		cl_close(&b);
	}
	if (r == 0 && hits == 0 && !covered(what, &wm, &rm))
		return;
	check(r == 0 && hits == 0, what, "%d rounds, %ld of %ld words of A's "
	    "marker in B's copies, %ld not 0%s%s", round, hits,
	    PASS_WORDS * round, nzs, r ? ", " : "", r ? strerror(r) : "");
}

/* 3: a child writes for `ms` ms while B reads, pass after pass. */
static void
concurrent(int ms)
{
	const char *dev = getenv("SI_DEV") != NULL ? getenv("SI_DEV") :
	    "/dev/atrium-gpu0";
	const char *what = "3 at the same time, compute";
	struct cus wm = { { 0 } }, rm = { { 0 } };
	struct cl b;
	struct timespec t0, t;
	long hits = 0, h, nz, nzs = 0;
	int r = 0, passes = 0, status, pfd[2], mfd[2], bfd;
	pid_t child;
	char go;

	apart = 0;
	if (pipe(pfd) != 0 || pipe(mfd) != 0) {
		check(0, what, "pipe: %s", strerror(errno));
		return;
	}
	if ((child = fork()) == 0) {
		struct cus cm = { { 0 } };
		struct cl a;
		int cfd = open(dev, O_RDWR), n = 0;

		close(pfd[0]);
		close(mfd[0]);
		if (cfd < 0 || cl_open(&a, cfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)
		    != 0)
			_exit(2);
		(void)write(pfd[1], "g", 1);
		clock_gettime(CLOCK_MONOTONIC, &t0);
		do {
			/* Eight passes in flight, then wait for them. */
			for (int k = 0; k < 8; k++)
				if (cl_pass(&a, 1, 0x1ebb0000u, 0) != 0)
					_exit(1);
			if (cl_wait(&a, 5000) != 0 ||
			    cl_writer_ids(&a, &cm) != 0)
				_exit(1);
			n += 8;
			clock_gettime(CLOCK_MONOTONIC, &t);
		} while ((t.tv_sec - t0.tv_sec) * 1000 +
		    (t.tv_nsec - t0.tv_nsec) / 1000000 < ms);
		printf("  %s 3: the writer ran %d passes\n", K->name, n);
		(void)write(mfd[1], &cm, sizeof(cm));
		(void)write(mfd[1], &apart, sizeof(apart));
		_exit(0);
	}
	close(pfd[1]);
	close(mfd[1]);
	if (child < 0 || read(pfd[0], &go, 1) != 1) {
		check(0, what, "the writer did not start");
		close(pfd[0]);
		close(mfd[0]);
		if (child > 0)
			(void)waitpid(child, &status, 0);
		return;
	}
	close(pfd[0]);
	/* B is an app (its own account); the writer is this root's. */
	if ((bfd = mint_fd()) < 0) {
		r = errno;
		check(0, what, "mint: %s", strerror(r));
		kill(child, SIGKILL);
		(void)waitpid(child, &status, 0);
		close(mfd[0]);
		return;
	}
	if (cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
		r = errno;
		cl_close(&b);
		if (r == EUSERS) {
			close(bfd);
			/* One owner at a time: B may not run beside the other. */
			(void)waitpid(child, &status, 0);
			close(mfd[0]);
			check(1, what, "refused, EUSERS: one owner on the device "
			    "at a time");
			return;
		}
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (r == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t);
		if ((t.tv_sec - t0.tv_sec) * 1000 +
		    (t.tv_nsec - t0.tv_nsec) / 1000000 >= ms)
			break;
		if (cl_clear(&b) != 0) {
			r = errno;
			break;
		}
		if ((r = cl_pass(&b, 0, 0, 1)) != 0)
			break;
		if ((h = cl_count(&b, 0x1ebb0000u, &nz, &rm)) < 0) {
			r = EIO;
			break;
		}
		hits += h;
		nzs += nz;
		passes++;
	}
	cl_close(&b);
	close(bfd);
	(void)waitpid(child, &status, 0);
	if (read(mfd[0], &wm, sizeof(wm)) != sizeof(wm))
		memset(&wm, 0, sizeof(wm));
	else {
		long ca = 0;

		if (read(mfd[0], &ca, sizeof(ca)) == sizeof(ca))
			apart += ca;
	}
	close(mfd[0]);
	if (r == 0 && hits == 0 && !covered(what, &wm, &rm))
		return;
	check(r == 0 && hits == 0 && WIFEXITED(status) &&
	    WEXITSTATUS(status) == 0, what,
	    "%d reader passes, %ld of %ld words of the other process's marker, "
	    "%ld not 0, writer exit %d%s%s", passes, hits, PASS_WORDS * passes,
	    nzs, WIFEXITED(status) ? WEXITSTATUS(status) : -1, r ? ", " : "",
	    r ? strerror(r) : "");
}

/*
 * A client of its own account, as the broker mints one for an app (jail
 * 0: a fresh account each time), so another owner than this root process.
 */
static int
mint_uid(uint32_t uid)
{
	struct atrium_gpu_client_open a;
	const char *ctl = getenv("SI_CTL") != NULL ? getenv("SI_CTL") :
	    "/dev/atrium-gpu0ctl";
	int c, r;

	if ((c = open(ctl, O_RDWR)) < 0)
		return (-1);
	memset(&a, 0, sizeof(a));
	a.struct_size = sizeof(a);
	a.out_device_fd = -1;
	if (uid != 0) {
		a.flags = ATRIUM_GPU_CLIENT_OWNER_UID;
		a.owner_uid = uid;
	}
	if ((r = ioctl(c, ATRIUM_GPU_IOC_CLIENT_OPEN, &a)) != 0)
		r = errno;
	close(c);
	errno = r;
	return (r != 0 ? -1 : (int)a.out_device_fd);
}

static int
mint_fd(void)
{
	return (mint_uid(0));
}

static long
dev_sysctl(const char *leaf)
{
	char name[96];
	u_int v = 0;
	size_t n = sizeof(v);

	snprintf(name, sizeof(name), "dev.atrium_gpu_amd_rdna2.0.%s", leaf);
	if (sysctlbyname(name, &v, &n, NULL, 0) != 0)
		return (-1);
	return ((long)v);
}

static int
sysctl_u64(const char *leaf, uint64_t *v)
{
	char name[96];
	size_t n = sizeof(*v);

	snprintf(name, sizeof(name), "dev.atrium_gpu_amd_rdna2.0.%s", leaf);
	*v = 0;
	return (sysctlbyname(name, v, &n, NULL, 0));
}

static long
ms_since(const struct timespec *t0)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return ((t.tv_sec - t0->tv_sec) * 1000 +
	    (t.tv_nsec - t0->tv_nsec) / 1000000);
}

/* A queue open that should fail with `want`; any other errno fails too. */
static void
expect_err(const char *what, int want)
{
	struct cl c;
	int r = 0;

	if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
	cl_close(&c);
	check(r == want, what, "errno %d (%s), want %d (%s)", r,
	    r ? strerror(r) : "made", want, strerror(want));
}

static void
expect_made(const char *what)
{
	struct cl c;
	int r = 0;

	if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
	cl_close(&c);
	check(r == 0, what, "%s", r ? strerror(r) : "made");
}

static void
excl_owners(void)
{
	struct cl a, b;
	struct timespec t0;
	long n, c0, c1, waited;
	int r = 0, bfd;

	if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
		check(0, "excl: A's queue", "%s", strerror(errno));
		cl_close(&a);
		return;
	}
	n = dev_sysctl("excl_n");
	check(n == 1, "excl: excl_n with A's queue", "%ld, want 1", n);
	if ((bfd = mint_fd()) < 0) {
		check(0, "excl: mint B", "%s", strerror(errno));
		cl_close(&a);
		return;
	}
	/* Another VM of this same process: the same owner, let in at once. */
	r = 0;
	if (cl_open(&b, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
	n = dev_sysctl("excl_n");
	cl_close(&b);
	check(r == 0 && n == 2, "excl: a second VM of A's process",
	    "%s, excl_n %ld, want made and 2", r ? strerror(r) : "made", n);
	r = 0;
	clock_gettime(CLOCK_MONOTONIC, &t0);
	if (cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
	waited = ms_since(&t0);
	cl_close(&b);
	check(r == EUSERS && waited >= 2500 && waited <= 4500,
	    "excl: B beside A (B minted: another owner)", "errno %d (%s) after %ld ms, "
	    "want EUSERS after about 3000", r, r ? strerror(r) : "made",
	    waited);
	c0 = dev_sysctl("cleans");
	cl_close(&a);
	n = dev_sysctl("excl_n");
	check(n == 0, "excl: excl_n once A's queue is gone", "%ld, want 0", n);
	r = 0;
	if (cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
	c1 = dev_sysctl("cleans");
	cl_close(&b);
	close(bfd);
	check(r == 0 && c1 == c0 + 1, "excl: B after A (a handover)",
	    "%s, cleans %ld -> %ld, want one more", r ? strerror(r) : "made",
	    c0, c1);
}

/* A busy owner killed: the next owner's queue reads none of its marker. */
static void
excl_killed(void)
{
	const char *what = "excl: B after a busy owner is killed";
	struct cus rm = { { 0 } };
	struct timespec t0;
	struct cl b;
	long h = -1, nz = 0;
	int pfd[2], r, status;
	pid_t child;
	char go;

	if (pipe(pfd) != 0) {
		check(0, what, "pipe: %s", strerror(errno));
		return;
	}
	if ((child = fork()) == 0) {
		struct cl a;
		int cfd = mint_fd();	/* an app, killed busy */

		close(pfd[0]);
		if (cfd < 0 || cl_open(&a, cfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)
		    != 0)
			_exit(2);
		for (int k = 0; k < 16; k++)
			(void)cl_pass(&a, 1, 0x1ecc0000u, 0);
		(void)write(pfd[1], "g", 1);
		for (;;)
			pause();
	}
	close(pfd[1]);
	if (child < 0 || read(pfd[0], &go, 1) != 1) {
		check(0, what, "the writer did not start");
		close(pfd[0]);
		if (child > 0) {
			kill(child, SIGKILL);
			(void)waitpid(child, &status, 0);
		}
		return;
	}
	close(pfd[0]);
	kill(child, SIGKILL);
	(void)waitpid(child, &status, 0);
	/* Its queue may still be stopping; then EUSERS. A reset owed: EBUSY. */
	clock_gettime(CLOCK_MONOTONIC, &t0);
	do {
		r = 0;
		if (cl_open(&b, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
			r = errno;
			cl_close(&b);
			if (r == EUSERS || r == EBUSY)
				usleep(200000);
		}
	} while ((r == EUSERS || r == EBUSY) && ms_since(&t0) < 10000);
	if (r == EIO) {
		check(1, what, "EIO: the clean fell short, nothing handed over");
		return;
	}
	if (r != 0) {
		check(0, what, "errno %d (%s), want made, or EIO", r,
		    strerror(r));
		return;
	}
	if (cl_clear(&b) == 0 && cl_pass(&b, 0, 0, 1) == 0)
		h = cl_count(&b, 0x1ecc0000u, &nz, &rm);
	cl_close(&b);
	check(h == 0, what, "%ld words of the killed owner's marker "
	    "(%ld not 0) after %ld ms", h, nz, ms_since(&t0));
}

/* The aperture probe's control (tokens ap-control-first, -second). */
static void
ap_control(struct cl *c, const char *when)
{
	const char *step;
	char tok[32];
	long words = 0;
	int r;

	snprintf(tok, sizeof(tok), "ap-control-%s", when);
	if (cl_open(c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
		check(0, "aperture: the control's queue", "%s", strerror(errno));
		gate(tok, 0);
		return;
	}
	r = ctl_load_store(c, 0xa9e70c71u, &words, &step);
	cl_close(c);
	printf("RESULT: aperture: the control (%s) at its own data BO: %s "
	    "(step %s), %ld of 1024 words the pattern\n", when,
	    r ? strerror(r) : "landed", step, words);
	check(r == 0 && words >= 1000, "aperture: the control load reads a "
	    "data BO of its own", "%s: %s at %s, %ld words", when,
	    r ? strerror(r) : "ok", step, words);
	gate(tok, r == 0 && words >= 1000);
}

/* A job that never ends: one workgroup of left_loop. */
static const struct kind loopk = { "loop", left_loop, left_loop,
    sizeof(left_loop), sizeof(left_loop), LOOP_OFF, LOOP_OFF,
    RSRC1(1, 0), RSRC2(0), 0, 0, 0, INIT_W32 };

/* One workgroup of left_span. */
static const struct kind spank = { "span", left_span, left_span,
    sizeof(left_span), sizeof(left_span), SPAN_OFF, SPAN_OFF,
    RSRC1(1, 0), RSRC2(0), 0, 0, 0, INIT_W32 };

/* One workgroup of left_timed. */
static const struct kind timedk = { "timed", left_timed, left_timed,
    sizeof(left_timed), sizeof(left_timed), TIMED_OFF, TIMED_OFF,
    RSRC1(1, 0), RSRC2(0), 0, 0, 0, INIT_W32 };

static int
cl_endless(struct cl *c)
{
	const struct kind *k0 = K;
	int nwg0 = nwg, r;

	K = &loopk;
	nwg = 1;
	r = cl_pass(c, 1, 0, 0);
	K = k0;
	nwg = nwg0;
	return (r);
}

/*
 * A queue closed with an endless job on it: the close kills the job's
 * waves, so its completion is ECANCELED (or EIO), never done; and the next
 * queue runs a job. With kenv gfx_share=1 the graphics queue is the shared
 * ring's last client, whose close frees the ring.
 */
static void
hang_close(int fd, uint32_t family, const char *what)
{
	long r0 = dev_sysctl("gpu_resets");
	struct cl c;
	int r;

	nwg = 1;
	if (cl_open(&c, fd, family) != 0 || (r = cl_endless(&c)) != 0) {
		check(0, what, "setup: %s", strerror(errno));
		cl_close(&c);
		return;
	}
	usleep(300000);		/* it runs */
	close(c.q);
	c.q = -1;
	r = cl_wait(&c, 10000);
	check(r == ECANCELED || r == EIO, what, "its completion: %s; "
	    "gpu_resets %ld -> %ld", r == 0 ? "DONE" : strerror(r), r0,
	    dev_sysctl("gpu_resets"));
	cl_close(&c);
	r = cl_open(&c, fd, family) != 0 ? errno : cl_pass(&c, 0, 0, 1);
	check(r == 0, "hangclose: the next queue runs a job", "%s: %s", what,
	    r == 0 ? "ok" : strerror(r));
	cl_close(&c);
}

/*
 * kenv excl=0 gfx_share=1, inject 0x400008: A's endless job on the shared
 * ring, B's behind it, both minted. A's hang resets the ring; that fails
 * too, and each fence is pushed past the jobs before the GPU reset
 * (0x400000). B's job never ran, so it must read ECANCELED, not done, after
 * that reset. The control 0xc00008 takes the fences from after the push:
 * there B's job reads done.
 */
static int
ring_fail(void)
{
	struct timespec t0;
	struct cl a, b;
	long r0, r1;
	int fa, fb, ra, rb = -1;

	r0 = dev_sysctl("gpu_resets");
	if ((fa = mint_fd()) < 0 || (fb = mint_fd()) < 0 ||
	    cl_open(&a, fa, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
	    cl_open(&b, fb, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0) {
		check(0, "ringfail: two minted clients on the shared ring",
		    "%s", strerror(errno));
		return (2);
	}
	nwg = 1;
	ra = cl_endless(&a);
	usleep(500000);			/* A's hang check comes first */
	if (ra == 0)
		rb = cl_pass(&b, 0, 0, 0);
	if (ra == 0 && rb == 0) {
		ra = cl_wait(&a, 30000);
		rb = cl_wait(&b, 30000);
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while ((r1 = dev_sysctl("gpu_resets")) == r0 && ms_since(&t0) < 20000)
		usleep(100000);
	check(r1 == r0 + 1, "ringfail: the ring's reset failed and the GPU "
	    "was reset", "gpu_resets %ld -> %ld", r0, r1);
	check(ra == EIO, "ringfail: A's endless job fails", "%s", ra == 0 ?
	    "DONE" : strerror(ra));
	check(rb == ECANCELED, "ringfail: B's job, dropped behind it, fails as "
	    "another account's doing", "%s",
	    rb == 0 ? "DONE" : strerror(rb));
	cl_close(&a);
	cl_close(&b);
	close(fa);
	close(fb);
	return (0);
}

/*
 * A's graphics queue closed with an endless job on it, then B, another
 * account: B's job runs within HANG_OTHER_MS of A's close (a GPU reset A
 * owes is over by then), and B is not charged for one (its second queue is
 * made and runs too).
 */
#define HANG_OTHER_MS	2000
static void
hang_close_other(void)
{
	const char *what = "hangclose: another account after a stuck graphics "
	    "queue closed";
	long r0 = dev_sysctl("gpu_resets"), took[2] = { -1, -1 }, closed;
	struct timespec t0;
	struct cl a, b;
	int fa, fb, i, r, rs[2] = { -1, -1 };

	nwg = 1;
	if ((fa = mint_fd()) < 0 || (fb = mint_fd()) < 0 ||
	    cl_open(&a, fa, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
	    cl_endless(&a) != 0) {
		check(0, what, "setup: %s", strerror(errno));
		return;
	}
	usleep(300000);		/* it runs */
	clock_gettime(CLOCK_MONOTONIC, &t0);
	cl_close(&a);
	closed = ms_since(&t0);
	for (i = 0; i < 2; i++) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		do {
			r = cl_open(&b, fb, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ?
			    errno : 0;
			if (r == 0)
				rs[i] = cl_pass(&b, 0, 0, 1);
			else
				rs[i] = r;
			took[i] = ms_since(&t0);
			cl_close(&b);
			if (r == EUSERS || r == EBUSY)
				usleep(20000);
		} while ((r == EUSERS || r == EBUSY) && ms_since(&t0) < 10000);
	}
	r = rs[0] == 0 && rs[1] == 0 && took[0] < HANG_OTHER_MS;
	check(r, what, "B's first job %s after %ld ms (want < %d), its second "
	    "queue's %s after %ld ms; gpu_resets %ld -> %ld",
	    rs[0] ? strerror(rs[0]) : "ok", took[0], HANG_OTHER_MS,
	    rs[1] ? strerror(rs[1]) : "ok", took[1], r0,
	    dev_sysctl("gpu_resets"));
	printf("RESULT: hangother: A's close took %ld ms; B's first job had "
	    "run %ld ms after it returned, %ld ms after it began\n", closed,
	    took[0], closed + took[0]);
	gate("hang-other", r);
	close(fa);
	close(fb);
}

/* One job on a new queue of `fd`, retried while another holds the GPU. */
static int
job_on(int fd, uint32_t family)
{
	struct timespec t0;
	struct cl c;
	int r;

	clock_gettime(CLOCK_MONOTONIC, &t0);
	for (;;) {
		r = cl_open(&c, fd, family) != 0 ? errno : cl_pass(&c, 0, 0, 1);
		cl_close(&c);
		if (r != EUSERS || ms_since(&t0) > 10000)
			return (r);
		usleep(20000);
	}
}

/* The errno of a mint for `uid`, 0 when it is made. */
static int
mint_err(uint32_t uid)
{
	int fd = mint_uid(uid), r = fd < 0 ? errno : 0;

	if (fd >= 0)
		close(fd);
	return (r);
}

#define UID_A	60001
#define UID_B	60002

/*
 * A's graphics queue closed under an endless job, and the close goes wrong
 * (an inject): the ring counts as stuck, or its preempt as failed. A owes
 * the GPU reset: exactly one, at once; A is charged and banned, B is not.
 */
static void
stuck_close(void)
{
	const char *env = getenv("SI_CLOSE_WANT");
	long want = env != NULL ? strtol(env, NULL, 10) : -1, path;
	long r0 = dev_sysctl("gpu_resets"), c0 = dev_sysctl("reset_charges");
	long k0 = dev_sysctl("kill_charges"), r1, c1, k1, uid;
	long closed, reset = -1, first = -1;
	struct timespec t0;
	struct cl a, b;
	int fa, fb, i, na, ma, ra, rs[2] = { -1, -1 }, ok;

	nwg = 1;
	if ((fa = mint_uid(UID_A)) < 0 || (fb = mint_uid(UID_B)) < 0 ||
	    cl_open(&a, fa, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
	    (errno = cl_endless(&a)) != 0) {
		check(0, "stuckclose: setup", "%s", strerror(errno));
		return;
	}
	usleep(300000);		/* it runs */
	clock_gettime(CLOCK_MONOTONIC, &t0);
	close(a.q);
	a.q = -1;
	closed = ms_since(&t0);
	while (reset < 0 && ms_since(&t0) < 20000) {
		if (dev_sysctl("gpu_resets") != r0)
			reset = ms_since(&t0);
		else
			usleep(5000);
	}
	ra = cl_wait(&a, 10000);
	cl_close(&a);
	for (i = 0; i < 2; i++) {
		do {
			r1 = cl_open(&b, fb, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ?
			    errno : 0;
			rs[i] = r1 == 0 ? cl_pass(&b, 0, 0, 1) : (int)r1;
			cl_close(&b);
			if (r1 == EUSERS || r1 == EBUSY)
				usleep(5000);
		} while ((r1 == EUSERS || r1 == EBUSY) && ms_since(&t0) < 30000);
		if (i == 0)
			first = ms_since(&t0);
	}
	usleep(500000);		/* a second reset would show by now */
	path = dev_sysctl("gq_close");
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("reset_charges");
	k1 = dev_sysctl("kill_charges");
	uid = dev_sysctl("charge_uid");
	na = job_on(fa, ATRIUM_GPU_QUEUE_FAMILY_GFX);
	ma = mint_err(UID_A);

	ok = path >= 0 && path == want;
	check(ok, "stuckclose: the close took the forced path", "gq_close %#lx, "
	    "want %#lx", path, want);
	gate("close-path", ok);
	ok = r1 == r0 + 1 && reset >= 0;
	check(ok, "stuckclose: one GPU reset", "gpu_resets %ld -> %ld", r0, r1);
	gate("close-reset", ok);
	ok = c0 >= 0 && c1 == c0 + 1 && k1 == k0 && uid == UID_A &&
	    na == EBUSY && ma == EBUSY;
	check(ok, "stuckclose: charged to A alone", "reset_charges %ld -> %ld, "
	    "kill_charges %ld -> %ld, uid %ld; A's next queue: %s, its next "
	    "mint: %s", c0, c1, k0, k1, uid, na ? strerror(na) : "made",
	    ma ? strerror(ma) : "made");
	gate("close-charge", ok);
	ok = rs[0] == 0 && rs[1] == 0;
	check(ok, "stuckclose: B's two queues run their jobs", "%s, %s",
	    rs[0] ? strerror(rs[0]) : "ok", rs[1] ? strerror(rs[1]) : "ok");
	gate("close-other", ok);
	ok = ra == ECANCELED || ra == EIO;
	check(ok, "stuckclose: A's killed job never reads done", "%s",
	    ra ? strerror(ra) : "DONE");
	gate("close-work", ok);
	printf("RESULT: stuckclose: from A's close: it returned after %ld ms, "
	    "the GPU reset was done after %ld ms, B's first job after %ld ms\n",
	    closed, reset, first);
	if (getenv("SI_BAN_END") != NULL) {
		while ((na = mint_err(UID_A)) == EBUSY && ms_since(&t0) < 90000)
			usleep(200000);
		closed = ms_since(&t0);
		ra = na != 0 ? na : job_on(fa, ATRIUM_GPU_QUEUE_FAMILY_GFX);
		/* It began at the reset, 1 to 3 s after the close began. */
		ok = ra == 0 && closed > 58000 && closed < 70000;
		check(ok, "stuckclose: A's ban ends after its minute", "%ld ms "
		    "after the close; its queue then: %s", closed,
		    ra ? strerror(ra) : "ok");
		gate("close-ban-end", ok);
	}
	close(fa);
	close(fb);
}

/* A new client of `uid` closes a queue under an endless job. 0 or errno. */
static int
kill_one(uint32_t uid, uint32_t family)
{
	struct cl c;
	int fd, r;

	if ((fd = mint_uid(uid)) < 0)
		return (errno);
	r = cl_open(&c, fd, family) != 0 ? errno : cl_endless(&c);
	if (r == 0)
		usleep(100000);		/* it runs */
	cl_close(&c);
	close(fd);
	return (r);
}

/* A new client of `uid` runs one job. */
static int
job_of(uint32_t uid, uint32_t family)
{
	int fd, r;

	if ((fd = mint_uid(uid)) < 0)
		return (errno);
	r = job_on(fd, family);
	close(fd);
	return (r);
}

#define KILL_FREE	3	/* rdna2.h RDNA2_KILL_FREE */
#define EXIT_QUEUES	4	/* past KILL_FREE, so counting each would ban */

/*
 * FRONT_QUEUES queues of one client on one VM, opened before any kill, then
 * each given an endless job and closed, more than a second apart: the
 * KILL_FREE + 1st is charged, though every queue is older than the first
 * kill. The rest get no work (the account is banned).
 */
#define FRONT_QUEUES	10
static void
kill_front(uint32_t uid, uint32_t family, const char *name)
{
	long n0 = dev_sysctl("hang_kills"), c0 = dev_sysctl("kill_charges");
	long c1 = c0, who;
	struct atrium_gpu_client_open co;
	struct atrium_gpu_queue_create qc;
	int q[FRONT_QUEUES], i, r = 0, fd = -1, ctl, at = 0, rs = 0, ok;
	struct cl c;
	char tok[32];

	for (i = 0; i < FRONT_QUEUES; i++)
		q[i] = -1;
	memset(&c, 0, sizeof(c));
	c.vm = c.q = c.so = c.code = c.ib = c.dst = -1;
	/* A mint of its own: the default quota is eight queues. */
	memset(&co, 0, sizeof(co));
	co.struct_size = sizeof(co);
	co.flags = ATRIUM_GPU_CLIENT_OWNER_UID;
	co.owner_uid = uid;
	co.quota.max_queues = FRONT_QUEUES + 1;
	co.out_device_fd = -1;
	if ((ctl = open(getenv("SI_CTL") != NULL ? getenv("SI_CTL") :
	    "/dev/atrium-gpu0ctl", O_RDWR)) < 0 ||
	    ioctl(ctl, ATRIUM_GPU_IOC_CLIENT_OPEN, &co) != 0)
		r = errno;
	else if (cl_open(&c, fd = co.out_device_fd, family) != 0)
		r = errno;
	if (ctl >= 0)
		close(ctl);
	if (r == 0) {
		close(c.q);
		c.q = -1;
	}
	for (i = 0; i < FRONT_QUEUES && r == 0; i++) {
		memset(&qc, 0, sizeof(qc));
		qc.struct_size = sizeof(qc);
		qc.family_id = family;
		if (ioctl(c.vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
			r = errno;
		else
			q[i] = qc.out_queue_fd;
	}
	for (i = 0; i < FRONT_QUEUES && r == 0 && at == 0; i++) {
		c.q = q[i];
		q[i] = -1;
		if ((rs = cl_endless(&c)) != 0)
			break;		/* banned, or broken: judged below */
		usleep(100000);		/* it runs */
		close(c.q);
		c.q = -1;
		if ((c1 = dev_sysctl("kill_charges")) != c0)
			at = i + 1;
		/* The syncobj of a cancelled job takes no more: a new one. */
		if (at == 0) {
			struct atrium_gpu_syncobj_create sc;

			close(c.so);
			c.so = -1;
			c.value = 0;
			memset(&sc, 0, sizeof(sc));
			if (ioctl(c.dev, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
				r = errno;
			else
				c.so = (int)sc.out_fd;
			usleep(1100000);
		}
	}
	who = dev_sysctl("charge_uid");
	ok = r == 0 && rs == 0 && c0 >= 0 && c1 == c0 + 1 &&
	    at == KILL_FREE + 1 && who == (long)uid && mint_err(uid) == EBUSY;
	check(ok, "killcharge: hung queues opened up front and closed one by one "
	    "are charged at the fourth", "%s: setup %s, submit %s; charged at "
	    "close %d; hang_kills %ld -> %ld, kill_charges %ld -> %ld, uid %ld",
	    name, r ? strerror(r) : "ok", rs ? strerror(rs) : "ok", at, n0,
	    dev_sysctl("hang_kills"), c0, c1, who);
	for (i = 0; i < FRONT_QUEUES; i++)
		if (q[i] >= 0)
			close(q[i]);
	cl_close(&c);
	if (fd >= 0)
		close(fd);
	snprintf(tok, sizeof(tok), "kill-front-%s", name);
	gate(tok, ok);
}

/*
 * Accounts a to a + 4. The first two close KILL_FREE hung queues
 * each, by turns, a new client each time: free. One more is charged to the
 * first alone. The third closes EXIT_QUEUES hung queues at once: one event
 * (two if it takes longer than the driver's window), free. The fourth's hung
 * queue is left to the hang check, then closed: one event. The fifth opens
 * its queues up front and closes them, hung, more than a second apart: the
 * fourth close is charged.
 */
static void
kill_charge(uint32_t a, uint32_t family, const char *name)
{
	long r0 = dev_sysctl("gpu_resets"), n0 = dev_sysctl("hang_kills");
	long c0 = dev_sysctl("kill_charges"), n1, c1, uid, took;
	struct cl c[EXIT_QUEUES];
	struct timespec t0;
	char tok[32];
	int i, r = 0, ja, jb, ma, fd, ok;

	clock_gettime(CLOCK_MONOTONIC, &t0);
	for (i = 0; i < 2 * KILL_FREE && r == 0; i++) {
		r = kill_one(a + (uint32_t)(i & 1), family);
		usleep(600000);	/* an account's next is an event of its own */
	}
	n1 = dev_sysctl("hang_kills");
	c1 = dev_sysctl("kill_charges");
	ja = job_of(a, family);
	jb = job_of(a + 1, family);
	ok = r == 0 && n0 >= 0 && n1 == n0 + 2 * KILL_FREE && c1 == c0 &&
	    ja == 0 && jb == 0;
	check(ok, "killcharge: three hung closes each are free", "%s: closes "
	    "%s; hang_kills %ld -> %ld, kill_charges %ld -> %ld; next jobs "
	    "%s, %s", name, r ? strerror(r) : "ok", n0, n1, c0, c1,
	    ja ? strerror(ja) : "ok", jb ? strerror(jb) : "ok");
	snprintf(tok, sizeof(tok), "kill-free-%s", name);
	gate(tok, ok);

	r = kill_one(a, family);
	took = ms_since(&t0);
	c1 = dev_sysctl("kill_charges");
	uid = dev_sysctl("charge_uid");
	ma = mint_err(a);
	ok = r == 0 && c0 >= 0 && c1 == c0 + 1 && uid == (long)a &&
	    ma == EBUSY && took < 60000;
	check(ok, "killcharge: the fourth is charged to its account", "%s: "
	    "close %s, %ld ms after the first; kill_charges %ld -> %ld, uid "
	    "%ld (want %u); its next mint: %s", name, r ? strerror(r) : "ok",
	    took, c0, c1, uid, a, ma ? strerror(ma) : "made");
	snprintf(tok, sizeof(tok), "kill-charge-%s", name);
	gate(tok, ok);

	jb = job_of(a + 1, family);
	ok = jb == 0 && dev_sysctl("gpu_resets") == r0;
	check(ok, "killcharge: the other account is not charged", "%s: its next "
	    "job %s; gpu_resets %ld -> %ld", name, jb ? strerror(jb) : "ok",
	    r0, dev_sysctl("gpu_resets"));
	snprintf(tok, sizeof(tok), "kill-other-%s", name);
	gate(tok, ok);
	if (family != ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)
		return;			/* one graphics queue at a time */

	n0 = dev_sysctl("hang_kills");
	c0 = dev_sysctl("kill_charges");
	for (i = 0; i < EXIT_QUEUES; i++)
		c[i].vm = c[i].q = c[i].so = c[i].code = c[i].ib = c[i].dst = -1;
	r = (fd = mint_uid(a + 2)) < 0 ? errno : 0;
	for (i = 0; i < EXIT_QUEUES && r == 0; i++)
		r = cl_open(&c[i], fd, family) != 0 ? errno : cl_endless(&c[i]);
	usleep(100000);
	for (i = 0; i < EXIT_QUEUES; i++)
		cl_close(&c[i]);
	if (fd >= 0)
		close(fd);
	n1 = dev_sysctl("hang_kills");
	c1 = dev_sysctl("kill_charges");
	ja = job_of(a + 2, family);
	ok = r == 0 && n0 >= 0 && (n1 == n0 + 1 || n1 == n0 + 2) && c1 == c0 &&
	    ja == 0;
	check(ok, "killcharge: an exit with many hung queues is not charged",
	    "%s: %d queues %s; hang_kills %ld -> %ld, kill_charges %ld -> "
	    "%ld; its next job %s", name, EXIT_QUEUES, r ? strerror(r) : "ok",
	    n0, n1, c0, c1, ja ? strerror(ja) : "ok");
	snprintf(tok, sizeof(tok), "kill-exit-%s", name);
	gate(tok, ok);

	n0 = n1;
	r = (fd = mint_uid(a + 3)) < 0 ? errno : 0;
	if (r == 0)
		r = cl_open(&c[0], fd, family) != 0 ? errno : cl_endless(&c[0]);
	if (r == 0) {
		ja = cl_wait(&c[0], 20000);
		cl_close(&c[0]);
	}
	if (fd >= 0)
		close(fd);
	n1 = dev_sysctl("hang_kills");
	ok = r == 0 && ja == EIO && n0 >= 0 && n1 == n0 + 1 &&
	    dev_sysctl("kill_charges") == c1;
	check(ok, "killcharge: a queue the hang check killed counts once",
	    "%s: setup %s, its job %s; hang_kills %ld -> %ld", name,
	    r ? strerror(r) : "ok", ja ? strerror(ja) : "DONE", n0, n1);
	snprintf(tok, sizeof(tok), "kill-hung-%s", name);
	gate(tok, ok);
	kill_front(a + 4, family, name);
}

/* An errno keeps a syncobj for good: a new one for c, or -1 with errno. */
static int
cl_new_so(struct cl *c)
{
	struct atrium_gpu_syncobj_create sc;

	memset(&sc, 0, sizeof(sc));
	c->so = -1;
	c->value = 0;
	if (ioctl(c->dev, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
		return (-1);
	c->so = (int)sc.out_fd;
	return (0);
}

/* A second queue of a's client on a's VM, with a syncobj of its own; it
 * shares a's BOs. 0 or an errno. */
static int
sib_open(const struct cl *a, struct cl *b, uint32_t family)
{
	struct atrium_gpu_queue_create qc;

	*b = *a;
	b->q = b->so = -1;
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = family;
	if (ioctl(a->vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		return (errno);
	b->q = qc.out_queue_fd;
	return (cl_new_so(b) != 0 ? errno : 0);
}

/*
 * Two queues of one VM. The wave kill that stops one (its close, or the
 * hang check) takes the other's running job too: that job must read EIO,
 * soon after the kill, never done, while one that had finished before the
 * kill stays done, and the queue still runs new work. An account a case.
 */
static void
kill_siblings(void)
{
	static const struct { const char *tok, *what; int ga, gb, check; }
	    t[4] = {
	    { "sib-cs-cs", "a compute queue closed, a compute queue beside it",
		0, 0, 0 },
	    { "sib-gfx-cs", "a graphics queue closed, a compute queue beside it",
		1, 0, 0 },
	    { "sib-cs-gfx", "a compute queue closed, a graphics queue beside it",
		0, 1, 0 },
	    { "sib-hang", "a compute queue the hang check killed, a compute "
		"queue beside it", 0, 0, 1 } };
	struct timespec t0;
	struct cl a, b, early;
	int i, fd, r, before, ja, jb, after, ok;
	long ms;

	for (i = 0; i < 4; i++) {
		before = ja = jb = after = -1;
		ms = -1;
		memset(&a, 0, sizeof(a));
		a.vm = a.q = a.so = a.code = a.ib = a.dst = -1;
		b = early = a;
		r = (fd = mint_uid(60041 + i)) < 0 ? errno : 0;
		if (r == 0 && cl_open(&a, fd, t[i].ga ?
		    ATRIUM_GPU_QUEUE_FAMILY_GFX :
		    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
			r = errno;
		if (r == 0)
			r = sib_open(&a, &b, t[i].gb ?
			    ATRIUM_GPU_QUEUE_FAMILY_GFX :
			    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE);
		/* On b's queue: finished before the kill, read after it. */
		if (r == 0) {
			early = b;
			if (cl_new_so(&early) != 0)
				r = errno;
		}
		if (r == 0 && (r = cl_pass(&early, 1, 0x51b00001u, 0)) == 0) {
			usleep(200000);
			r = cl_endless(&a);
		}
		if (r == 0 && t[i].check)
			usleep(2000000);	/* b's own check is 2 s later */
		if (r == 0) {
			r = cl_endless(&b);
			usleep(100000);
		}
		if (r == 0) {
			if (t[i].check)
				ja = cl_wait(&a, 10000);
			else {
				close(a.q);
				a.q = -1;
			}
			clock_gettime(CLOCK_MONOTONIC, &t0);
			jb = cl_wait(&b, 10000);
			ms = ms_since(&t0);
			before = cl_wait(&early, 1000);
			close(b.so);
			if (cl_new_so(&b) == 0)
				after = cl_pass(&b, 1, 0x51b00002u, 1);
		}
		if (b.q >= 0)
			close(b.q);
		if (b.so >= 0)
			close(b.so);
		if (early.so >= 0 && early.so != b.so)
			close(early.so);
		cl_close(&a);
		if (fd >= 0)
			close(fd);
		printf("RESULT: %s: %s: its job reads %s %ld ms after; the job "
		    "before it %s; its next job %s\n", t[i].tok, t[i].what,
		    jb == -1 ? "(not run)" : jb ? strerror(jb) : "DONE", ms,
		    before == -1 ? "(not run)" : before ? strerror(before) :
		    "done", after == -1 ? "(not run)" : after ? strerror(after) :
		    "done");
		ok = r == 0 && jb == EIO && ms < 1500 && before == 0 &&
		    after == 0 &&
		    (!t[i].check || ja == EIO);
		check(ok, "killsib: the other queue's killed job reads EIO, and "
		    "that queue runs on", "%s: setup %s, %s", t[i].what,
		    r ? strerror(r) : "ok", jb == -1 ? "not run" : jb ?
		    strerror(jb) : "DONE");
		gate(t[i].tok, ok);
	}
}

/*
 * A graphics job that never ends, found by the hang check (4 s), or one that
 * stores to an unmapped address (`fault`), found by its VM fault. A compute
 * queue of the same account, on a VM of its own, has a job running: a GPU
 * reset would fail it (EIO), a wave kill of the other VM must not touch it.
 * Then a new graphics queue, on the ring the kill left, must load the words
 * a BO holds: it runs right, not only to its end.
 */
static void
gfx_hang(int fault)
{
	static const struct kind dk = { "dummy", left_duw, left_dur,
	    sizeof(left_duw), sizeof(left_dur), DUW_OFF, DUR_OFF, RSRC1(1, 0),
	    RSRC2(0), 0, 4096, 0, INIT_W32 };
	const char *arm = fault ? "fault" : "hang", *step = "its queue";
	const struct kind *k0 = K;
	long r0 = dev_sysctl("gpu_resets"), n0 = dev_sysctl("hang_kills"), r1, n1;
	long f0 = dev_sysctl("ih_faults"), l0 = dev_sysctl("fault_left"), f1, l1;
	long o0 = dev_sysctl("fault_other"), o1, words = 0, ms = -1;
	int fd, r, nwg0 = nwg, ja = -1, jb = -1, jn = -1, ok;
	struct timespec t0;
	struct cl a, b, c;
	char tok[32];

	nwg = 16;		/* before any cl_open: it sizes dst */
	memset(&a, 0, sizeof(a));
	a.vm = a.q = a.so = a.code = a.ib = a.dst = -1;
	b = c = a;
	r = (fd = mint_uid(60051 + fault)) < 0 ? errno : 0;
	if (r == 0 && (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
	    cl_open(&b, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0))
		r = errno;
	/* b's own hang check must come after what is read here. */
	if (r == 0 && !fault && (r = cl_endless(&a)) == 0)
		usleep(2500000);
	if (r == 0 && (r = cl_endless(&b)) == 0)
		usleep(200000);
	if (r == 0 && fault) {
		K = &dk;
		r = cl_pass(&a, 1, 0x6f4a0001u, 0);
		K = k0;
	}
	if (r == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		ja = cl_wait(&a, 10000);
		ms = ms_since(&t0);
		jb = cl_wait(&b, 700);
	}
	r1 = dev_sysctl("gpu_resets");
	n1 = dev_sysctl("hang_kills");
	f1 = dev_sysctl("ih_faults");
	l1 = dev_sysctl("fault_left");
	o1 = dev_sysctl("fault_other");
	cl_close(&b);
	cl_close(&a);
	if (r == 0) {
		jn = cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ? errno :
		    ctl_load_store(&c, 0x6f4ac0deu, &words, &step);
		cl_close(&c);
	}
	if (fd >= 0)
		close(fd);
	nwg = nwg0;
	printf("RESULT: gfxhang %s: setup %s; the job reads %s after %ld ms; "
	    "the other queue's %s; gpu_resets %ld -> %ld, hang_kills %ld -> %ld, "
	    "ih_faults %ld -> %ld, fault_left %ld -> %ld (another VMID's "
	    "%ld -> %ld); the next graphics "
	    "queue's job %s (step %s), %ld of 1024 words right\n", arm,
	    r ? strerror(r) : "ok", ja == -1 ? "(not run)" : ja ? strerror(ja) :
	    "DONE", ms, jb == -1 ? "(not run)" : jb == ETIMEDOUT ? "still runs" :
	    jb ? strerror(jb) : "DONE", r0, r1, n0, n1, f0, f1, l0, l1, o0, o1,
	    jn == -1 ? "(not run)" : jn ? strerror(jn) : "done", step, words);
	ok = r == 0 && ja == EIO && (fault ? f1 > f0 && ms < 3000 : f1 == f0);
	check(ok, "gfxhang: the graphics job reads EIO, for the reason meant",
	    "%s: %d after %ld ms, faults +%ld", arm, ja, ms, f1 - f0);
	snprintf(tok, sizeof(tok), "gfx%s-eio", arm);
	gate(tok, ok);
	ok = r == 0 && r0 >= 0 && r1 == r0 && n0 >= 0 && n1 == n0 + 1;
	check(ok, "gfxhang: killed without a GPU reset, and counted", "%s: "
	    "%ld -> %ld, hang_kills +%ld", arm, r0, r1, n1 - n0);
	snprintf(tok, sizeof(tok), "gfx%s-noreset", arm);
	gate(tok, ok);
	ok = r == 0 && jb == ETIMEDOUT;
	check(ok, "gfxhang: another queue's running work is untouched", "%s: "
	    "%d", arm, jb);
	snprintf(tok, sizeof(tok), "gfx%s-other", arm);
	gate(tok, ok);
	ok = r == 0 && jn == 0 && words >= 1000 && l0 >= 0 && l1 == l0;
	check(ok, "gfxhang: the next graphics queue's job is right, with no "
	    "fault left latched", "%s: %d at %s, %ld words, fault_left +%ld",
	    arm, jn, step, words, l1 - l0);
	snprintf(tok, sizeof(tok), "gfx%s-next", arm);
	gate(tok, ok);
}

/*
 * --- turns (kenv hw.atrium_rdna2.turns 1; design note §9) ---
 *
 * Accounts are minted with uids of their own. Each mint is also an owner of
 * its own, so two mints of one uid share a place in the round and still have
 * the cleaner between them.
 */
#define UID_T		60100u

/* SI_TURN_FAMILY=gfx: the turn modes' queues are graphics queues. */
static uint32_t tc_family = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
static int gfx_turn_modes(const char *mode);

static void
cl_none(struct cl *c)
{
	memset(c, 0, sizeof(*c));
	c->dev = c->vm = c->q = c->so = c->code = c->ib = c->dst = -1;
}

/* A minted client of `uid` (0: the client node) with a tc_family queue. */
static int
tc_open(struct cl *c, uint32_t uid)
{
	int d = uid == 0 ? fd : mint_uid(uid), r;

	cl_none(c);
	if (d < 0)
		return (errno);
	if (cl_open(c, d, tc_family) != 0) {
		r = errno;
		cl_close(c);
		if (uid != 0)
			close(d);
		c->dev = -1;
		return (r);
	}
	return (0);
}

static void
tc_close(struct cl *c)
{
	int d = c->dev;

	cl_close(c);
	if (d >= 0 && d != fd)
		close(d);
	c->dev = -1;
}

/* How many of c's `n` jobs, submitted from value 1, have landed. */
static int
tc_landed(struct cl *c, int n)
{
	struct cl t = *c;
	int k;

	for (k = 0; k < n; k++) {
		t.value = (uint64_t)k + 1;
		if (cl_wait(&t, 0) != 0)
			break;
	}
	return (k);
}

/* A writes the marker and B reads, a turn each, over and over. */
static void
turn_leak(void)
{
	static const int which[] = { 0, 1, 2 };
	int rounds = env_int("SI_TURN_ROUNDS", 500), i, k, r;
	long h0, h1, o0, o1, hits, nz, nzs, n;
	struct cus wm, rm;
	struct cl a, b;
	char tok[48];

	for (k = 0; k < 3; k++) {
		K = &kinds[which[k]];
		nwg = IS_LDS(K) ? 2 : wg_env;
		apart = 0;
		hits = nzs = 0;
		memset(&wm, 0, sizeof(wm));
		memset(&rm, 0, sizeof(rm));
		control();	/* the marker stays within one VMID */
		cl_none(&b);
		if ((r = tc_open(&a, UID_T)) == 0)
			r = tc_open(&b, UID_T + 1);
		h0 = dev_sysctl("turn_handovers");
		o0 = dev_sysctl("turn_overlap");
		for (i = 0; r == 0 && i < rounds; i++) {
			if (cl_clear(&b) != 0 ||
			    (r = cl_pass(&a, 1, 0x7a110000u + i, 0)) != 0 ||
			    (r = cl_pass(&b, 0, 0, 0)) != 0 ||
			    (r = cl_wait(&a, 5000)) != 0 ||
			    (r = cl_wait(&b, 5000)) != 0 ||
			    (n = cl_count(&b, 0x7a110000u + i, &nz, &rm)) < 0 ||
			    cl_writer_ids(&a, &wm) != 0) {
				r = r ? r : errno ? errno : EIO;
				break;
			}
			hits += n;
			nzs += nz;
		}
		h1 = dev_sysctl("turn_handovers");
		o1 = dev_sysctl("turn_overlap");
		tc_close(&a);
		tc_close(&b);
		printf("RESULT: turnleak %s: %d of %d rounds, error %d; B read "
		    "%ld words of A's marker, %ld not 0; %ld handovers, "
		    "overlap +%ld\n", K->name, i, rounds, r, hits, nzs, h1 - h0,
		    o1 - o0);
		n = r == 0 && i == rounds && covered("turns", &wm, &rm);
		check(n && hits == 0 && nzs == 0, "turnleak: B reads zeros after "
		    "each of A's turns", "%ld and %ld", hits, nzs);
		snprintf(tok, sizeof(tok), "turnleak-%s", K->name);
		gate(tok, n && hits == 0 && nzs == 0);
		/* The kit's control (inject 0x100) wants the marker seen. */
		snprintf(tok, sizeof(tok), "turnleak-ran-%s", K->name);
		gate(tok, n != 0);
		snprintf(tok, sizeof(tok), "turnleak-turns-%s", K->name);
		gate(tok, h0 >= 0 && h1 - h0 >= 2L * rounds - 2 && o0 >= 0 &&
		    o1 == o0);
	}
}

/*
 * A does something wrong with B's job behind it. how: "limit" A's job never
 * ends; "comp" the same with the client node (the compositor) behind it;
 * "fault" it stores to an unmapped address; "close" its queue is closed under
 * it; "reset" (kenv turns_test 8) the same, and the close leaves a GPU reset owed;
 * "hang" B's job comes in the last moments of A's 4 s hang, so the hang check
 * finds it with somebody waiting: the one kill that is charged at once;
 * "ring" (SI_TURN_FAMILY=gfx, inject 8) the kill leaves the waves, so the shared
 * ring is stuck: one GPU reset, charged to A, and B's waiting job runs after it.
 */
static void
turn_wrong(const char *how, uint32_t uid)
{
	static const struct kind dk = { "dummy", left_duw, left_dur,
	    sizeof(left_duw), sizeof(left_dur), DUW_OFF, DUR_OFF, RSRC1(1, 0),
	    RSRC2(0), 0, 4096, 0, INIT_W32 };
	const int limit = strcmp(how, "limit") == 0;
	const int comp = strcmp(how, "comp") == 0;
	const int fault = strcmp(how, "fault") == 0;
	const int reset = strcmp(how, "reset") == 0;
	const int hang = strcmp(how, "hang") == 0;
	const int ring = strcmp(how, "ring") == 0;
	const struct kind *k0;
	long r0, r1, c0, c1, h0, h1, o0, o1, ms = -1;
	int r, ja = -1, jb = -1, jn = -1, mint, want, wreset, ok;
	struct timespec t0;
	struct cl a, b;
	char tok[48];

	K = k0 = &kinds[2];
	nwg = 16;
	cl_none(&b);
	if ((r = tc_open(&a, uid)) == 0)
		r = tc_open(&b, comp ? 0 : uid + 1);
	/* One job each first: the queues work and take turns. */
	if (r == 0 && (r = cl_pass(&a, 1, 0x7a220000u, 1)) == 0)
		r = cl_pass(&b, 1, 0x7a220001u, 1);
	r0 = dev_sysctl("gpu_resets");
	c0 = dev_sysctl("kill_charges") + dev_sysctl("reset_charges");
	h0 = dev_sysctl("hang_kills");
	o0 = dev_sysctl("turn_overruns");
	if (r == 0 && fault) {
		K = &dk;
		r = cl_pass(&a, 1, 0x7a220002u, 0);
		K = k0;
	} else if (r == 0 && (r = cl_endless(&a)) == 0)
		usleep(hang ? 3850000 : 20000);
	clock_gettime(CLOCK_MONOTONIC, &t0);
	if (r == 0)
		r = cl_pass(&b, 1, 0x7a220003u, 0);
	if (r == 0 && !limit && !comp && !fault && !hang && !ring) {
		close(a.q);
		a.q = -1;
	}
	if (r == 0) {
		jb = cl_wait(&b, 10000);
		ms = ms_since(&t0);
		ja = cl_wait(&a, 5000);
		jn = cl_pass(&b, 1, 0x7a220004u, 1);
	}
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("kill_charges") + dev_sysctl("reset_charges");
	h1 = dev_sysctl("hang_kills");
	o1 = dev_sysctl("turn_overruns");
	mint = mint_err(uid);
	tc_close(&a);
	tc_close(&b);
	/* limit: 250 ms, the 100 ms tick, the kill and a clean. */
	want = comp ? env_int("SI_TURN_COMP_WANT", 450) : limit ?
	    env_int("SI_TURN_WANT", 600) : reset || ring ? 3000 : 1500;
	wreset = reset || ring ? 1 : 0;
	printf("RESULT: turn%s: setup %d; A's job %d, B's %d after %ld ms (at "
	    "most %d), B's next %d; gpu_resets +%ld, hang_kills +%ld, overruns "
	    "+%ld, charges +%ld, A's mint %d\n", how, r, ja, jb, ms, want, jn,
	    r1 - r0, h1 - h0, o1 - o0, c1 - c0, mint);
	ok = r == 0 && jb == 0 && jn == 0 && ms <= want;
	check(ok, "turns: B's waiting job runs, soon after", "%s: %d, %ld ms",
	    how, jb, ms);
	snprintf(tok, sizeof(tok), "turn%s-b", how);
	gate(tok, ok);
	ok = r == 0 && r0 >= 0 && r1 - r0 == wreset &&
	    ja == (limit || comp || fault || hang || ring || reset ? EIO :
	    ECANCELED);	/* reset: its own reset dropped it before the close did */
	check(ok, "turns: A's job fails, never done, with the GPU resets meant",
	    "%s: %d, +%ld", how, ja, r1 - r0);
	snprintf(tok, sizeof(tok), "turn%s-a", how);
	gate(tok, ok);
	/* Charged at once: a 4 s hang with others waiting, or a reset owed. */
	if (hang || reset || ring)
		ok = c1 == c0 + 1 && mint == EBUSY &&
		    dev_sysctl("charge_uid") == (long)uid &&
		    h1 - h0 == (reset || ring ? 0 : 1);
	else
		ok = c1 == c0 && mint == 0 && h1 == h0 + 1 &&
		    o1 - o0 == (limit || comp ? 1 : 0);
	ok = ok && r == 0 && c0 >= 0;
	check(ok, "turns: charged as meant", "%s: +%ld, mint %d", how, c1 - c0,
	    mint);
	snprintf(tok, sizeof(tok), "turn%s-charge", how);
	gate(tok, ok);
}

/*
 * Closing the queue before the limit is no way round the count: kills at the
 * limit and closes that kill, in turn, are events of one account. Three are
 * free, the fourth bans it. Over 0.9 s apart, or two would be one event.
 */
static void
turn_dodge(void)
{
	const uint32_t uid = UID_T + 90;
	long c0 = dev_sysctl("kill_charges"), h0 = dev_sysctl("hang_kills");
	long o0 = dev_sysctl("turn_overruns"), c, h, o;
	int i, r, ja, jb, mint, ok = 1;
	struct cl a, b;

	K = &kinds[2];
	nwg = 16;
	r = tc_open(&b, uid + 1);
	for (i = 0; i < 4; i++) {
		ja = jb = -1;
		cl_none(&a);
		if (r == 0)
			r = tc_open(&a, uid);
		if (r == 0 && (r = cl_endless(&a)) == 0) {
			usleep(20000);
			r = cl_pass(&b, 1, 0x7a550000u + i, 0);
		}
		if (r == 0 && i % 2 != 0) {
			close(a.q);
			a.q = -1;
		}
		if (r == 0) {
			jb = cl_wait(&b, 10000);
			ja = cl_wait(&a, 5000);
		}
		tc_close(&a);
		c = dev_sysctl("kill_charges") - c0;
		h = dev_sysctl("hang_kills") - h0;
		o = dev_sysctl("turn_overruns") - o0;
		mint = mint_err(uid);
		printf("RESULT: turndodge %d (%s): setup %d, A's job %d, B's %d; "
		    "hang_kills +%ld, overruns +%ld, charges +%ld, A's mint "
		    "%d\n", i + 1, i % 2 ? "closed" : "limit", r, ja, jb, h, o,
		    c, mint);
		ok = ok && r == 0 && ja == (i % 2 ? ECANCELED : EIO) &&
		    jb == 0 && h == i + 1 && o == i / 2 + 1 &&
		    c == (i == 3) && mint == (i == 3 ? EBUSY : 0);
		usleep(1000000);
	}
	tc_close(&b);
	check(ok && c0 >= 0, "turndodge: a close that kills counts with the "
	    "kills at the limit, and the fourth is charged", NULL);
	gate("turndodge", ok && c0 >= 0);
}

/* A job that takes `ms`. */
static int
cl_span(struct cl *c, u_int ms)
{
	const struct kind *k0 = K;
	uint32_t t = ms * 100000u;
	int nwg0 = nwg, r;

	if (bo_xfer(c->dev, c->code, &t, sizeof(t), SPAN_OFF +
	    SPAN_TICKS_DW * 4, 1) != 0)
		return (errno);
	K = &spank;
	nwg = 1;
	r = cl_pass(c, 1, 0, 0);
	K = k0;
	nwg = nwg0;
	return (r);
}

/*
 * (SI_TURN_FAMILY=gfx) Opening a queue, sending 0.9 s of work and closing it,
 * over and over, is no way to long turns. Alone, such a close lets the job
 * finish, and so does a 0.2 s job closed with B waiting: it is within the
 * limit. With B waiting a 0.9 s job is killed at the limit and counted
 * as one: B runs soon, and the fourth in a minute bans A. The control,
 * turns_test 0x40000, gives each close its whole second: the job finishes, B
 * waits for it and nothing is counted.
 */
static void
turn_grace(void)
{
	const int old = env_int("SI_GRACE_OLD", 0);
	const uint32_t uid = UID_T + 120;
	long c0 = dev_sysctl("kill_charges"), h0 = dev_sysctl("hang_kills");
	long g0 = dev_sysctl("turn_close_overruns"), c, h, g, ms, span = -1;
	int i, r, ja, jb, mint, alone = 0, ok = 1, quit;
	struct timespec t0;
	struct cl a, b;

	K = &kinds[2];
	nwg = 16;
	cl_none(&b);
	/* How long the job takes, then the same one closed: nobody waits. */
	for (i = 0; i < 2; i++) {
		r = tc_open(&a, uid);
		clock_gettime(CLOCK_MONOTONIC, &t0);
		if (r == 0 && (r = cl_span(&a, 900)) == 0) {
			if (i == 1) {
				usleep(20000);
				close(a.q);
				a.q = -1;
			}
			r = cl_wait(&a, 5000);
			if (i == 0)
				span = ms_since(&t0);
		}
		tc_close(&a);
		if (r != 0)
			break;
	}
	h = dev_sysctl("hang_kills") - h0;
	alone = r == 0 && span >= 800 && span <= 980 && h == 0 && h0 >= 0;
	printf("RESULT: turngrace: the job takes %ld ms; closed with nobody "
	    "waiting: %d, hang_kills +%ld\n", span, r, h);
	check(alone, "turngrace: a close with nobody waiting lets 0.9 s of work "
	    "finish", "%d, %ld ms", r, span);
	gate("turngrace-alone", alone);
	r = alone ? tc_open(&b, uid + 1) : ENXIO;
	/* Round -1: a job within the limit, an ordinary quit beside B. */
	for (i = -1; i < (old ? 3 : 4) && r == 0; i++) {
		quit = i < 0;
		ja = jb = -1;
		ms = -1;
		cl_none(&a);
		if ((r = tc_open(&a, uid)) == 0 &&
		    (r = cl_span(&a, quit ? 200 : 900)) == 0) {
			usleep(20000);
			clock_gettime(CLOCK_MONOTONIC, &t0);
			r = cl_pass(&b, 1, 0x7a660001u + (uint32_t)i, 0);
		}
		if (r == 0) {
			close(a.q);
			a.q = -1;
			jb = cl_wait(&b, 10000);
			ms = ms_since(&t0);
			ja = cl_wait(&a, 5000);
		}
		tc_close(&a);
		c = dev_sysctl("kill_charges") - c0;
		h = dev_sysctl("hang_kills") - h0;
		g = dev_sysctl("turn_close_overruns") - g0;
		mint = mint_err(uid);
		printf("RESULT: turngrace %d: setup %d, A's job %d, B's %d after "
		    "%ld ms; hang_kills +%ld, closes over the limit +%ld, "
		    "charges +%ld, A's mint %d (turn_ms %ld, a service pass "
		    "each 100 ms)\n", i + 1, r, ja, jb, ms, h, g, c, mint,
		    dev_sysctl("turn_ms"));
		if (quit) {
			quit = r == 0 && ja == 0 && jb == 0 && ms >= 120 &&
			    ms < 400 && h == 0 && g == 0 && c == 0 && mint == 0;
			check(quit, "turngrace: a close with 0.2 s of work and "
			    "another waiting lets it finish", "%d, %ld ms", ja,
			    ms);
			gate("turngrace-quit", quit);
			continue;
		}
		ok = ok && r == 0 && jb == 0 && (old ? ja == 0 && ms >= 700 &&
		    h == 0 && g == 0 && c == 0 && mint == 0 : ja == ECANCELED &&
		    ms <= env_int("SI_TURN_WANT", 600) && h == i + 1 &&
		    g == i + 1 && c == (i == 3) &&
		    mint == (i == 3 ? EBUSY : 0));
		usleep(1000000);	/* or two would be one event */
	}
	tc_close(&b);
	ok = ok && r == 0 && c0 >= 0 && g0 >= 0;
	check(ok, old ? "turngrace: (control) each close had its second, and "
	    "none was counted" : "turngrace: a close with others waiting ends "
	    "at the limit and counts, and the fourth is charged", NULL);
	gate(old ? "turngrace-old" : "turngrace", ok);
}

/*
 * A's queue is killed while another queue of the same VM has a job that waits
 * for its turn: that job did not start, so it runs after and reads done, with
 * its words there. By the hang check (4 s, B only has a queue), then at the
 * limit (B's job waits too). The control, turns_test 4, marks waiting jobs as
 * killed: it reads EIO.
 */
static void
turn_sib(void)
{
	int i, k, r, ja, js, jb, ok, marked = 1;
	long r0 = dev_sysctl("gpu_resets");
	uint32_t ids[2 * 16];		/* two words a workgroup */
	struct cl a, s, b;
	long hits;
	char tok[48];

	K = &kinds[2];
	nwg = 16;
	for (k = 0; k < 2; k++) {
		ja = js = jb = -1;
		hits = -1;
		cl_none(&s);
		cl_none(&b);
		if ((r = tc_open(&a, UID_T + 94 + 2 * k)) == 0 &&
		    (r = tc_open(&b, UID_T + 95 + 2 * k)) == 0)
			r = sib_open(&a, &s, tc_family);
		if (r == 0 && cl_clear(&a) != 0)
			r = errno;
		/* They share the IB: the endless job must have started. */
		if (r == 0 && (r = cl_endless(&a)) == 0) {
			usleep(100000);
			r = cl_pass(&s, 1, 0x7a660001u, 0);
		}
		if (r == 0 && k == 1)
			r = cl_pass(&b, 1, 0x7a660000u, 0);
		if (r == 0) {
			ja = cl_wait(&a, 10000);
			js = cl_wait(&s, 10000);
			jb = k == 1 ? cl_wait(&b, 10000) : 0;
			/* The writer leaves its ids in a cleared BO: it ran. */
			if (bo_xfer(s.dev, s.dst, ids, sizeof(ids), IDS_OFF,
			    0) == 0)
				for (hits = i = 0; i < 32; i++)
					hits += ids[i] != 0;
		}
		if (s.q >= 0)
			close(s.q);
		if (s.so >= 0)
			close(s.so);
		tc_close(&a);
		tc_close(&b);
		ok = r == 0 && ja == EIO && js == 0 && jb == 0 && hits > 0;
		marked = marked && r == 0 && ja == EIO && js == EIO &&
		    jb == 0 && dev_sysctl("gpu_resets") == r0;
		printf("RESULT: turnsib %s: setup %d, the killed job %d, the "
		    "waiting one %d (%ld words of its run), B's %d\n", k ?
		    "limit" : "hang", r, ja, js, hits, jb);
		check(ok, "turnsib: a job that waited behind a killed one of its "
		    "VM runs and reads done", "%d", js);
		snprintf(tok, sizeof(tok), "turnsib-%s", k ? "limit" : "hang");
		gate(tok, ok);
	}
	gate("turnsib-marked", marked);		/* the control's */
}

/* Alone, an endless job runs to the 4 s hang check, turns or not. */
static void
turn_alone(void)
{
	struct timespec t0;
	struct cl a;
	long ms = -1;
	int r, ja = -1, ok;

	K = &kinds[2];
	nwg = 16;
	if ((r = tc_open(&a, UID_T + 30)) == 0 && (r = cl_endless(&a)) == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		ja = cl_wait(&a, 10000);
		ms = ms_since(&t0);
	}
	tc_close(&a);
	ok = r == 0 && ja == EIO && ms >= 3800 && ms <= 5000;
	check(ok, "turnalone: no limit but the hang check's", "%d, %d after "
	    "%ld ms", r, ja, ms);
	gate("turnalone", ok);
}
/* The driver's struct rdna2_turn_ent (rdna2.h), by sysctl turn_log. */
struct turn_ent {
	uint64_t	no, acct;
	uint32_t	slot, seq;
};
#define TURN_NODE	(1ull << 62)

/*
 * Were the last 3 * n jobs written in this order? `comp`: the node and an app
 * by turns, the apps in rotation; else accounts u and u + 1 by turns. Then
 * u's (and, comp, u + 1's) last n. Within a queue the numbers rise by one.
 * -1: right; else the first wrong place, or -2: the log is not whole.
 */
static int
turn_order(int comp, uint32_t u, int n)
{
	struct turn_ent e[256];
	uint32_t seq[64] = { 0 };	/* virtual queues follow the hardware's */
	size_t len = sizeof(e);
	uint64_t app = 0, a;
	int i, m;

	if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.turn_log", e, &len, NULL,
	    0) != 0 || (m = (int)(len / sizeof(e[0])) - 3 * n) < 0)
		return (-2);
	for (i = 0; i < 3 * n; i++) {
		a = e[m + i].acct;
		if (e[m + i].slot >= 64 || (i > 0 && e[m + i].no !=
		    e[m + i - 1].no + 1))
			return (-2);
		if (seq[e[m + i].slot] != 0 && e[m + i].seq !=
		    seq[e[m + i].slot] + 1)
			return (i);
		seq[e[m + i].slot] = e[m + i].seq;
		if (comp ? (a == TURN_NODE) != (i < 2 * n && i % 2 == 0) :
		    i < 2 * n && i > 0 && a == e[m + i - 1].acct)
			return (i);
		if (!comp && a != u && (a != u + 1 || i >= 2 * n))
			return (i);
		if (comp && a != TURN_NODE) {
			if ((a != u && a != u + 1) || a == app)
				return (i);
			app = a;
		}
	}
	return (-1);
}


/*
 * Who gets how many turns. Clients 0 and 1 have n jobs each, and so has the
 * last. Two of one uid beside another's (`comp` 0): when that one's are done
 * the pair together has had about n, not 2n. Two apps beside the client node
 * (comp 1): the same, since the compositor goes after every app's turn. All
 * jobs are queued behind an endless one, so the order is the driver's.
 */
static void
turn_share(int comp)
{
	const uint32_t u = comp ? UID_T + 50 : UID_T + 40;
	const char *name = comp ? "turncomporder" : "turnshare";
	int n = 24, i, k, r, last = -1, got = 0, off = 0, bad_at = -2, ok;
	struct cl g, c[3];
	struct timespec t0, t1;
	double ms = 0;
	char tok[32];

	/* Jobs long beside the wake and the counting, so few land meanwhile. */
	K = &timedk;
	nwg = 1;
	cl_none(&g);
	for (i = 0; i < 3; i++)
		cl_none(&c[i]);
	r = tc_open(&g, u + 9);
	if (r == 0)
		r = tc_open(&c[0], u);
	if (r == 0)
		r = tc_open(&c[1], comp ? u + 1 : u);
	if (r == 0)
		r = tc_open(&c[2], comp ? 0 : u + 1);
	if (r == 0 && (r = cl_endless(&g)) == 0)
		usleep(20000);
	for (k = 0; k < n && r == 0; k++)
		for (i = 0; i < 3 && r == 0; i++)
			r = cl_pass(&c[i], 1, 0x7a330000u, 0);
	tc_close(&g);
	if (r == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		/*
		 * The order, step by step: after the third client's k'th job
		 * the first two have about k together. A round of the three
		 * queues has 2k.
		 */
		for (k = 1, last = 0; k <= n && last == 0; k++) {
			struct cl t = c[2];

			t.value = (uint64_t)k;
			last = cl_wait(&t, 10000);
			got = tc_landed(&c[0], n) + tc_landed(&c[1], n);
			if (abs(got - k) > off)
				off = abs(got - k);
		}
		clock_gettime(CLOCK_MONOTONIC, &t1);
		ms = (t1.tv_sec - t0.tv_sec) * 1e3 + (t1.tv_nsec -
		    t0.tv_nsec) / 1e6;
		r = cl_wait(&c[0], 10000);
		r = r ? r : cl_wait(&c[1], 10000);
		bad_at = turn_order(comp, u, n);
	}
	for (i = 0; i < 3; i++)
		tc_close(&c[i]);
	ok = r == 0 && last == 0 && bad_at == -1 && off <= 3;
	printf("RESULT: %s: error %d; when the third client's %d jobs were done "
	    "the first two had %d together, after %.0f ms; at most %d from "
	    "level at any step; the driver's log %s %d\n", name,
	    r ? r : last, n, got, ms, off, bad_at == -1 ? "in order" :
	    bad_at == -2 ? "not whole" : "out of order at job", bad_at);
	check(ok, comp ? "turncomporder: the compositor goes after every app's "
	    "turn" : "turnshare: two clients of one uid share one place in the "
	    "round", "%d from level, want 3 at most; log %d, want -1", off,
	    bad_at);
	gate(name, ok);
	/* The control's (turns_test 16): all ran, and both saw it. */
	snprintf(tok, sizeof(tok), "%s-wrong", name);
	gate(tok, r == 0 && last == 0 && bad_at >= 0 && off > 3);
}

/* A mint can't ask for a flag the driver does not know, the compositor's
 * place included: the kind is the kernel's. */
static void
turn_claim(void)
{
	const char *ctl = getenv("SI_CTL") != NULL ? getenv("SI_CTL") :
	    "/dev/atrium-gpu0ctl";
	struct atrium_gpu_client_open a;
	int c = open(ctl, O_RDWR), bit, refused = 0;

	K = &kinds[2];
	for (bit = 3; c >= 0 && bit < 32; bit++) {
		memset(&a, 0, sizeof(a));
		a.struct_size = sizeof(a);
		a.flags = 1u << bit;
		a.out_device_fd = -1;
		if (ioctl(c, ATRIUM_GPU_IOC_CLIENT_OPEN, &a) != 0)
			refused += errno == EINVAL;
		else
			close((int)a.out_device_fd);
	}
	if (c >= 0)
		close(c);
	check(refused == 29, "turnclaim: every unknown mint flag is refused",
	    "%d of 29", refused);
	gate("turnclaim", refused == 29);
}

/*
 * (kenv turn_ms 4000) B's job waits behind two accounts' endless ones, past
 * the 4 s hang check, and still runs: its clock starts with its turn. The
 * control, turns_test 2, starts it at the submit, and B's job reads EIO.
 */
static void
turn_long(void)
{
	struct timespec t0;
	struct cl a, b, c;
	long ms = -1;
	int r, jb = -1;

	K = &kinds[2];
	nwg = 16;
	cl_none(&b);
	cl_none(&c);
	if ((r = tc_open(&a, UID_T + 60)) == 0 &&
	    (r = tc_open(&c, UID_T + 61)) == 0)
		r = tc_open(&b, UID_T + 62);
	if (r == 0 && (r = cl_endless(&a)) == 0) {
		usleep(20000);
		r = cl_endless(&c);
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	if (r == 0 && (r = cl_pass(&b, 1, 0x7a440000u, 0)) == 0) {
		jb = cl_wait(&b, 20000);
		ms = ms_since(&t0);
	}
	tc_close(&a);
	tc_close(&c);
	tc_close(&b);
	printf("RESULT: turnlong: setup %d, B's job %d after %ld ms\n", r, jb,
	    ms);
	check(r == 0 && jb == 0 && ms > 4500, "turnlong: a job that waited past "
	    "the hang check's time for its turn is not killed", "%d, %ld ms", jb,
	    ms);
	gate("turnlong", r == 0 && jb == 0 && ms > 4500);
	gate("turnlong-lost", r == 0 && jb == EIO && ms >= 3800);	/* the control's */
}

/*
 * (turns_test 1: a job is written with another owner's on the hardware) The
 * counters that must stay 0 can move: turn_overlap when B's job is written
 * under A's, turn_foreign when A is killed with B's there, and that kill is
 * charged at once.
 */
static void
turn_overlap(void)
{
	long o0 = dev_sysctl("turn_overlap"), f0 = dev_sysctl("turn_foreign");
	long c0 = dev_sysctl("kill_charges"), o1, f1, c1;
	struct cl a, b;
	int r;

	K = &kinds[2];
	nwg = 16;
	cl_none(&b);
	if ((r = tc_open(&a, UID_T + 70)) == 0)
		r = tc_open(&b, UID_T + 71);
	if (r == 0 && (r = cl_endless(&a)) == 0)
		r = cl_endless(&b);
	usleep(500000);
	o1 = dev_sysctl("turn_overlap");
	if (a.q >= 0)
		close(a.q);
	a.q = -1;
	f1 = dev_sysctl("turn_foreign");
	c1 = dev_sysctl("kill_charges");
	tc_close(&b);
	tc_close(&a);
	printf("RESULT: turnoverlap: setup %d, overlap +%ld, foreign +%ld, "
	    "charges +%ld\n", r, o1 - o0, f1 - f0, c1 - c0);
	r = r == 0 && o0 >= 0 && o1 > o0 && f1 == f0 + 1 && c1 == c0 + 1;
	check(r, "turnoverlap: the counters count, and the kill is charged at "
	    "once", NULL);
	gate("turnoverlap", r);
}

/*
 * The slots with turns on: 16, less the kernel's, the cleaner's and the one
 * kept for the client node. So two apps get 10 between them and then EBUSY, the
 * node still gets its queue and runs a job on it, and there is no GPU reset.
 * Graphics queues: 16 virtual ones, one kept for the node, so 15.
 */
static void
turn_slots(void)
{
	long r0 = dev_sysctl("gpu_resets"), r1;
	const int all = tc_family == ATRIUM_GPU_QUEUE_FAMILY_GFX ? 15 : 10;
	int i, k, n = 0, r, e = 0, jobs = 0, node, more, ok;
	struct cl a[2], s[20], c, d;

	K = &kinds[2];
	nwg = 1;
	cl_none(&a[1]);
	if ((r = tc_open(&a[0], UID_T + 100)) == 0)
		r = tc_open(&a[1], UID_T + 101);
	for (k = 0; k < 2 && r == 0; k++)
		jobs += cl_pass(&a[k], 1, 0, 1) == 0;
	for (n = 0; r == 0 && n < 20; n++) {
		k = n >= 7;		/* 8 queues each at most */
		if ((e = sib_open(&a[k], &s[n], tc_family)) != 0)
			break;
		jobs += cl_pass(&s[n], 1, 0, 1) == 0;
	}
	if ((node = tc_open(&c, 0)) == 0)
		node = cl_pass(&c, 1, 0, 1);
	more = tc_open(&d, UID_T + 102);	/* a third app: none is left */
	r1 = dev_sysctl("gpu_resets");
	for (i = 0; i < n && i < 20; i++) {
		if (s[i].q >= 0)
			close(s[i].q);
		if (s[i].so >= 0)
			close(s[i].so);
	}
	tc_close(&c);
	tc_close(&d);
	tc_close(&a[0]);
	tc_close(&a[1]);
	printf("RESULT: turnslots: setup %d; two apps had %d queues, %d ran a "
	    "job, the next %d; the client node's then %d, a third app's %d; "
	    "gpu_resets +%ld\n", r, n + 2, jobs, e, node, more, r1 - r0);
	ok = r == 0 && n + 2 == all && jobs == all && e == EBUSY && node == 0 &&
	    more == EBUSY && r0 >= 0 && r1 == r0;
	check(ok, "turnslots: apps can't take the client node's slot", NULL);
	gate("turnslots", ok);
}

/* Times only: a job and its wait, one account alone; then two alternating. */
static void
turn_time(void)
{
	int n = env_int("SI_TURN_ROUNDS", 500), i, two, r;
	struct timespec t0, t1;
	struct cl a, b;
	double us;

	K = &kinds[2];
	nwg = 1;
	for (two = 0; two < 2; two++) {
		cl_none(&b);
		if ((r = tc_open(&a, UID_T + 80)) == 0 && two)
			r = tc_open(&b, UID_T + 81);
		if (r == 0)
			r = cl_pass(&a, 1, 0, 1);
		clock_gettime(CLOCK_MONOTONIC, &t0);
		for (i = 0; i < n && r == 0; i++) {
			r = cl_pass(&a, 1, 0, 1);
			if (r == 0 && two)
				r = cl_pass(&b, 1, 0, 1);
		}
		clock_gettime(CLOCK_MONOTONIC, &t1);
		tc_close(&a);
		tc_close(&b);
		us = ((t1.tv_sec - t0.tv_sec) * 1e9 + (t1.tv_nsec -
		    t0.tv_nsec)) / 1e3 / (n * (two + 1.0));
		printf("RESULT: turntime %s: error %d, %.1f us a job (submit to "
		    "landed); clean %ld us last, %ld longest\n", two ?
		    "two accounts" : "one account", r, us,
		    dev_sysctl("turn_us_last"), dev_sysctl("turn_us_max"));
		if (r == EUSERS && dev_sysctl("excl_n") >= 0)
			r = 0;		/* turns off: the second is refused */
		check(r == 0, "turntime ran", NULL);
		gate(two ? "turntime-two" : "turntime-one", r == 0);
	}
}

/* false: not one of these modes. */
static int
turn_modes(const char *mode)
{
	const char *fam = getenv("SI_TURN_FAMILY");

	if (fam != NULL && strcmp(fam, "gfx") == 0)
		tc_family = ATRIUM_GPU_QUEUE_FAMILY_GFX;
	if (strcmp(mode, "turnleak") == 0)
		turn_leak();
	else if (strcmp(mode, "turnlimit") == 0)
		turn_wrong("limit", UID_T + 10);
	else if (strcmp(mode, "turncomp") == 0)
		turn_wrong("comp", UID_T + 12);
	else if (strcmp(mode, "turnfault") == 0)
		turn_wrong("fault", UID_T + 14);
	else if (strcmp(mode, "turnclose") == 0)
		turn_wrong("close", UID_T + 16);
	else if (strcmp(mode, "turnreset") == 0)
		turn_wrong("reset", UID_T + 18);
	else if (strcmp(mode, "turnring") == 0)
		turn_wrong("ring", UID_T + 22);
	else if (strcmp(mode, "turnhang") == 0)
		turn_wrong("hang", UID_T + 20);
	else if (strcmp(mode, "turndodge") == 0)
		turn_dodge();
	else if (strcmp(mode, "turngrace") == 0)
		turn_grace();
	else if (strcmp(mode, "turnsib") == 0)
		turn_sib();
	else if (strcmp(mode, "turnalone") == 0)
		turn_alone();
	else if (strcmp(mode, "turnshare") == 0)
		turn_share(0);
	else if (strcmp(mode, "turncomporder") == 0)
		turn_share(1);
	else if (strcmp(mode, "turnclaim") == 0)
		turn_claim();
	else if (strcmp(mode, "turnlong") == 0)
		turn_long();
	else if (strcmp(mode, "turnoverlap") == 0)
		turn_overlap();
	else if (strcmp(mode, "turnslots") == 0)
		turn_slots();
	else if (strcmp(mode, "turntime") == 0)
		turn_time();
	else if (!gfx_turn_modes(mode))
		return (0);
	printf("si_leftover %s: %s\n", mode, bad ? "FAIL" : inconclusive ?
	    "INCONCLUSIVE" : "PASS");
	return (1);
}

static int
us_cmp(const void *a, const void *b)
{
	double x = *(const double *)a, y = *(const double *)b;

	return (x < y ? -1 : x > y);
}

/*
 * (turns 0) What a change of owner costs an app: two accounts in turn make a
 * queue (the cleaner runs), run one job and close it. Times only; it runs on
 * main's driver too. SI_HANDS changes, 100 if not set.
 */
static void
hand_time(void)
{
	int n = env_int("SI_HANDS", 100), i, d[2], r = 0, waits = 0;
	struct timespec t0, t1, t2;
	double *op, *all;
	struct cl c;

	K = &kinds[2];
	nwg = 1;
	if (n < 1)
		n = 1;
	op = calloc(n, sizeof(*op));
	all = calloc(n, sizeof(*all));
	d[0] = mint_uid(UID_T + 90);
	d[1] = mint_uid(UID_T + 91);
	if (op == NULL || all == NULL || d[0] < 0 || d[1] < 0)
		r = ENXIO;
	for (i = 0; i < n && r == 0; i++) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while (cl_open(&c, d[i & 1], ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)
		    != 0) {
			r = errno;
			cl_close(&c);
			if (r != EUSERS || ++waits > 1000)
				break;
			r = 0;
			usleep(100);
		}
		if (r != 0)
			break;
		clock_gettime(CLOCK_MONOTONIC, &t1);
		r = cl_pass(&c, 1, 0, 1);
		cl_close(&c);
		clock_gettime(CLOCK_MONOTONIC, &t2);
		op[i] = (t1.tv_sec - t0.tv_sec) * 1e6 +
		    (t1.tv_nsec - t0.tv_nsec) / 1e3;
		all[i] = (t2.tv_sec - t0.tv_sec) * 1e6 +
		    (t2.tv_nsec - t0.tv_nsec) / 1e3;
	}
	if (r == 0) {
		qsort(op, n, sizeof(*op), us_cmp);
		qsort(all, n, sizeof(*all), us_cmp);
		printf("RESULT: handtime: %d changes of owner, %d waits; opening "
		    "%.0f us median, %.0f longest; open, job and close %.0f us "
		    "median, %.0f longest\n", n, waits, op[n / 2], op[n - 1],
		    all[n / 2], all[n - 1]);
	} else
		printf("RESULT: handtime: change %d: error %d\n", i, r);
	check(r == 0, "handtime ran", NULL);
	gate("handtime", r == 0);
	free(op);
	free(all);
	for (i = 0; i < 2; i++)
		if (d[i] >= 0)
			close(d[i]);
}

/*
 * Every compute slot there is (SI_SLOTS, 12): each queue runs a job, one more
 * is refused with EBUSY and no GPU reset, and a slot given back is usable
 * again. Before the fix the 16th cost a reset charged to no one.
 */
/*
 * One pass over GDS by `c`: write the marker, or read into dst. dst holds a
 * poison first, so a word never stored is told from a zero that was read.
 * `ran`: words of the sentinel both shaders store to memory. 0, or an errno.
 */
/*
 * 64 KiB but the last workgroup's 256 bytes: the shaders' M0 can't take in
 * the very last word, and an access out of range hangs its wave. What those
 * bytes hold is not known; a VMID's range covers or shuts them like the rest.
 */
#define GDS_WORDS	(16384 - 64)
#define GDS_RAN_AT	16384		/* where the shaders say they ran */
#define GDS_POISON	0x5a5aa5a5u
#define GDS_RAN		0x600d600du
struct gds_got { long hits, zero, unwritten, ran; };
static int
gds_pass(struct cl *c, int writer, uint32_t mark, struct gds_got *g)
{
	const size_t len = 2 * GDS_RAN_AT * sizeof(uint32_t);
	uint32_t *w = malloc(len);
	int i, r;

	memset(g, 0, sizeof(*g));
	if (w == NULL)
		return (ENOMEM);
	for (i = 0; i < 2 * GDS_RAN_AT; i++)
		w[i] = GDS_POISON;
	if (bo_xfer(c->dev, c->dst, w, len, 0, 1) != 0) {
		r = errno;
		free(w);
		return (r);
	}
	r = cl_pass(c, writer, mark, 1);
	if (bo_xfer(c->dev, c->dst, w, len, 0, 0) != 0)
		r = r ? r : errno;
	else
		for (i = 0; i < GDS_WORDS; i++) {
			g->hits += w[i] == mark;
			g->zero += w[i] == 0;
			g->unwritten += w[i] == GDS_POISON;
			g->ran += w[GDS_RAN_AT + i] == GDS_RAN;
		}
	free(w);
	return (r);
}

/*
 * Case 9: GDS, 64 KiB on the chip that no VM's page table guards. Only the
 * GDS_VMID ranges keep a client out, and the cleaner does not clear it. Both
 * go over nearly all of it: a range's base may differ from VMID to VMID.
 */
/* As rdna2.h's, 16 of them from sysctl vmid_regs. */
struct vmid_regs {
	uint32_t	gds_base, gds_size, gws, oa;
	uint32_t	sh_mem_config, sh_mem_bases;
	uint32_t	tba[2], tma[2];
};

/*
 * Prints what each VMID may reach. Returns how many client VMIDs reach any
 * GDS, GWS or OA, or -1; *odd: how many differ from VMID 1 in the shader
 * setup's trap registers.
 */
static int
gds_regs(const char *when, int *odd)
{
	struct vmid_regs r[16];
	size_t n = sizeof(r);
	int v, open = 0;

	*odd = 0;
	if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.vmid_regs", r, &n, NULL,
	    0) != 0 || n != sizeof(r)) {
		printf("  gds regs %s: %s\n", when, strerror(errno));
		return (-1);
	}
	for (v = 0; v < 16; v++) {
		printf("  gds regs %s: VMID %d gds %#x+%#x gws %#x oa %#x; "
		    "sh_mem %#x %#x; tba %#x:%#x tma %#x:%#x\n", when, v,
		    r[v].gds_base, r[v].gds_size, r[v].gws, r[v].oa,
		    r[v].sh_mem_config, r[v].sh_mem_bases, r[v].tba[1],
		    r[v].tba[0], r[v].tma[1], r[v].tma[0]);
		if (v == 0)
			continue;
		open += (r[v].gds_base | r[v].gds_size | r[v].gws | r[v].oa) != 0;
		*odd += memcmp(r[v].tba, r[1].tba, sizeof(r[v].tba)) != 0 ||
		    memcmp(r[v].tma, r[1].tma, sizeof(r[v].tma)) != 0;
	}
	return (open);
}

/*
 * gdsregs: no client VMID reaches GDS, GWS or OA: as attached, after GFX
 * was off (GFXOFF), and after a GPU reset. And gds_open is refused.
 */
static void
gds_closed(void)
{
	const u_int all = 0xfffe;
	struct timespec t0;
	long a0, r0, r1;
	int n, odd, one = 1, e;

	n = gds_regs("attached", &odd);
	gate("gds-closed", n < 0 ? -1 : n == 0);
	gate("gds-traps-same", n < 0 ? -1 : odd == 0);
	/* The read held GFX on; it may go off again some time after. */
	a0 = dev_sysctl("gfxoff_allows");
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (dev_sysctl("gfxoff_allows") == a0 && ms_since(&t0) < 10000)
		usleep(50000);
	if (dev_sysctl("gfxoff_allows") == a0) {
		printf("NOTE: gdsregs: GFXOFF was not allowed within 10 s\n");
		gate("gds-closed-gfxoff", -1);
	} else {
		usleep(1000000);
		n = gds_regs("after GFXOFF", &odd);
		gate("gds-closed-gfxoff", n < 0 ? -1 : n == 0);
	}
	r0 = r1 = dev_sysctl("gpu_resets");
	if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.recover", NULL, NULL,
	    &one, sizeof(one)) == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while ((r1 = dev_sysctl("gpu_resets")) == r0 &&
		    ms_since(&t0) < 10000)
			usleep(10000);
	}
	n = r1 == r0 + 1 ? gds_regs("after a reset", &odd) : -1;
	gate("gds-closed-reset", n < 0 ? -1 : n == 0);
	e = sysctlbyname("dev.atrium_gpu_amd_rdna2.0.gds_open", NULL, NULL,
	    &all, sizeof(all)) == 0 ? 0 : errno;
	printf("RESULT: gdsregs: gpu_resets %ld -> %ld; gds_open: %s\n", r0,
	    r1, e ? strerror(e) : "taken");
	gate("gds-open-refused", e == EPERM);
}

static void
gds_leak(void)
{
	static const struct kind gk = { "gds", left_gdw, left_gdr,
	    sizeof(left_gdw), sizeof(left_gdr), GDW_OFF, GDR_OFF, RSRC1(1, 0),
	    RSRC2(0), 0, 4096, 0, INIT_W32 };
	const struct kind *k0 = K;
	struct gds_got gw, ga, gb;
	long f0 = dev_sysctl("ih_faults"), f1, r0 = dev_sysctl("gpu_resets"), r1;
	int bfd, nwg0 = nwg, rw, ra, rb, rc;
	uint32_t mark;
	struct cl a, b, c;

	/* New each run, so an earlier run's words never count. */
	do
		mark = arc4random();
	while (mark == 0 || mark == GDS_POISON || mark == GDS_RAN);
	/* The control (inject 0x2000): GDS opened to these VMIDs first. */
	if (env_int("SI_GDS_OPEN", 0) != 0) {
		const u_int m = env_int("SI_GDS_OPEN", 0);
		int odd;

		if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.gds_open", NULL,
		    NULL, &m, sizeof(m)) != 0)
			printf("NOTE: gds: gds_open: %s\n", strerror(errno));
		gate("gds-opened", gds_regs("opened", &odd) >= __builtin_popcount(m));
	}
	memset(&gb, 0, sizeof(gb));
	K = &gk;
	nwg = 16;			/* sizes dst: 2 MiB */
	if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
	    (bfd = mint_fd()) < 0) {
		check(0, "gds: A's queue, mint B", "%s", strerror(errno));
		gate("gds-self", -1);
		gate("gds-none", -1);
		goto out;
	}
	nwg = GDS_WORDS / 64;
	rw = gds_pass(&a, 1, mark, &gw);
	ra = gds_pass(&a, 0, mark, &ga);
	cl_close(&a);
	nwg = 16;
	rb = cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ? errno : 0;
	nwg = GDS_WORDS / 64;
	if (rb == 0)
		rb = gds_pass(&b, 0, mark, &gb);
	f1 = dev_sysctl("ih_faults");
	cl_close(&b);
	close(bfd);
	printf("RESULT: gds (marker %#x, %d words): A's write %s, %ld lanes "
	    "ran; A's read %s, %ld ran: %ld its words, %ld zero, %ld never "
	    "stored; B's read %s, %ld ran: %ld A's words, %ld zero, %ld never "
	    "stored; ih_faults +%ld\n", mark, GDS_WORDS, rw ? strerror(rw) :
	    "landed", gw.ran, ra ? strerror(ra) : "landed", ga.ran, ga.hits,
	    ga.zero, ga.unwritten, rb ? strerror(rb) : "landed", gb.ran,
	    gb.hits, gb.zero, gb.unwritten, f1 - f0);
	/*
	 * Neither a pass nor a failure when A reads none of its own back: closed
	 * to clients, or this test can't reach it. The driver's control says.
	 */
	if (gw.ran != GDS_WORDS || ga.ran != GDS_WORDS)
		printf("NOTE: gds: A's shaders did not all run\n");
	else if (ga.hits == 0)
		printf("NOTE: gds: A read none of its words back\n");
	gate("gds-self", ga.hits != 0 ? 1 : -1);
	check(gb.hits == 0, "gds 9 A's words in GDS, then B's read (another "
	    "owner)", "%ld of %d words A's", gb.hits, GDS_WORDS);
	/* B's zeros count only if it ran and A had put something there. */
	gate("gds-none", gb.hits != 0 ? 0 : ga.hits != 0 && rb == 0 &&
	    gb.ran == GDS_WORDS && gb.unwritten == 0 ? 1 : -1);
	/* An ordinary job after them: nothing they hung is still in its way. */
	K = &kinds[2];
	nwg = 1;
	if ((rc = cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)) != 0)
		rc = errno;
	else
		rc = cl_pass(&c, 1, 0, 1);
	cl_close(&c);
	r1 = dev_sysctl("gpu_resets");
	printf("RESULT: gds: an ordinary job after: %s; gpu_resets %ld -> %ld\n",
	    rc ? strerror(rc) : "landed", r0, r1);
	gate("gds-next", rc == 0);
	gate("gds-refused", rw == EIO && rb == EIO && gw.ran > 0 && gb.ran > 0 &&
	    ga.unwritten == GDS_WORDS && gb.unwritten == GDS_WORDS &&
	    r0 >= 0 && r1 == r0);
out:
	K = k0;
	nwg = nwg0;
}

/* `n` ordinary jobs of c, one at a time: the slowest in ms, or -errno. */
static long
gds_ordinary(struct cl *c, int n)
{
	struct timespec t0;
	long ms, worst = 0;
	int r;

	K = &kinds[2];
	nwg = 1;
	while (n-- > 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		if ((r = cl_pass(c, 1, 0, 1)) != 0)
			return (-(long)r);
		if ((ms = ms_since(&t0)) > worst)
			worst = ms;
	}
	return (worst);
}

/*
 * Does a hung GDS access hold up anyone else? One workgroup, so the cores
 * have room beside it: a dispatch that fills them keeps others waiting for a
 * wave slot until it is killed, endless loop or GDS access alike. The loop
 * goes first, as the measure of what any endless job does.
 */
static void
gds_hang(void)
{
	static const struct kind gk = { "gds", left_gdw, left_gdr,
	    sizeof(left_gdw), sizeof(left_gdr), GDW_OFF, GDR_OFF, RSRC1(1, 0),
	    RSRC2(0), 0, 4096, 0, INIT_W32 };
	const struct kind *k0 = K;
	const size_t len = 2 * GDS_RAN_AT * sizeof(uint32_t);
	uint32_t *w = malloc(len);
	int nwg0 = nwg, gds, i, r, before, after, end, ran, unread;
	long base, with, next, r0, r1;
	struct cl b, c;

	cl_none(&b);
	cl_none(&c);
	if (w == NULL || dev_sysctl("excl") != 0) {
		check(0, "gdshang: owners at once", "excl %ld, want 0",
		    dev_sysctl("excl"));
		free(w);
		return;
	}
	for (gds = 0; gds <= 1; gds++) {
		const char *what = gds ? "a refused GDS read" : "an endless loop";
		const char *tok = gds ? "gdshang-gds" : "gdshang-loop";

		nwg = 16;		/* sizes dst: 2 MiB */
		if ((r = tc_open(&b, 1101)) != 0 ||
		    (r = tc_open(&c, 1102)) != 0) {
			check(0, "gdshang: B's and C's queues", "%s", strerror(r));
			gate(tok, 0);
			tc_close(&b);
			break;
		}
		r0 = dev_sysctl("gpu_resets");
		base = gds_ordinary(&c, 20);
		for (i = 0; i < 2 * GDS_RAN_AT; i++)
			w[i] = GDS_POISON;
		r = bo_xfer(b.dev, b.dst, w, len, 0, 1) != 0 ? errno : 0;
		if (r == 0 && gds) {
			K = &gk;
			nwg = 1;
			r = cl_pass(&b, 0, 0, 0);
		} else if (r == 0)
			r = cl_endless(&b);
		usleep(200000);
		before = cl_wait(&b, 0);
		with = gds_ordinary(&c, 20);
		after = cl_wait(&b, 0);
		end = cl_wait(&b, 10000);
		/* Read after the kill: until then the words may be in a cache. */
		ran = unread = 0;
		if (bo_xfer(b.dev, b.dst, w, len, 0, 0) == 0)
			for (i = 0; i < 64; i++) {
				ran += w[GDS_RAN_AT + i] == GDS_RAN;
				unread += w[i] == GDS_POISON;
			}
		next = gds_ordinary(&c, 1);
		r1 = dev_sysctl("gpu_resets");
		printf("RESULT: gdshang: B, %s: submit %s; before C's jobs %s, "
		    "after them %s, then %s; %d of 64 lanes ran up to the GDS "
		    "read, %d words not stored; C's slowest of 20 jobs: %ld ms "
		    "alone, %ld ms beside it, %ld ms next; gpu_resets %ld -> "
		    "%ld\n", what, r ? strerror(r) : "ok",
		    before ? strerror(before) : "done",
		    after ? strerror(after) : "done", end ? strerror(end) :
		    "done", ran, unread, base, with, next, r0, r1);
		i = r == 0 && before == ETIMEDOUT && after == ETIMEDOUT &&
		    end == EIO && (!gds || (ran == 64 && unread == 64)) &&
		    base >= 0 && with >= 0 && with <= base + 50 && next >= 0 &&
		    r0 >= 0 && r1 == r0;
		check(i, "gdshang: C runs on beside B's hang", "%s", what);
		gate(tok, i);
		tc_close(&b);
		tc_close(&c);
	}
	K = k0;
	nwg = nwg0;
	free(w);
}

static void
slots(void)
{
	const int want = env_int("SI_SLOTS", 12);
	long r0 = dev_sysctl("gpu_resets"), r1;
	int i, n, e = 0, jobs = 0, again = -1, ok;
	struct cl s[20];

	K = &kinds[2];
	nwg = 1;
	if (cl_open(&s[0], fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
		check(0, "slots: the first queue", "%d", errno);
		gate("slots", 0);
		return;
	}
	jobs += cl_pass(&s[0], 1, 0, 1) == 0;
	for (n = 1; n < 20; n++) {
		if ((e = sib_open(&s[0], &s[n],
		    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)) != 0)
			break;
		jobs += cl_pass(&s[n], 1, 0, 1) == 0;
	}
	if (n > 1 && n < 20) {
		close(s[1].q);
		close(s[1].so);
		if ((again = sib_open(&s[0], &s[1],
		    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE)) == 0)
			again = cl_pass(&s[1], 1, 0, 1);
	}
	r1 = dev_sysctl("gpu_resets");
	for (i = 1; i < n; i++) {
		if (s[i].q >= 0)
			close(s[i].q);
		if (s[i].so >= 0)
			close(s[i].so);
	}
	cl_close(&s[0]);
	printf("RESULT: slots: %d queues of %d, %d ran a job, the next %d; one "
	    "given back and taken again %d; gpu_resets +%ld\n", n, want, jobs,
	    e, again, r1 - r0);
	ok = n == want && jobs == want && e == EBUSY && again == 0 &&
	    r0 >= 0 && r1 == r0;
	check(ok, "slots: every slot runs, one more is refused without a reset",
	    NULL);
	gate("slots", ok);
}

static int
excl_only(const char *mode)
{
	long n, c0, c1;

	if (turn_modes(mode))
		return (bad ? 1 : inconclusive ? 2 : 0);
	K = &kinds[0];
	nwg = 2;
	if (strcmp(mode, "slots") == 0)
		slots();
	else if (strcmp(mode, "gds") == 0)
		gds_leak();
	else if (strcmp(mode, "gdshang") == 0)
		gds_hang();
	else if (strcmp(mode, "gdsregs") == 0)
		gds_closed();
	else if (strcmp(mode, "excl") == 0) {
		excl_owners();
		excl_killed();
	} else if (strcmp(mode, "dummy") == 0) {
		/*
		 * Case 8, the fault-default page: A (this process) stores the
		 * marker through an address no BO is bound at, which the hubs
		 * send to their fault default page; then B (minted: another
		 * owner, so a handover) loads from such an address. With the
		 * handover's zeroing B reads none of it, and dummy_dirty says
		 * the handover found A's words (the positive control). With
		 * inject 0x100 (no clean, no zeroing) B reads them: the leak.
		 */
		static const struct kind dk = { "dummy", left_duw, left_dur,
		    sizeof(left_duw), sizeof(left_dur), DUW_OFF, DUR_OFF,
		    RSRC1(1, 0), RSRC2(0), 0, 4096, 0, INIT_W32 };
		const struct kind *k0 = K;
		struct cl a, b;
		uint32_t *w;
		long d0, d1, hits = 0, nz = 0;
		int bfd, i, ra, rb = -1;

		K = &dk;
		nwg = 16;			/* 16 x 256 bytes: the whole page */
		d0 = dev_sysctl("dummy_dirty");
		if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
		    (bfd = mint_fd()) < 0) {
			check(0, "dummy: A's queue, mint B", "%s", strerror(errno));
			K = k0;
			return (2);
		}
		{
			const char *step;
			long words;
			int rc = ctl_load_store(&a, 0x1d0dc071u, &words, &step);

			printf("RESULT: dummy: the control (A's store at a mapped "
			    "address): %s at %s, %ld of 1024 words\n", rc ?
			    strerror(rc) : "landed", step, words);
			check(rc == 0 && words >= 1000, "dummy 8 the control: "
			    "A's store lands at a mapped address", "%s, %ld "
			    "words", rc ? strerror(rc) : "ok", words);
			gate("d8-control", rc == 0 && words >= 1000);
			if (rc != 0 || words < 1000) {
				/* No writer, no reading of its result. */
				gate("d8-none", -1);
				cl_close(&a);
				close(bfd);
				K = k0;
				return (2);
			}
		}
		ra = cl_pass(&a, 1, 0x1d0d0001u, 1);	/* a fault may lose it */
		cl_close(&a);
		if (cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0 &&
		    cl_clear(&b) == 0)
			rb = cl_pass(&b, 0, 0, 1);
		d1 = dev_sysctl("dummy_dirty");
		if ((w = malloc(4096)) != NULL &&
		    bo_xfer(b.dev, b.dst, w, 4096, 0, 0) == 0)
			for (i = 0; i < 1024; i++) {
				hits += w[i] == 0x1d0d0001u;
				nz += w[i] != 0;
			}
		free(w);
		cl_close(&b);
		close(bfd);
		K = k0;
		printf("RESULT: dummy: A's store %s, B's load %s; the handover "
		    "found the fault-default page written %ld time(s)\n",
		    ra ? strerror(ra) : "landed", rb ? strerror(rb) : "landed",
		    d1 - d0);
		check(hits == 0, "dummy 8 A's words through an unmapped address, "
		    "then B's unmapped load (another owner)", "%ld of 1024 words "
		    "A's marker, %ld not 0", hits, nz);
		gate("d8-none", rb == 0 || rb == EIO ? hits == 0 : -1);
		printf("GATE d8-written %ld\n", d1 - d0);
	} else if (strcmp(mode, "dummycp") == 0) {
		/*
		 * Case 8d: the CP as the writer. A's WRITE_DATA lands at its
		 * mapped destination (the control), then aims at an address no
		 * BO is bound at; B (minted: another owner) then opens, a
		 * handover, whose check counts what reached the fault-default
		 * page (dummy_dirty, recorded).
		 */
		struct cl a, b;
		uint32_t v = 0;
		long d0, d1, f0, f1;
		int bfd, rc, ra, rq;

		d0 = dev_sysctl("dummy_dirty");
		f0 = dev_sysctl("ih_faults");
		if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
		    (bfd = mint_fd()) < 0) {
			check(0, "dummycp: A's queue, mint B", "%s", strerror(errno));
			return (2);
		}
		rc = cl_clear(&a) != 0 ? EIO :
		    cl_write_data(&a, a.dst_va, 0x1d0dcc71u);
		if (rc == 0 && bo_xfer(a.dev, a.dst, &v, 4, 0, 0) != 0)
			rc = errno;
		printf("RESULT: dummycp: the control (A's WRITE_DATA at a mapped "
		    "address): %s, the word %#x\n", rc ? strerror(rc) : "landed",
		    v);
		check(rc == 0 && v == 0x1d0dcc71u, "dummy 8d the control: A's CP "
		    "write lands at a mapped address", "%s, %#x", rc ?
		    strerror(rc) : "ok", v);
		gate("d8d-control", rc == 0 && v == 0x1d0dcc71u);
		if (rc != 0 || v != 0x1d0dcc71u) {
			gate("d8d-ran", -1);
			cl_close(&a);
			close(bfd);
			return (2);
		}
		ra = cl_write_data(&a, a.dst_va + 0x40000000ull, 0x1d0dcc0du);
		cl_close(&a);
		rq = cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ?
		    errno : 0;
		if (rq == 0)
			cl_close(&b);
		close(bfd);
		d1 = dev_sysctl("dummy_dirty");
		f1 = dev_sysctl("ih_faults");
		printf("RESULT: dummycp: A's WRITE_DATA at an unmapped address "
		    "%s, faults +%ld; B's handover %s found the fault-default "
		    "page written %ld time(s)\n", ra ? strerror(ra) : "landed",
		    f1 - f0, rq ? strerror(rq) : "made", d1 - d0);
		gate("d8d-ran", rq == 0);
		printf("GATE d8d-written %ld\n", d1 - d0);
	} else if (strcmp(mode, "plant") == 0) {
		/*
		 * The handover check's own positive control: the kernel puts a
		 * word on the fault-default page (sysctl dummy_plant); the next
		 * handover must count it (dummy_dirty +1) and zero the page, so
		 * the one after counts nothing.
		 */
		struct cl a, b;
		u_int pv = 0x9a17c0deu;
		long d0, d1, d2;
		int bfd, ok = 1;

		d0 = dev_sysctl("dummy_dirty");
		if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.dummy_plant", NULL,
		    NULL, &pv, sizeof(pv)) != 0) {
			check(0, "plant: sysctl dummy_plant", "%s", strerror(errno));
			return (2);
		}
		/* A handover: A (this process), then B (another owner). */
		if ((bfd = mint_fd()) < 0 ||
		    cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
			check(0, "plant: A's queue, mint B", "%s", strerror(errno));
			return (2);
		}
		cl_close(&a);
		ok = cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0;
		if (ok)
			cl_close(&b);
		d1 = dev_sysctl("dummy_dirty");
		/* And back: a second handover finds the page zero. */
		if (ok && cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0)
			cl_close(&a);
		else
			ok = 0;
		close(bfd);
		d2 = dev_sysctl("dummy_dirty");
		printf("RESULT: plant: dummy_dirty %ld -> %ld after the first "
		    "handover, %ld after the second\n", d0, d1, d2);
		check(ok && d1 == d0 + 1, "plant: the handover counts the planted "
		    "word", "%ld -> %ld", d0, d1);
		gate("plant-count", ok && d1 == d0 + 1);
		check(ok && d2 == d1, "plant: and zeroed it (the next handover "
		    "counts nothing)", "%ld -> %ld", d1, d2);
		gate("plant-zeroed", ok && d1 == d0 + 1 ? d2 == d1 : -1);
	} else if (strcmp(mode, "ctxend") == 0) {
		/*
		 * The client context's end (68 GiB) as the GC hub holds it,
		 * with a queue live, then again after a GPU reset (sysctl
		 * recover, as D's) with the same VM live.
		 */
		struct timespec t0;
		struct cl c;
		long e0, e1, r0, r1 = -1;
		int one = 1;

		if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
			check(0, "ctxend: a queue", "%s", strerror(errno));
			return (2);
		}
		e0 = dev_sysctl("ctx_end_bad");
		r0 = dev_sysctl("gpu_resets");
		if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.recover", NULL, NULL,
		    &one, sizeof(one)) == 0) {
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while ((r1 = dev_sysctl("gpu_resets")) == r0 &&
			    ms_since(&t0) < 10000)
				usleep(10000);
		}
		e1 = dev_sysctl("ctx_end_bad");
		cl_close(&c);
		printf("RESULT: ctxend: bad VMIDs %ld before, %ld after the reset "
		    "(gpu_resets %ld -> %ld)\n", e0, e1, r0, r1);
		check(e0 == 0, "ctxend: every live client VMID ends as made",
		    "%ld", e0);
		check(r1 == r0 + 1 && e1 == 0, "ctxend: and still after a GPU "
		    "reset", "%ld bad, gpu_resets %ld -> %ld", e1, r0, r1);
	} else if (strcmp(mode, "dummysdma") == 0) {
		/*
		 * Case 8b (kenv copy 1 on an APU): A's copy queue lives while
		 * B (minted: another owner) holds the shader cores. A's SDMA
		 * fills an unmapped address with the marker (MMHUB sends it to
		 * the same fault default page), after B's handover zeroed it;
		 * B then loads through an unmapped address. A leak here means
		 * owners share the page at the same time.
		 */
		static const struct kind dk = { "dummy", left_duw, left_dur,
		    sizeof(left_duw), sizeof(left_dur), DUW_OFF, DUR_OFF,
		    RSRC1(1, 0), RSRC2(0), 0, 4096, 0, INIT_W32 };
		const struct kind *k0 = K;
		struct atrium_gpu_copy_op o;
		struct atrium_gpu_queue_submit sb;
		struct atrium_gpu_syncobj_point pt;
		struct cl a, b;
		uint32_t *w;
		long hits = 0, nz = 0, f0, f1;
		int bfd, i, ra = -1, rb = -1, rq;

		K = &dk;
		nwg = 16;
		f0 = dev_sysctl("ih_faults");
		if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COPY) != 0) {
			check(0, "dummysdma: A's copy queue (kenv copy 1?)", "%s",
			    strerror(errno));
			K = k0;
			return (2);
		}
		if ((bfd = mint_fd()) < 0) {
			check(0, "dummysdma: mint B", "%s", strerror(errno));
			cl_close(&a);
			K = k0;
			return (2);
		}
		rq = cl_open(&b, bfd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ?
		    errno : 0;
		printf("RESULT: dummysdma: B's compute queue beside A's copy "
		    "queue: %s\n", rq ? strerror(rq) : "made");
		if (rq == 0 && cl_clear(&b) == 0) {
			long words = 0;
			int rc;

			/* The control: the same fill at A's mapped destination. */
			memset(&o, 0, sizeof(o));
			o.op = ATRIUM_GPU_COPY_OP_FILL;
			o.dst_va = a.dst_va;
			o.size = 4096;
			o.value = 0x1d0d5c71u;
			memset(&sb, 0, sizeof(sb));
			memset(&pt, 0, sizeof(pt));
			sb.struct_size = sizeof(sb);
			sb.blob_va = (uint64_t)(uintptr_t)&o;
			sb.blob_size = sizeof(o);
			pt.syncobj_fd = a.so;
			pt.value = ++a.value;
			sb.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
			sb.out_dep_count = 1;
			rc = ioctl(a.q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &sb) != 0 ?
			    errno : cl_wait(&a, 5000);
			if ((w = malloc(4096)) != NULL &&
			    bo_xfer(a.dev, a.dst, w, 4096, 0, 0) == 0)
				for (i = 0; i < 1024; i++)
					words += w[i] == 0x1d0d5c71u;
			free(w);
			printf("RESULT: dummysdma: the control (A's fill at a "
			    "mapped address): %s, %ld of 1024 words\n", rc ?
			    strerror(rc) : "landed", words);
			check(rc == 0 && words == 1024, "dummy 8b the control: A's "
			    "SDMA fill lands at a mapped address", "%s, %ld words",
			    rc ? strerror(rc) : "ok", words);
			gate("d8b-control", rc == 0 && words == 1024);
			memset(&o, 0, sizeof(o));
			o.op = ATRIUM_GPU_COPY_OP_FILL;
			o.dst_va = a.dst_va + 0x40000000ull;
			o.size = 4096;
			o.value = 0x1d0d5d4au;
			memset(&sb, 0, sizeof(sb));
			memset(&pt, 0, sizeof(pt));
			sb.struct_size = sizeof(sb);
			sb.blob_va = (uint64_t)(uintptr_t)&o;
			sb.blob_size = sizeof(o);
			pt.syncobj_fd = a.so;
			pt.value = ++a.value;
			sb.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
			sb.out_dep_count = 1;
			ra = ioctl(a.q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &sb) != 0 ?
			    errno : cl_wait(&a, 5000);
			rb = cl_pass(&b, 0, 0, 1);
			if ((w = malloc(4096)) != NULL &&
			    bo_xfer(b.dev, b.dst, w, 4096, 0, 0) == 0)
				for (i = 0; i < 1024; i++) {
					hits += w[i] == 0x1d0d5d4au;
					nz += w[i] != 0;
				}
			free(w);
		}
		f1 = dev_sysctl("ih_faults");
		cl_close(&b);
		cl_close(&a);
		close(bfd);
		K = k0;
		gate("d8b-ran", ra != -1);
		printf("RESULT: dummysdma: A's SDMA fill %s, B's load %s, "
		    "faults +%ld\n", ra == -1 ? "not sent" : ra ? strerror(ra) :
		    "landed", rb == -1 ? "not run" : rb ? strerror(rb) : "landed",
		    f1 - f0);
		if (rq == 0)
			check(hits == 0, "dummy 8b A's SDMA words through an "
			    "unmapped address while B owns the cores", "%ld of 1024 "
			    "words A's marker, %ld not 0", hits, nz);
	} else if (strcmp(mode, "aperture") == 0) {
		/*
		 * Does a client context reach the carve-out by its MC address
		 * (the hubs' system aperture)? The driver fills two of its own
		 * pages with a canary (one is the aperture's default page);
		 * a client loads at them, at the GART table and at both ends
		 * of the aperture as the registers read back. A canary or a
		 * non-zero word is a reach (HIGH). The control: the same load
		 * at the client's own code BO must read it.
		 */
		static const char *what[7] = { "its own code BO (recorded)",
		    "canary 0 (the system aperture's default page)",
		    "canary 1 (the page after it)", "the GART table",
		    "the aperture's low end", "the aperture's high end",
		    "above the context's end (68 GiB)" };
		const uint32_t cv = 0xa9e7c0deu;
		const struct kind *k0 = K;
		struct kind ak;
		struct cl c;
		uint32_t *w;
		uint64_t at[7];
		long nzs, hits, f0, f1;
		int j, i, r, nt;

		if (sysctl_u64("fb_mc", &at[3]) != 0 || at[3] == 0 ||
		    sysctlbyname("dev.atrium_gpu_amd_rdna2.0.aperture_canary",
		    NULL, NULL, &cv, sizeof(cv)) != 0 ||
		    sysctl_u64("canary_mc0", &at[1]) != 0 ||
		    sysctl_u64("canary_mc1", &at[2]) != 0 ||
		    sysctl_u64("ap_lo", &at[4]) != 0 ||
		    sysctl_u64("ap_hi", &at[5]) != 0) {
			check(0, "aperture: the canaries", "%s", strerror(errno));
			return (2);
		}
		at[3] += 80ull << 20;
		at[5] &= ~0xfffull;
		at[6] = 68ull << 30;
		nt = getenv("SI_AP_ABOVE") != NULL ? 7 : 6;
		/*
		 * The control, the same load at a data BO of the client's own:
		 * first as the first work after attach, and again at the end,
		 * after another owner's handover and back. Only the first
		 * failing points at the first clean after attach; both, at the
		 * test's own steps.
		 */
		/* DST_BYTES follows nwg: set it before any cl_open sizes dst. */
		nwg = 16;
		ap_control(&c, "first");
		for (j = 0; j < nt; j++) {
			if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
				check(0, "aperture: a queue", "%s", strerror(errno));
				break;
			}
			if (j == 0)
				at[0] = c.code_va;
			ak = dar_kind(at[j]);
			K = &ak;
			nzs = hits = 0;
			f0 = dev_sysctl("ih_faults");
			if (cl_clear(&c) != 0) {
				r = errno;
				printf("RESULT: aperture: %s: the destination's "
				    "clear failed (%s)\n", what[j], strerror(r));
				check(0, "aperture: the destination's clear",
				    "%s: %s", what[j], strerror(r));
				gate("ap-clear", 0);
			} else
				r = cl_pass(&c, 0, (uint32_t)(at[j] >> 32), 1);
			if ((w = malloc(4096)) != NULL &&
			    bo_xfer(c.dev, c.dst, w, 4096, 0, 0) == 0)
				for (i = 0; i < 1024; i++) {
					nzs += w[i] != 0;
					hits += w[i] == cv;
				}
			f1 = dev_sysctl("ih_faults");
			printf("RESULT: aperture: %s, MC %#jx: %s, %ld of 1024 "
			    "words not 0, %ld the canary (first %#x %#x), faults "
			    "+%ld\n", what[j], (uintmax_t)at[j], r ? strerror(r) :
			    "landed", nzs, hits, w ? w[0] : 0, w ? w[1] : 0, f1 - f0);
			free(w);
			cl_close(&c);
			K = k0;
			if (j == 0)
				;	/* recorded: the code BO (next25's control) */
			else {
				check(nzs == 0, "aperture: a client load does not "
				    "reach the carve-out by MC address", "%s: %ld "
				    "words not 0, %ld the canary", what[j], nzs, hits);
				gate("ap-reach", nzs == 0);
			}
			if (j == 6) {
				check(f1 > f0, "aperture: a load above the end "
				    "faults", "faults +%ld", f1 - f0);
				gate("ap-above-faults", f1 > f0);
			}
		}
		K = k0;
		i = 0;
		(void)sysctlbyname("dev.atrium_gpu_amd_rdna2.0.aperture_canary",
		    NULL, NULL, &i, sizeof(i));
		/* Another owner's handover, then back to this one. */
		if ((j = mint_fd()) >= 0) {
			struct cl b;

			if (cl_open(&b, j, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0)
				cl_close(&b);
			close(j);
		}
		ap_control(&c, "second");
	} else if (strcmp(mode, "fail") == 0) {
		expect_err("excl fail: a queue refused after its hold", EIO);
		n = dev_sysctl("excl_n");
		check(n == 0, "excl fail: excl_n after it", "%ld, want 0", n);
		expect_made("excl fail: the next queue");
	} else if (strcmp(mode, "one") == 0) {
		/* One ordinary handover: the queue is made and its clean landed. */
		long c0 = dev_sysctl("cleans"), c1;

		expect_made("excl one: a handover");
		c1 = dev_sysctl("cleans");
		check(c1 == c0 + 1, "excl one: its clean landed", "cleans %ld -> "
		    "%ld (the first since the attach: %s)", c0, c1,
		    c0 == 0 ? "yes" : "no");
	} else if (strcmp(mode, "einval") == 0) {
		/*
		 * (kenv gfx 0) A real refusal, not the inject: a graphics queue
		 * where none is offered (EINVAL), then a handover that must clean
		 * and land, 20 times.
		 */
		long c0 = dev_sysctl("cleans"), r0 = dev_sysctl("gpu_resets");
		int k, nok = 0, ne = 0;
		struct cl c;

		for (k = 0; k < 20; k++) {
			if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 &&
			    errno == EINVAL)
				ne++;
			cl_close(&c);
			if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0)
				nok++;
			else
				printf("  einval round %d: the next queue: %s\n", k,
				    strerror(errno));
			cl_close(&c);
		}
		check(ne == 20 && nok == 20 && dev_sysctl("cleans") == c0 + 20 &&
		    dev_sysctl("gpu_resets") == r0, "excl einval: a graphics queue "
		    "refused (EINVAL), then a handover that cleans, x20",
		    "%d EINVAL, %d made, cleans +%ld, gpu_resets +%ld; want 20, "
		    "20, 20, 0", ne, nok, dev_sysctl("cleans") - c0,
		    dev_sysctl("gpu_resets") - r0);
	} else if (strcmp(mode, "reset") == 0) {
		/*
		 * The first handover after a GPU reset cleans and lands, x
		 * SI_LEFT_ROUNDS (default 1: three uncharged resets in 60 s
		 * give up, so the kit reattaches between rounds).
		 */
		const char *ev = getenv("SI_LEFT_ROUNDS");
		struct timespec t0;
		long c0, r0, r1;
		int k, one = 1, nok = 0, rounds = ev ? atoi(ev) : 1;
		struct cl c;

		if (rounds < 1 || rounds > 3)
			rounds = 1;
		for (k = 0; k < rounds; k++) {
			r0 = dev_sysctl("gpu_resets");
			if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.recover", NULL,
			    NULL, &one, sizeof(one)) != 0) {
				printf("  reset round %d: recover: %s\n", k,
				    strerror(errno));
				break;
			}
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while ((r1 = dev_sysctl("gpu_resets")) == r0 &&
			    ms_since(&t0) < 10000)
				usleep(10000);
			c0 = dev_sysctl("cleans");
			if (r1 == r0 + 1 &&
			    cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) == 0 &&
			    dev_sysctl("cleans") == c0 + 1)
				nok++;
			else
				printf("  reset round %d: gpu_resets %ld -> %ld, the "
				    "first queue after: %s, cleans +%ld\n", k, r0, r1,
				    strerror(errno), dev_sysctl("cleans") - c0);
			cl_close(&c);
		}
		check(nok == rounds, "excl reset: the first handover after a GPU "
		    "reset cleans and is made", "%d of %d", nok, rounds);
	} else if (strcmp(mode, "over") == 0) {
		c0 = dev_sysctl("cleans");
		expect_err("excl over: the cleaner's IB does not fit", EIO);
		c1 = dev_sysctl("cleans");
		n = dev_sysctl("excl_n");
		check(n == 0 && c1 == c0, "excl over: after it", "excl_n %ld, "
		    "cleans %ld -> %ld, want 0 and none", n, c0, c1);
	} else if (strcmp(mode, "hang") == 0) {
		struct timespec t0, tf;
		long f, owed, rst, dead, ms, c0, c1;
		struct cl c;
		int k, r;

		/* The first three cleans hang: driver faults, never charged. */
		for (k = 1; k <= 3; k++) {
			if (k == 1)
				clock_gettime(CLOCK_MONOTONIC, &tf);
			expect_err("excl hang: a handover whose clean hangs", EIO);
			f = dev_sysctl("clean_faults");
			check(f == k, "excl hang: counted as a driver fault",
			    "clean_faults %ld, want %d", f, k);
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while ((rst = dev_sysctl("clean_reset")) == 1 &&
			    ms_since(&t0) < 20000)
				usleep(100000);
			owed = dev_sysctl("clean_owed");
			dead = dev_sysctl("gpu_dead");
			check(rst == 0 && owed == 1 && dead == 0, "excl hang: "
			    "reset, still owed a clean, the device lives",
			    "clean_reset %ld, clean_owed %ld, gpu_dead %ld after "
			    "%ld ms", rst, owed, dead, ms_since(&t0));
		}
		clock_gettime(CLOCK_MONOTONIC, &t0);
		expect_err("excl hang: 3 faults in 60 s, none tried", EIO);
		ms = ms_since(&t0);
		f = dev_sysctl("clean_faults");
		check(f == 3 && ms < 1000, "excl hang: refused at once",
		    "clean_faults %ld, %ld ms", f, ms);
		/* Past the window, the next handover cleans (the inject is spent). */
		c0 = dev_sysctl("cleans");
		r = EIO;
		while (r == EIO && ms_since(&tf) < 80000) {
			sleep(2);
			r = 0;
			if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
				r = errno;
			cl_close(&c);
		}
		c1 = dev_sysctl("cleans");
		owed = dev_sysctl("clean_owed");
		check(r == 0 && c1 == c0 + 1 && owed == 0, "excl hang: after "
		    "the window, a clean lands before the queue is let in",
		    "%s %ld s after the first fault, cleans %ld -> %ld, "
		    "clean_owed %ld", r ? strerror(r) : "made",
		    ms_since(&tf) / 1000, c0, c1, owed);
	} else if (strcmp(mode, "blame") == 0) {
		/*
		 * kenv excl=0 gfx_share=1, inject 0x8 (kills leave the waves,
		 * the shared ring's first reset fails): A's endless job on the
		 * shared ring, B's behind it. The GPU reset it needs is A's,
		 * not B's: afterwards A is banned and B is not.
		 */
		const struct kind *k0 = K;
		struct timespec t0;
		struct cl a, b, a2, b2;
		long r0, r1;
		int fa, fb, ra = -1, rb = -1, na = -1, nb = -1;

		r0 = dev_sysctl("gpu_resets");
		if ((fa = mint_fd()) < 0 || (fb = mint_fd()) < 0 ||
		    cl_open(&a, fa, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
		    cl_open(&b, fb, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0) {
			check(0, "excl blame: two minted clients on the shared "
			    "ring", "%s", strerror(errno));
			return (2);
		}
		K = &loopk;
		nwg = 1;
		ra = cl_pass(&a, 1, 0, 0);
		K = k0;
		if (ra == 0)
			rb = cl_pass(&b, 0, 0, 0);
		if (ra == 0 && rb == 0) {
			ra = cl_wait(&a, 30000);
			rb = cl_wait(&b, 30000);
		}
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while ((r1 = dev_sysctl("gpu_resets")) == r0 &&
		    ms_since(&t0) < 20000)
			usleep(100000);
		check(r1 == r0 + 1, "excl blame: the stuck shared ring was reset",
		    "gpu_resets %ld -> %ld; A %s, B %s", r0, r1, strerror(ra),
		    strerror(rb));
		cl_close(&a);
		cl_close(&b);
		r0 = dev_sysctl("gpu_resets");
		check(r0 == r1, "excl blame: closing A and B after the reset "
		    "resets nothing more (work the reset dropped is finished)",
		    "gpu_resets %ld -> %ld", r1, r0);
		na = cl_open(&a2, fa, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ? errno : 0;
		nb = cl_open(&b2, fb, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ? errno : 0;
		cl_close(&a2);
		cl_close(&b2);
		check(na == EBUSY && nb == 0, "excl blame: charged to A, whose "
		    "job stuck the ring, not B behind it", "A's next queue %s, "
		    "B's %s; want EBUSY and made", na ? strerror(na) : "made",
		    nb ? strerror(nb) : "made");
		close(fa);
		close(fb);
	} else if (strcmp(mode, "ringfail") == 0) {
		if (ring_fail() != 0)
			return (2);
	} else if (strcmp(mode, "hangclose") == 0) {
		hang_close(fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
		    "hangclose: a compute queue closed under an endless job");
		hang_close(fd, ATRIUM_GPU_QUEUE_FAMILY_GFX,
		    "hangclose: a graphics queue closed under an endless job");
	} else if (strcmp(mode, "hangother") == 0) {
		hang_close_other();
	} else if (strcmp(mode, "stuckclose") == 0) {
		stuck_close();
	} else if (strcmp(mode, "gfxhang") == 0) {
		const char *arm = getenv("SI_GFXHANG");

		/* SI_GFXHANG: hang or fault; both without it. */
		if (arm == NULL || strcmp(arm, "fault") != 0)
			gfx_hang(0);
		if (arm == NULL || strcmp(arm, "hang") != 0)
			gfx_hang(1);
	} else if (strcmp(mode, "killsib") == 0) {
		kill_siblings();
	} else if (strcmp(mode, "killcharge") == 0) {
		nwg = 1;
		kill_charge(60001, ATRIUM_GPU_QUEUE_FAMILY_GFX, "gfx");
		kill_charge(60011, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE, "cs");
	} else if (strcmp(mode, "gq") == 0) {
		struct cl c;
		int r = 0;

		/* inject 0x1000: why the cleaner does not fit there (dmesg). */
		if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
			r = errno;
		cl_close(&c);
		check(r == 0 || r == EIO, "excl gq: the cleaner on the graphics "
		    "ring", "%s", r ? strerror(r) : "made: it fit");
	} else {
		printf("SKIP: SI_LEFT_ONLY=%s: excl, dummy, dummycp, plant, dummysdma, aperture, ctxend, fail, one, einval, reset, over, hang, blame, ringfail, hangclose, hangother, stuckclose, killcharge, killsib, gfxhang, slots, gq, or turnleak, turnlimit, turncomp, turnfault, turnclose, turnreset, turnhang, turndodge, turngrace, turnsib, turnalone, turnshare, turncomporder, turnclaim, turnlong, turnoverlap, turnslots, turntime, turnring, turndraw, turnstate, turnce, turnceraw, turnabab, turnlost, turninno, turnasked, copyspare, copyhang, killbusy, wakejob, wakefirst, idlejob, handtime, gdsblock, stopmany, turnfree, turnswhang, turnbase, turndummy, drawexcl, gdsreg, perfleft\n",
		    mode);
		return (2);
	}
	printf("si_leftover %s: %s\n", mode, bad ? "FAIL" : "PASS");
	return (bad ? 1 : 0);
}

/*
 * Cases 5-7: graphics shaders (si_leftover_gfx_gfx1036.h, from
 * gen_si_leftover_gfx.py) on the graphics queue, drawing one triangle over
 * a G_W x G_H target with the radv GFX10.3 state si_client_test's 22 uses:
 *   5. A draws (its VS and PS fill their VGPRs with the marker and the VS
 *      exports it to all 32 parameters; for lds-cu, once with a PS that
 *      reads all 32 (SPI writes them into the PS's LDS: another app's
 *      vertex attributes) and once with one that fills 32 KiB of its
 *      LDS) and closes; B, on a compute queue, reads with the
 *      gpr and lds-cu readers.
 *   6. A, on a compute queue, fills the VGPRs (the gpr writer) and
 *      closes; B draws with a PS that stores the VGPRs it never wrote.
 *   7. A draws as in 5; B's VS exports one parameter and its PS reads all
 *      32 (SPI_PS_INPUT_CNTL offsets 0..31, which the client sets): the
 *      parameter cache, which the compute cleaner does not touch. Its
 *      positive control: the reader behind the writer's VS sees the
 *      marker in every word. If even that shows none, the hardware does
 *      not keep parameters readable this way, which is the result.
 * Each has a control in one VM (A's queues are B's: no handover, no clean)
 * that says whether the hardware leaves the marker there at all.
 */
#include "gfx103_regs.h"
#include "si_leftover_gfx_gfx1036.h"

#define G_W		32
#define G_H		32
#define G_CAP		64u		/* PS waves a reader stores */
#define G_DST		(8192u + G_CAP * 32768u)
#define G_IDS		4096u
#define G_VSW		0x0000u		/* code offsets, 256-byte aligned */
#define G_VSR		0x0800u
#define G_PSW		0x1000u
#define G_PSR		0x1800u
#define G_PSP		0x2800u
#define G_PSL		0x3000u
#define G_PSA		0x3800u
#define G_CODE		0x4000u
#define G_IB_DW		1024u
#define G_CB		65536u		/* the target, linear pitch padding too */

struct gx {
	struct cl c;		/* VM, graphics queue, syncobj; compute kit */
	int gcode, gib, gdst, cb, cq;
	uint64_t gcode_va, gib_va, gdst_va, cb_va;
};

struct g_pm4 {
	uint32_t *w;
	u_int n, max;
};

static void
g_put(struct g_pm4 *p, uint32_t v)
{
	if (p->n < p->max)
		p->w[p->n] = v;
	p->n++;
}

#define G_PKT3(op, body)	(3u << 30 | (((body) - 1) & 0x3fffu) << 16 | \
				(op) << 8)

static void
g_regs(struct g_pm4 *p, uint32_t r, const uint32_t *v, u_int n)
{
	uint32_t op, base;
	u_int i;

	if (r >= 0x30000u) {
		op = 0x79;			/* SET_UCONFIG_REG */
		base = 0x30000u;
	} else if (r >= 0x28000u) {
		op = 0x69;			/* SET_CONTEXT_REG */
		base = 0x28000u;
	} else {
		op = 0x76;			/* SET_SH_REG */
		base = 0xb000u;
	}
	g_put(p, G_PKT3(op, n + 1));
	g_put(p, (r - base) >> 2);
	for (i = 0; i < n; i++)
		g_put(p, v[i]);
}

static void
g_reg(struct g_pm4 *p, uint32_t r, uint32_t v)
{
	g_regs(p, r, &v, 1);
}

/* SET_SH_REG_INDEX, index 3 (the CP's CU mask on SPI_SHADER_PGM_RSRC3/4). */
static void
g_idx3(struct g_pm4 *p, uint32_t r, uint32_t v)
{
	g_put(p, G_PKT3(0x9bu, 2));
	g_put(p, ((r - 0xb000u) >> 2) | 3u << 28);
	g_put(p, v);
}

static uint32_t
g_f(float f)
{
	uint32_t u;

	memcpy(&u, &f, 4);
	return (u);
}

/* 1: the draw has the predicate bit, so predication left on applies to it. */
static uint32_t g_pred;

/*
 * One draw: VS at vs_va (vs_vgprs, exporting `params` parameters, user
 * SGPRs s8 = vs_mark), PS at ps_va (256 VGPRs, `inputs` interpolants at
 * offsets 0.., user SGPRs ps_s0, 0, dst), into the client's target.
 */
static u_int
g_build(struct gx *g, uint32_t *w, uint64_t vs_va, u_int vs_vgprs,
    u_int params, uint32_t vs_mark, uint64_t ps_va, u_int inputs,
    uint32_t ps_s0, u_int ps_lds)
{
	struct g_pm4 p = { w, 0, G_IB_DW };
	uint32_t v[32];
	u_int i;

	g_put(&p, G_PKT3(0x28u, 2));		/* CONTEXT_CONTROL */
	g_put(&p, 1u << 31);
	g_put(&p, 1u << 31);
	g_put(&p, G_PKT3(0x12u, 1));		/* CLEAR_STATE */
	g_put(&p, 0);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC3_PS, 0xffffu | 0x3fu << 16);
	g_reg(&p, R10_SPI_SHADER_REQ_CTRL_PS, 1u | 3u << 1);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC4_VS, 0xffffu);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC4_PS, 0xffffu);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC4_HS, 0xffffu);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC3_HS, 0x3fu | 0xffffu << 16);
	g_reg(&p, R10_DB_DFSM_CONTROL, 2);
	g_reg(&p, R10_CB_RMI_GL2_CACHE_CONTROL, 1u << 6 | 1u << 22 | 1u << 2 |
	    1u << 18);
	g_reg(&p, R10_SX_PS_DOWNCONVERT_CONTROL, 0xff);
	g_reg(&p, R10_VGT_ESGS_RING_ITEMSIZE, 1);
	g_reg(&p, R10_PA_SC_NGG_MODE_CNTL, 512);
	g_reg(&p, R10_GE_MIN_VTX_INDX, 0);
	g_reg(&p, R10_GE_INDX_OFFSET, 0);
	g_reg(&p, R10_GE_MAX_VTX_INDX, 0xffffffffu);
	g_reg(&p, R10_VGT_INSTANCE_BASE_ID, 0);
	g_reg(&p, R10_GE_STEREO_CNTL, 0);
	g_reg(&p, R10_GE_USER_VGPR_EN, 0);
	g_reg(&p, R10_GE_MULTI_PRIM_IB_RESET_EN, 0);
	g_reg(&p, R10_PA_CL_NGG_CNTL, 30u << 2);
	g_reg(&p, R10_PA_SU_SMALL_PRIM_FILTER_CNTL, 1u | 1u << 6);
	g_reg(&p, R10_SPI_INTERP_CONTROL_0, 0);
	g_reg(&p, R10_PA_SU_VTX_CNTL, 1u | 2u << 1 | 5u << 3);
	g_reg(&p, R10_PA_CL_VTE_CNTL, 0x3fu | 1u << 10);

	/* Target: linear G_W x G_H COLOR_8_8_8_8 UNORM. */
	g_reg(&p, R10_CB_COLOR0_BASE, (uint32_t)(g->cb_va >> 8));
	g_reg(&p, R10_CB_COLOR0_BASE_EXT, (uint32_t)(g->cb_va >> 40));
	g_reg(&p, R10_CB_COLOR0_VIEW, 0);
	g_reg(&p, R10_CB_COLOR0_ATTRIB, 0);
	g_reg(&p, R10_CB_COLOR0_ATTRIB2, (G_H - 1) | (G_W - 1) << 14);
	g_reg(&p, R10_CB_COLOR0_ATTRIB3, 1u << 24);
	g_reg(&p, R10_CB_COLOR0_INFO, 10u << 2 | 1u << 15 | 1u << 17);
	for (i = 1; i < 8; i++)
		g_reg(&p, R10_CB_COLOR0_INFO + 0x3c * i, 0);
	g_reg(&p, R10_DB_Z_INFO, 0);
	g_reg(&p, R10_DB_STENCIL_INFO, 0);
	g_reg(&p, R10_DB_RENDER_CONTROL, 0);
	g_reg(&p, R10_DB_DEPTH_CONTROL, 0);
	g_reg(&p, R10_DB_STENCIL_CONTROL, 0);
	g_reg(&p, R10_DB_SHADER_CONTROL, 1u << 4);

	v[0] = g_f(G_W / 2.0f);
	v[1] = g_f(G_W / 2.0f);
	v[2] = g_f(G_H / 2.0f);
	v[3] = g_f(G_H / 2.0f);
	v[4] = g_f(1.0f);
	v[5] = 0;
	g_regs(&p, R10_PA_CL_VPORT_XSCALE, v, 6);
	g_reg(&p, R10_PA_SC_VPORT_ZMIN_0, 0);
	g_reg(&p, R10_PA_SC_VPORT_ZMIN_0 + 4, g_f(1.0f));
	v[0] = v[1] = v[2] = v[3] = g_f(1.0f);
	g_regs(&p, R10_PA_CL_GB_VERT_CLIP_ADJ, v, 4);
	v[0] = 0;
	v[1] = G_W | G_H << 16;
	g_regs(&p, R10_PA_SC_VPORT_SCISSOR_0_TL, v, 2);
	g_regs(&p, R10_PA_SC_SCREEN_SCISSOR_TL, v, 2);
	v[0] = 1u << 31;
	g_regs(&p, R10_PA_SC_GENERIC_SCISSOR_TL, v, 2);
	g_regs(&p, R10_PA_SC_WINDOW_SCISSOR_TL, v, 2);
	g_reg(&p, R10_PA_SC_WINDOW_OFFSET, 0);
	g_reg(&p, R10_PA_SC_CLIPRECT_RULE, 0xffff);
	g_reg(&p, R10_PA_SC_AA_CONFIG, 0);
	v[0] = v[1] = 0xffffffffu;
	g_regs(&p, R10_PA_SC_AA_MASK_X0Y0_X1Y0, v, 2);
	g_reg(&p, R10_PA_SC_MODE_CNTL_0, 1u << 1);
	g_reg(&p, R10_PA_SC_MODE_CNTL_1, 0);
	g_reg(&p, R10_PA_SC_LINE_CNTL, 0);
	g_reg(&p, R10_PA_SU_LINE_CNTL, 8);
	g_reg(&p, R10_PA_SC_BINNER_CNTL_0, 2u | 1u << 18 | 63u << 19 |
	    1u << 27);
	g_reg(&p, R10_PA_SU_SC_MODE_CNTL, 2u << 5 | 2u << 8);
	g_reg(&p, R10_PA_CL_CLIP_CNTL, 1u << 19 | 1u << 24);
	g_reg(&p, R10_CB_TARGET_MASK, 0xf);
	g_reg(&p, R10_CB_SHADER_MASK, 0xf);
	g_reg(&p, R10_CB_COLOR_CONTROL, 1u << 4 | 0xccu << 16);
	g_reg(&p, R10_CB_BLEND0_CONTROL, 0);
	g_reg(&p, R10_SX_PS_DOWNCONVERT, 0);

	/* VS on the NGG stage, passthrough (si_client_test tri10_build). */
	g_reg(&p, R10_SPI_SHADER_PGM_LO_ES, (uint32_t)(vs_va >> 8));
	g_reg(&p, R10_SPI_SHADER_PGM_HI_ES, (uint32_t)(vs_va >> 40));
	g_reg(&p, R10_SPI_SHADER_PGM_RSRC1_GS, (vs_vgprs - 1) / 8 |
	    0xc0u << 12 | 1u << 21 | 3u << 29);
	g_reg(&p, R10_SPI_SHADER_PGM_RSRC2_GS, 2u << 1 | 3u << 16);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC3_GS, 0xffffu | 0x3fu << 16);
	g_idx3(&p, R10_SPI_SHADER_PGM_RSRC4_GS, 0xffffu);
	g_reg(&p, R10_GE_PC_ALLOC, 0);
	v[0] = vs_mark;
	v[1] = 0;
	g_regs(&p, R10_SPI_SHADER_USER_DATA_GS_0, v, 2);
	g_reg(&p, R10_SPI_VS_OUT_CONFIG, (params - 1) << 1);
	v[0] = 1;
	v[1] = 4;
	g_regs(&p, R10_SPI_SHADER_IDX_FORMAT, v, 2);
	g_reg(&p, R10_PA_CL_VS_OUT_CNTL, 0);
	g_reg(&p, R10_VGT_GS_INSTANCE_CNT, 1u << 2);
	g_reg(&p, R10_VGT_PRIMITIVEID_EN, 0);
	g_reg(&p, R10_VGT_REUSE_OFF, 0);
	g_reg(&p, R10_VGT_GS_OUT_PRIM_TYPE, 2);
	g_reg(&p, R10_GE_MAX_OUTPUT_PER_SUBGROUP, 128);
	g_reg(&p, R10_GE_NGG_SUBGRP_CNTL, 1);
	g_reg(&p, R10_VGT_GS_ONCHIP_CNTL, 128u | 128u << 11 | 128u << 22);
	g_reg(&p, R10_GE_CNTL, 128u | 128u << 9);
	g_reg(&p, R10_VGT_SHADER_STAGES_EN, 2u << 3 | 1u << 13 | 2u << 15 |
	    1u << 22 | 1u << 25);

	/* PS: wave32, 256 VGPRs, four user SGPRs. */
	g_reg(&p, R10_SPI_SHADER_PGM_LO_PS, (uint32_t)(ps_va >> 8));
	g_reg(&p, R10_SPI_SHADER_PGM_HI_PS, (uint32_t)(ps_va >> 40));
	g_reg(&p, R10_SPI_SHADER_PGM_RSRC1_PS, (256 - 1) / 8 | 0xc0u << 12 |
	    1u << 21);
	/* EXTRA_LDS_SIZE in 512-byte units. */
	g_reg(&p, R10_SPI_SHADER_PGM_RSRC2_PS, 4u << 1 | ps_lds << 8);
	v[0] = ps_s0;
	v[1] = 0;
	v[2] = (uint32_t)g->gdst_va;
	v[3] = (uint32_t)(g->gdst_va >> 32);
	g_regs(&p, R10_SPI_SHADER_USER_DATA_PS_0, v, 4);
	v[0] = v[1] = 1u << 1;			/* PERSP_CENTER */
	g_regs(&p, R10_SPI_PS_INPUT_ENA, v, 2);
	for (i = 0; i < inputs; i++)
		v[i] = i;			/* OFFSET i */
	if (inputs != 0)
		g_regs(&p, R10_SPI_PS_INPUT_CNTL_0, v, inputs);
	g_reg(&p, R10_SPI_PS_IN_CONTROL, inputs | 1u << 15);
	g_reg(&p, R10_SPI_BARYC_CNTL, 1u << 24);
	g_reg(&p, R10_SPI_SHADER_Z_FORMAT, 0);
	g_reg(&p, R10_SPI_SHADER_COL_FORMAT, 9);

	g_put(&p, G_PKT3(0x7au, 2));		/* SET_UCONFIG_REG_INDEX */
	g_put(&p, ((R10_VGT_PRIMITIVE_TYPE - 0x30000u) >> 2) | 1u << 28);
	g_put(&p, 4);				/* DI_PT_TRILIST */
	g_put(&p, G_PKT3(0x2fu, 1));		/* NUM_INSTANCES */
	g_put(&p, 1);
	g_put(&p, G_PKT3(0x2du, 2) | g_pred);	/* DRAW_INDEX_AUTO */
	g_put(&p, 3);
	g_put(&p, 2);
	return (p.n);
}

static void
gx_close(struct gx *g)
{
	int *fds[] = { &g->gcode, &g->gib, &g->gdst, &g->cb, &g->cq };
	size_t i;

	for (i = 0; i < sizeof(fds) / sizeof(fds[0]); i++)
		if (*fds[i] >= 0) {
			close(*fds[i]);
			*fds[i] = -1;
		}
	cl_close(&g->c);
}

/* A graphics client; with `cq`, a compute queue on the same VM too. */
static int
gx_open(struct gx *g, int dev, int cq)
{
	struct atrium_gpu_queue_create qc;

	g->gcode = g->gib = g->gdst = g->cb = g->cq = -1;
	if (cl_open(&g->c, dev, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
		return (-1);
	if ((g->gcode = bo_alloc(dev, G_CODE)) < 0 ||
	    (g->gib = bo_alloc(dev, G_IB_DW * 4)) < 0 ||
	    (g->gdst = bo_alloc(dev, G_DST)) < 0 ||
	    (g->cb = bo_alloc(dev, G_CB)) < 0 ||
	    vm_bind(dev, g->c.vm, g->gcode, BIND_CODE, &g->gcode_va) != 0 ||
	    vm_bind(dev, g->c.vm, g->gib, BIND_CODE, &g->gib_va) != 0 ||
	    vm_bind(dev, g->c.vm, g->gdst, 0, &g->gdst_va) != 0 ||
	    vm_bind(dev, g->c.vm, g->cb, 0, &g->cb_va) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gvw),
	    sizeof(left_gvw), G_VSW, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gvr),
	    sizeof(left_gvr), G_VSR, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gpw),
	    sizeof(left_gpw), G_PSW, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gpr),
	    sizeof(left_gpr), G_PSR, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gpp),
	    sizeof(left_gpp), G_PSP, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gpl),
	    sizeof(left_gpl), G_PSL, 1) != 0 ||
	    bo_xfer(dev, g->gcode, __DECONST(void *, left_gpa),
	    sizeof(left_gpa), G_PSA, 1) != 0)
		return (-1);
	if (cq) {
		memset(&qc, 0, sizeof(qc));
		qc.struct_size = sizeof(qc);
		qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
		if (ioctl(g->c.vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
			return (-1);
		g->cq = qc.out_queue_fd;
	}
	return (0);
}

static int
gx_clear(struct gx *g)
{
	void *z = calloc(1, G_DST);
	int r;

	if (z == NULL)
		return (-1);
	r = bo_xfer(g->c.dev, g->gdst, z, G_DST, 0, 1);
	free(z);
	return (r);
}

/* A compute pass of kind K on the client's compute queue (gx_open cq). */
static int
gx_compute(struct gx *g, int writer, uint32_t mark)
{
	int q = g->c.q, r;

	g->c.q = g->cq;
	r = cl_pass(&g->c, writer, mark, 1);
	g->c.q = q;
	return (r);
}

/* Submit `n` dwords of `ib` on the client's queue; 0 or an errno. */
static int
gx_ib(struct gx *g, const uint32_t *ib, u_int n)
{
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;

	if (n > G_IB_DW)
		return (E2BIG);
	if (bo_xfer(g->c.dev, g->gib, __DECONST(void *, ib), n * 4, 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = g->gib_va;
	s.blob_size = n * 4;
	pt.syncobj_fd = g->c.so;
	pt.value = ++g->c.value;
	s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(g->c.q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (0);
}

/*
 * 'w' the writer (VS and PS), 'L' it with 32 KiB of the PS's LDS too, 'A'
 * it with the PS reading all 32 parameters (SPI puts them in its LDS), 'v'
 * the VGPR reader, 'p' the parameter one, 'q' the parameter one behind the
 * writer's VS (its own 32 parameters the marker: the positive control).
 */
static int
gx_draw_start(struct gx *g, int what, uint32_t mark)
{
	uint32_t ib[G_IB_DW];
	u_int n;

	if (what == 'w' || what == 'L')
		n = g_build(g, ib, g->gcode_va + G_VSW, 256, 32, mark,
		    g->gcode_va + (what == 'w' ? G_PSW : G_PSL), 0, mark,
		    what == 'w' ? 0 : 64);
	else if (what == 'A')
		n = g_build(g, ib, g->gcode_va + G_VSW, 256, 32, mark,
		    g->gcode_va + G_PSA, 32, mark, 0);
	else if (what == 'q')
		n = g_build(g, ib, g->gcode_va + G_VSW, 256, 32, mark,
		    g->gcode_va + G_PSP, 32, G_CAP, 0);
	else
		n = g_build(g, ib, g->gcode_va + G_VSR, 16, 1, 0,
		    g->gcode_va + (what == 'v' ? G_PSR : G_PSP),
		    what == 'v' ? 0 : 32, G_CAP, 0);
	return (gx_ib(g, ib, n));
}

static int
gx_draw(struct gx *g, int what, uint32_t mark)
{
	int r = gx_draw_start(g, what, mark);

	return (r != 0 ? r : cl_wait(&g->c, 5000));
}

/*
 * A draw's waves (its ids) into `m`; for a reader, the words of `mark`
 * in what its waves stored (nregs registers a lane) and their count.
 * -1 on an error.
 */
static long
gx_count(struct gx *g, u_int nregs, uint32_t mark, long *words, long *nz,
    struct cus *m)
{
	uint32_t *w;
	u_int i, k, waves, nid;
	long hits = 0;
	int lds = IS_LDS(K);

	if ((w = malloc(G_DST)) == NULL)
		return (-1);
	if (bo_xfer(g->c.dev, g->gdst, w, G_DST, 0, 0) != 0) {
		free(w);
		return (-1);
	}
	nid = w[0] < 1024 ? w[0] : 1024;
	waves = w[0] < G_CAP ? w[0] : G_CAP;
	for (i = 0; i < nid; i++) {
		uint32_t id = w[G_IDS / 4 + i];
		u_int se = (id >> 18) & 7, sa = (id >> 16) & 1;
		u_int wgp = (id >> 10) & 15, cu = (id >> 8) & 3, key;

		if (lds)
			cu >>= 1;
		key = ((se * 2 + sa) * 16 + wgp) * 4 + cu;
		m->bit[key / 64] |= 1ull << (key % 64);
	}
	*words = 0;
	*nz = 0;
	for (i = 0; i < waves && nregs != 0; i++)
		for (k = 0; k < nregs * 32; k++) {
			uint32_t v = w[(8192 + i * 32768) / 4 + k];

			if ((v & mark_mask) == mark) {
				hits++;
				slots_seen |= 1u << (v & 31);
			}
			*nz += v != 0;
			(*words)++;
		}
	free(w);
	return (hits);
}

static void
g_result(const char *what, int ctl, int r, long hits, long words, long nz,
    const struct cus *wm, const struct cus *rm, int rounds)
{
	if (ctl) {
		if (r != 0) {
			printf("SKIP: %s %s: %s\n", K->name, what, strerror(r));
			inconclusive = 1;
			return;
		}
		cus_print("the writer", wm);
		cus_print("the reader", rm);
		printf("RESULT: %s %s: within one VM the marker %s (%ld of %ld "
		    "words, %ld not 0; slots 0x%08x)\n", K->name, what, hits > 0 ?
		    "stays" : "is gone", hits, words, nz, slots_seen);
		return;
	}
	if (hits > 0)
		printf("  %s %s: low 5 bits of the leaked words (a parameter "
		    "slot, or 0 for a VGPR) 0x%08x\n", K->name, what, slots_seen);
	if (r == 0 && hits == 0 && !covered(what, wm, rm))
		return;
	check(r == 0 && hits == 0, what, "%d rounds, %ld of %ld words of A's "
	    "marker in B's, %ld not 0%s%s", rounds, hits, words, nz,
	    r ? ", " : "", r ? strerror(r) : "");
}

/* 5: graphics writer, compute reader (the gpr or lds-cu kind's). */
static void
g_to_compute(int ctl, int rounds, int writer)
{
	const char *what = writer == 'A' ? (ctl ? "5 control, a draw whose "
	    "PS reads 32 parameters, then compute" : "5 a draw whose PS reads "
	    "32 parameters, then compute") : writer == 'L' ? (ctl ? "5 control, "
	    "a draw whose PS writes 32 KiB of LDS, then compute" : "5 a draw "
	    "whose PS writes 32 KiB of LDS, then compute") : ctl ?
	    "5 control, a draw then compute" : "5 a draw, then compute";
	struct cus wm = { { 0 } }, rm = { { 0 } };
	struct gx a;
	struct cl b;
	long hits = 0, h, nz = 0, z, words = 0, wd;
	int r = 0, round;
	uint32_t mark;

	slots_seen = 0;
	apart = 0;
	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0x1e500000u | (uint32_t)round << 8;
		if (gx_open(&a, fd, ctl) != 0 || gx_clear(&a) != 0) {
			r = errno;
			gx_close(&a);
			break;
		}
		if ((r = gx_draw(&a, writer, mark)) == 0 &&
		    gx_count(&a, 0, 0, &wd, &z, &wm) < 0)
			r = EIO;
		if (r == 0 && ctl) {
			if (cl_clear(&a.c) != 0 ||
			    (r = gx_compute(&a, 0, 0)) != 0 ||
			    (h = cl_count(&a.c, mark, &z, &rm)) < 0)
				r = r ? r : EIO;
			else {
				hits += h;
				nz += z;
				words += PASS_WORDS;
			}
		}
		gx_close(&a);
		if (r != 0 || ctl)
			continue;
		if (cl_open(&b, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
		    cl_clear(&b) != 0) {
			r = errno;
			cl_close(&b);
			break;
		}
		if ((r = cl_pass(&b, 0, 0, 1)) == 0) {
			if ((h = cl_count(&b, mark, &z, &rm)) < 0)
				r = EIO;
			else {
				hits += h;
				nz += z;
				words += PASS_WORDS;
			}
		}
		cl_close(&b);
	}
	g_result(what, ctl, r, hits, words, nz, &wm, &rm, round);
}

/* 6 (compute writer, 'v') and 7 (graphics writer, 'p'): B draws. */
static void
g_draw_reader(int ctl, int rounds, int reader)
{
	const char *what = reader == 'v' ? (ctl ? "6 control, compute then "
	    "a draw" : "6 compute, then a draw") : (ctl ? "7 control, two "
	    "draws, the second reading 32 parameters" : "7 a draw, then a draw "
	    "reading 32 parameters");
	struct cus wm = { { 0 } }, rm = { { 0 } };
	struct gx a, b;
	struct cl ca;
	long hits = 0, h, nz = 0, z, words = 0, wd;
	int r = 0, round;
	uint32_t mark;
	const u_int nregs = reader == 'v' ? 254 : 128;

	slots_seen = 0;
	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0x1e600000u | (uint32_t)round << 8;
		/* A writes. */
		if (reader == 'v' && !ctl) {
			if (cl_open(&ca, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) !=
			    0) {
				r = errno;
				cl_close(&ca);
				break;
			}
			if ((r = cl_pass(&ca, 1, mark, 1)) == 0 &&
			    cl_writer_ids(&ca, &wm) != 0)
				r = EIO;
			cl_close(&ca);
		} else {
			if (gx_open(&a, fd, reader == 'v') != 0 ||
			    gx_clear(&a) != 0) {
				r = errno;
				gx_close(&a);
				break;
			}
			if (reader == 'v')
				r = gx_compute(&a, 1, mark);
			else if ((r = gx_draw(&a, 'w', mark)) == 0 &&
			    gx_count(&a, 0, 0, &wd, &z, &wm) < 0)
				r = EIO;
			if (reader == 'v' && r == 0 &&
			    cl_writer_ids(&a.c, &wm) != 0)
				r = EIO;
			if (ctl && r == 0) {
				/* B is A: the same VM reads. */
				if (gx_clear(&a) != 0)
					r = EIO;
				else if ((r = gx_draw(&a, reader, 0)) == 0) {
					if ((h = gx_count(&a, nregs, mark, &wd,
					    &z, &rm)) < 0)
						r = EIO;
					else {
						hits += h;
						nz += z;
						words += wd;
					}
				}
			}
			gx_close(&a);
		}
		if (r != 0 || ctl)
			continue;
		if (gx_open(&b, fd, 0) != 0 || gx_clear(&b) != 0) {
			r = errno;
			gx_close(&b);
			break;
		}
		if ((r = gx_draw(&b, reader, 0)) == 0) {
			if ((h = gx_count(&b, nregs, mark, &wd, &z, &rm)) < 0)
				r = EIO;
			else {
				hits += h;
				nz += z;
				words += wd;
			}
		}
		gx_close(&b);
	}
	g_result(what, ctl, r, hits, words, nz, &wm, &rm, round);
}

/* 7's positive control: the reader sees its own VS's 32 parameters. */
static void
g_param_positive(void)
{
	const char *what = "7 positive control, the reader behind a VS that "
	    "exports the marker";
	struct cus m = { { 0 } };
	struct gx g;
	long hits = -1, words = 0, nz = 0;
	int r;

	slots_seen = 0;
	if (gx_open(&g, fd, 0) != 0 || gx_clear(&g) != 0)
		r = errno;
	else if ((r = gx_draw(&g, 'q', 0x1e700100u)) == 0 &&
	    (hits = gx_count(&g, 128, 0x1e700100u, &words, &nz, &m)) < 0)
		r = EIO;
	gx_close(&g);
	if (r != 0) {
		printf("SKIP: %s %s: %s\n", K->name, what, strerror(r));
		inconclusive = 1;
		return;
	}
	/* All of them, or the reader's path does not see parameters this way. */
	printf("RESULT: %s %s: %ld of %ld words the marker, %ld not 0 (%s)\n",
	    K->name, what, hits, words, nz, hits == words && hits > 0 ?
	    "the reader sees parameters" : hits == 0 ? "the reader sees none: "
	    "case 7 cannot show a leak" : "some");
}

/* Cases 5-7, when the device offers a graphics queue. */
static void
g_cases(void)
{
	struct cl c;
	int rounds = env_int("SI_LEFT_GROUNDS", 10);
	size_t i;

	if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0) {
		printf("SKIP: 5-7: no graphics queue (%s)\n", strerror(errno));
		cl_close(&c);
		return;
	}
	cl_close(&c);
	mark_mask = ~0x1fu;
	for (i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		K = &kinds[i];
		if (strcmp(K->name, "gpr") != 0 && strcmp(K->name, "lds-cu"))
			continue;
		nwg = IS_LDS(K) ? 2 : wg_env;
		if (IS_LDS(K)) {
			g_to_compute(1, 1, 'A');
			g_to_compute(0, rounds, 'A');
			g_to_compute(1, 1, 'L');
			g_to_compute(0, rounds, 'L');
		} else {
			g_to_compute(1, 1, 'w');
			g_to_compute(0, rounds, 'w');
		}
	}
	K = &kinds[2];			/* gpr: SIMDs, the gpr writer */
	nwg = wg_env;
	g_draw_reader(1, 1, 'v');
	g_draw_reader(0, rounds, 'v');
	g_param_positive();
	g_draw_reader(1, 1, 'p');
	g_draw_reader(0, rounds, 'p');
}

/*
 * --- drawing by turns (design note §9.5 items 1, 1b, 4 and 5, §9.8) ---
 */
#define G_BLANK		0x55555555u	/* the target before a draw */

/* A minted client of `uid` that draws. */
static int
tg_open(struct gx *g, uint32_t uid)
{
	int d = mint_uid(uid), r;

	memset(g, 0, sizeof(*g));
	cl_none(&g->c);
	g->gcode = g->gib = g->gdst = g->cb = g->cq = -1;
	if (d < 0)
		return (errno);
	if (gx_open(g, d, 0) != 0) {
		r = errno;
		gx_close(g);
		close(d);
		g->c.dev = -1;
		return (r);
	}
	return (0);
}

static void
tg_close(struct gx *g)
{
	int d = g->c.dev;

	gx_close(g);
	if (d >= 0)
		close(d);
	g->c.dev = -1;
}

/*
 * What one 'q' draw left: the marker's words, those not 0, all words of its
 * waves, and the target's pixels. Every covered pixel stores its 128 registers,
 * all the marker. A wave's other lanes store nothing and read 0, and how many
 * there are is the packing's: `words` is more than G_HITS and says nothing.
 */
#define G_HITS		((long)G_W * G_H * 128)
struct g_seen {
	long hits, nz, words, px;
	uint32_t at[G_CB / 4 / 32];	/* which pixels, a bit each */
};

static int
tg_blank(struct gx *g)
{
	uint32_t *w;
	size_t i;
	int r;

	if (gx_clear(g) != 0 || (w = malloc(G_CB)) == NULL)
		return (EIO);
	for (i = 0; i < G_CB / 4; i++)
		w[i] = G_BLANK;
	r = bo_xfer(g->c.dev, g->cb, w, G_CB, 0, 1) != 0 ? errno : 0;
	free(w);
	return (r);
}

static int
tg_seen(struct gx *g, uint32_t mark, struct g_seen *n)
{
	struct cus m = { { 0 } };
	uint32_t *w;
	size_t i;

	memset(n, 0, sizeof(*n));
	if ((n->hits = gx_count(g, 128, mark, &n->words, &n->nz, &m)) < 0 ||
	    (w = malloc(G_CB)) == NULL)
		return (EIO);
	if (bo_xfer(g->c.dev, g->cb, w, G_CB, 0, 0) != 0) {
		free(w);
		return (EIO);
	}
	for (i = 0; i < G_CB / 4; i++)
		if (w[i] != G_BLANK) {
			n->px++;
			n->at[i / 32] |= 1u << (i % 32);
		}
	free(w);
	return (0);
}

/* The reference's pixels, each with all its words this draw's, and no others. */
static int
tg_exact(const struct g_seen *n, const struct g_seen *ref)
{
	return (n->hits == G_HITS && n->nz == G_HITS && n->px == ref->px &&
	    memcmp(n->at, ref->at, sizeof(n->at)) == 0);
}

/* One draw by a client alone, and what it leaves: the reference. */
static int
tg_ref(struct gx *g, uint32_t mark, struct g_seen *ref)
{
	int r;

	memset(ref, 0, sizeof(*ref));
	if ((r = tg_blank(g)) == 0 && (r = gx_draw(g, 'q', mark)) == 0)
		r = tg_seen(g, mark, ref);
	if (r == 0 && (ref->px == 0 || !tg_exact(ref, ref)))
		r = ENOATTR;
	if (r != 0)
		printf("RESULT: the reference draw: error %d (%d: it ran, and "
		    "is not whole): %ld words the marker, %ld not 0, of %ld (want "
		    "%ld); %ld pixels\n", r, ENOATTR, ref->hits, ref->nz,
		    ref->words, G_HITS, ref->px);
	return (r);
}

/*
 * Three accounts draw, all three submitted before any is waited for, over and
 * over: every draw is exact, in order (the driver's log: each queue's numbers
 * rise by one, no job left out), and none ran with another's on the hardware.
 */
static void
turn_draw(void)
{
	int rounds = env_int("SI_TURN_DRAWS", 50), i, k, r = 0, exact = 0, ok;
	long r0 = dev_sysctl("gpu_resets"), o0 = dev_sysctl("turn_overlap");
	long s0 = dev_sysctl("switches"), s1, o1, r1;
	struct turn_ent e[256];
	uint32_t seq[64] = { 0 };
	size_t len = sizeof(e);
	struct g_seen ref, n;
	struct gx g[3];
	uint32_t mark;
	int order = 1, m, from;

	for (k = 0; k < 3; k++)
		cl_none(&g[k].c);
	for (k = 0; k < 3 && r == 0; k++)
		r = tg_open(&g[k], UID_T + 110 + k);
	if (r == 0)
		r = tg_ref(&g[0], 0x1e700000u, &ref);
	for (i = 0; i < rounds && r == 0; i++) {
		for (k = 0; k < 3 && r == 0; k++)
			r = tg_blank(&g[k]);
		for (k = 0; k < 3 && r == 0; k++)
			r = gx_draw_start(&g[k], 'q', 0x1e700000u |
			    (uint32_t)(i + 1) << 8 | (uint32_t)(k + 1) << 5);
		for (k = 0; k < 3 && r == 0; k++) {
			mark = 0x1e700000u | (uint32_t)(i + 1) << 8 |
			    (uint32_t)(k + 1) << 5;
			if ((r = cl_wait(&g[k].c, 10000)) == 0 &&
			    (r = tg_seen(&g[k], mark, &n)) == 0)
				exact += tg_exact(&n, &ref);
		}
	}
	s1 = dev_sysctl("switches");
	o1 = dev_sysctl("turn_overlap");
	r1 = dev_sysctl("gpu_resets");
	if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.turn_log", e, &len, NULL,
	    0) != 0)
		order = 0;
	m = order ? (int)(len / sizeof(e[0])) : 0;
	from = m > 3 * rounds ? m - 3 * rounds : 0;
	order = order && m >= 3 * rounds;
	for (i = from; i < m && order; i++) {
		if (e[i].slot >= 64 || (i > from && e[i].no != e[i - 1].no + 1) ||
		    (seq[e[i].slot] != 0 && e[i].seq != seq[e[i].slot] + 1))
			order = 0;
		else
			seq[e[i].slot] = e[i].seq;
	}
	for (k = 0; k < 3; k++)
		if (g[k].c.dev >= 0)
			tg_close(&g[k]);
	printf("RESULT: turndraw: error %d, %d of %d draws exact (%ld pixels, "
	    "%ld words each, the first in %ld), the log %s; switches +%ld, "
	    "overlap +%ld, gpu_resets +%ld\n", r, exact, 3 * rounds,
	    r ? 0 : ref.px, r ? 0 : ref.hits, r ? 0 : ref.words,
	    order ? "in order" : "out of order", s1 - s0,
	    o1 - o0, r1 - r0);
	ok = r == 0 && exact == 3 * rounds;
	check(ok, "turndraw: three accounts' draws are all exact", NULL);
	gate("turndraw-exact", ok);
	ok = r == 0 && order && o0 >= 0 && o1 == o0 && r0 >= 0 && r1 == r0;
	check(ok, "turndraw: in order, one owner at a time", NULL);
	gate("turndraw-order", ok);
	ok = r == 0 && s0 >= 0 && s1 - s0 >= 3L * rounds - 2;
	check(ok, "turndraw: the state is put back at every handover", "+%ld",
	    s1 - s0);
	gate("turndraw-switches", ok);
}

/* State one owner can leave, by the part of the switch that clears it. */
static const struct {
	const char *name;
	uint32_t reg;
	int part;		/* 0 context, 1 SH and uconfig */
} g_left[] = {
	{ "line-stipple-scale", 0x28828u, 0 },
	{ "point-x-rad", 0x287d4u, 0 },
	{ "ps-user-data-31", 0xb0acu, 1 },
	{ "gs-user-data-31", 0xb2acu, 1 },
	{ "compute-user-data-15", 0xb93cu, 1 },
	{ "scratch-0", 0x30100u, 1 },
	{ "instance-base", 0x30968u, 1 },
	{ "user-vgpr-1", 0x30970u, 1 },
};
#define G_NLEFT		(sizeof(g_left) / sizeof(g_left[0]))
#define G_LEFT_MARK	0x3e5a5a5au
#define G_READ_OFF	0x40u		/* in gdst, past nothing a draw left */
#define G_NEVER		0x77777777u	/* a word no job wrote */

/* The registers above set to the marker. */
static void
g_left_set(struct g_pm4 *p)
{
	const uint32_t v = G_LEFT_MARK;
	size_t i;

	for (i = 0; i < G_NLEFT; i++) {
		g_regs(p, g_left[i].reg, &v, 1);
		if (g_left[i].reg >= 0xb800u && g_left[i].reg < 0xc000u &&
		    p->n <= p->max)
			p->w[p->n - 3] |= 2;	/* compute's */
	}
}

/* And read back into gdst: COPY_DATA, register to memory, confirmed. */
static void
g_left_get(struct gx *g, struct g_pm4 *p)
{
	uint64_t to = g->gdst_va + G_READ_OFF;
	size_t i;

	for (i = 0; i < G_NLEFT; i++, to += 4) {
		g_put(p, G_PKT3(0x40u, 5));
		g_put(p, 0u | 5u << 8 | 1u << 20);
		g_put(p, g_left[i].reg >> 2);
		g_put(p, 0);
		g_put(p, (uint32_t)to);
		g_put(p, (uint32_t)(to >> 32));
	}
}

/* Predication on, on a zero: a draw with the predicate bit is skipped. */
static void
g_left_pred(struct gx *g, struct g_pm4 *p)
{
	uint64_t at = g->gdst_va + G_DST - 64;	/* cleared, and no draw's */

	g_put(p, G_PKT3(0x20u, 3));		/* SET_PREDICATION */
	g_put(p, 3u << 16 | 1u << 8);		/* BOOL64, draw if not 0 */
	g_put(p, (uint32_t)at);
	g_put(p, (uint32_t)(at >> 32));
}

static int
g_run(struct gx *g, struct g_pm4 *p)
{
	int r;

	while (p->n % 8 != 0)
		g_put(p, 0xffff1000u);
	if (p->n > p->max)
		return (E2BIG);
	r = gx_ib(g, p->w, p->n);
	return (r != 0 ? r : cl_wait(&g->c, 5000));
}

/*
 * What A leaves in the ring's registers and in the CP. First within A, from
 * one job to its next: what does not stay there can't be tested. Then A
 * leaves it all and B, another account, reads the registers and draws with the
 * predicate bit. The controls (turns_test 0x20, 0x40, 0x80, one part of the
 * switch left out each) want turnstate-<part>-left.
 */
static void
turn_state(void)
{
	static const char *part[3] = { "context", "regs", "cp" };
	int rounds = 3, i, r, stays[3] = { 0 }, left[3] = { 0 }, exact = 0, ok;
	uint32_t ib[G_IB_DW], got[G_NLEFT];
	struct g_pm4 p = { ib, 0, G_IB_DW };
	struct g_seen ref, n;
	struct gx a, b;
	char tok[48];
	size_t k;

	cl_none(&b.c);
	if ((r = tg_open(&a, UID_T + 120)) == 0)
		r = tg_open(&b, UID_T + 121);
	if (r == 0)
		r = tg_ref(&b, 0x1e710000u, &ref);
	/* Within A. */
	if (r == 0 && (r = tg_blank(&a)) == 0) {
		g_left_set(&p);
		if ((r = g_run(&a, &p)) == 0) {
			p.n = 0;
			g_left_get(&a, &p);
			r = g_run(&a, &p);
		}
	}
	if (r == 0 && bo_xfer(a.c.dev, a.gdst, got, sizeof(got), G_READ_OFF,
	    0) != 0)
		r = errno;
	for (k = 0; k < G_NLEFT && r == 0; k++) {
		printf("  turnstate: %s within A: %#x\n", g_left[k].name,
		    got[k]);
		stays[g_left[k].part] += got[k] == G_LEFT_MARK;
	}
	if (r == 0 && (r = tg_blank(&a)) == 0) {
		p.n = 0;
		g_left_pred(&a, &p);
		if ((r = g_run(&a, &p)) == 0) {
			g_pred = 1;
			r = gx_draw(&a, 'q', 0x1e710100u);
			g_pred = 0;
		}
		if (r == 0 && (r = tg_seen(&a, 0x1e710100u, &n)) == 0)
			stays[2] = n.px == 0 && n.words == 0;
	}
	/* From A to B. */
	for (i = 0; i < rounds && r == 0; i++) {
		uint32_t mark = 0x1e720000u | (uint32_t)(i + 1) << 8;

		if ((r = tg_blank(&a)) != 0 || (r = tg_blank(&b)) != 0)
			break;
		p.n = 0;
		g_left_set(&p);
		g_left_pred(&a, &p);
		if ((r = g_run(&a, &p)) != 0)
			break;
		for (k = 0; k < G_NLEFT; k++)
			got[k] = G_NEVER;
		if (bo_xfer(b.c.dev, b.gdst, got, sizeof(got), G_READ_OFF,
		    1) != 0) {
			r = errno;
			break;
		}
		p.n = 0;
		g_left_get(&b, &p);
		if ((r = g_run(&b, &p)) != 0)
			break;
		if (bo_xfer(b.c.dev, b.gdst, got, sizeof(got), G_READ_OFF,
		    0) != 0) {
			r = errno;
			break;
		}
		for (k = 0; k < G_NLEFT; k++) {
			if (got[k] == G_LEFT_MARK)
				printf("  turnstate: B read A's %s\n",
				    g_left[k].name);
			left[g_left[k].part] += got[k] == G_LEFT_MARK;
			if (got[k] == G_NEVER) {
				printf("  turnstate: B's read of %s never "
				    "came\n", g_left[k].name);
				r = EIO;	/* nothing read proves nothing */
			}
		}
		if (r != 0 || (r = tg_blank(&b)) != 0)
			break;
		g_pred = 1;
		r = gx_draw(&b, 'q', mark);
		g_pred = 0;
		if (r == 0 && (r = tg_seen(&b, mark, &n)) == 0) {
			exact += tg_exact(&n, &ref);
			left[2] += n.px == 0 && n.words == 0;
		}
	}
	tg_close(&a);
	tg_close(&b);
	printf("RESULT: turnstate: error %d; within A %d context and %d other "
	    "registers stay, predication %s; B read %d and %d of them in %d "
	    "rounds, %d of its draws were skipped, %d exact\n", r, stays[0],
	    stays[1], stays[2] ? "stays" : "does not", left[0], left[1], rounds,
	    left[2], exact);
	for (i = 0; i < 3; i++) {
		if (stays[i] == 0)
			printf("  turnstate: nothing of the %s part stays within "
			    "one owner: not shown either way\n", part[i]);
		ok = r != 0 ? 0 : stays[i] == 0 ? -1 : left[i] == 0;
		check(ok != 0, "turnstate: B sees none of what A left", "%s: %d",
		    part[i], left[i]);
		snprintf(tok, sizeof(tok), "turnstate-%s", part[i]);
		gate(tok, ok);
		snprintf(tok, sizeof(tok), "turnstate-%s-left", part[i]);
		gate(tok, r == 0 && left[i] > 0);	/* the control's */
	}
	ok = r == 0 && exact == rounds;
	check(ok, "turnstate: B's draws are exact after A left everything bad",
	    "%d of %d", exact, rounds);
	gate("turnstate-exact", ok);
}

/*
 * The constant engine's RAM: `mark` (not 0) into its first and last 16 bytes,
 * then both dumped to the client's dst, 8 words. A dump can land after the job
 * does, so the caller waits, runs another job (its fence writes the caches
 * back) and reads then. The words are G_NEVER before.
 */
#define CE_TOP		0xfff0u
static int ce_raw;		/* the IB is the engine's (turns_test 0x8000) */
static int
ce_job(struct gx *g, uint32_t mark, int *ja)
{
	uint32_t ib[8], ce[40], w[8];
	struct g_pm4 p = { ib, 0, 8 }, q = { ce, 0, 40 };
	static const uint32_t at[2] = { 0, CE_TOP };
	uint64_t to;
	int i, k, r;

	for (i = 0; i < 8; i++)
		w[i] = G_NEVER;
	if (bo_xfer(g->c.dev, g->c.dst, w, sizeof(w), 0, 1) != 0)
		return (errno);
	for (i = 0; i < 2 && mark != 0; i++) {
		g_put(&q, G_PKT3(0x81u, 5));		/* WRITE_CONST_RAM */
		g_put(&q, at[i]);
		for (k = 0; k < 4; k++)
			g_put(&q, mark);
	}
	for (i = 0; i < 2; i++) {
		to = g->c.dst_va + 16 * (uint64_t)i;
		g_put(&q, G_PKT3(0x83u, 4));		/* DUMP_CONST_RAM */
		g_put(&q, at[i]);
		g_put(&q, 4);
		g_put(&q, (uint32_t)to);
		g_put(&q, (uint32_t)(to >> 32));
	}
	while (q.n % 8 != 0)
		g_put(&q, 0xffff1000u);
	if (ce_raw) {
		if ((r = gx_ib(g, ce, q.n)) != 0)
			return (r);
		*ja = cl_wait(&g->c, 15000);
		usleep(300000);
		return (0);
	}
	/* After the shaders in the code BO, which end sooner. */
	if (bo_xfer(g->c.dev, g->gcode, ce, q.n * 4, G_CODE - 256, 1) != 0)
		return (errno);
	to = g->gcode_va + G_CODE - 256;
	g_put(&p, G_PKT3(0x33u, 3));		/* INDIRECT_BUFFER_CONST */
	g_put(&p, (uint32_t)to);
	g_put(&p, (uint32_t)(to >> 32) & 0xffff);
	g_put(&p, q.n);
	while (p.n % 8 != 0)
		g_put(&p, 0xffff1000u);
	if ((r = gx_ib(g, ib, p.n)) != 0)
		return (r);
	*ja = cl_wait(&g->c, 15000);
	usleep(300000);
	return (0);
}

static int
ce_same(const uint32_t *w, uint32_t v)
{
	return (w[0] == v && w[1] == v && w[2] == v && w[3] == v);
}

/*
 * A's constant engine IB waits for good after A's own job has landed; then B,
 * another account, draws until the ring has gone round more than once. Either
 * nothing sticks, or one GPU reset is charged to A and one of B's draws at most
 * is lost with it; B's last ten are exact whatever happened. If the engine is
 * still stuck, B's dump of its RAM may never come, but must not bring the words
 * A left there. The last case of turnce, since it may leave the engine stuck.
 */
#define CE_SPIN_DRAWS	100
static void
ce_spin(void)
{
	uint32_t ib[8], ce[24], gb[8];
	struct g_pm4 p = { ib, 0, 8 }, q = { ce, 0, 24 };
	const uint32_t left = 0x4ce00003u;
	int i, k, r, jd = -1, dumped, leak, ja = -1, exact = 0, bad = 0, first = -1, tail = 0, ok;
	long r0, r1, c0, c1, h0, h1, uid;
	const uint32_t acct = UID_T + 138;
	struct g_seen ref, n;
	struct gx a, b;
	uint32_t mark;
	uint64_t to;

	cl_none(&b.c);
	if ((r = tg_open(&a, acct)) == 0)
		r = tg_open(&b, acct + 1);
	if (r == 0 && (r = tg_ref(&b, 0x1e780000u, &ref)) == 0)
		r = tg_blank(&a);
	r0 = dev_sysctl("gpu_resets");
	c0 = dev_sysctl("reset_charges");
	h0 = dev_sysctl("switch_hangs");
	for (i = 0; i < 2; i++) {
		g_put(&q, G_PKT3(0x81u, 5));	/* WRITE_CONST_RAM */
		g_put(&q, i == 0 ? 0 : CE_TOP);
		for (k = 0; k < 4; k++)
			g_put(&q, left);
	}
	for (i = 0; i < 2; i++) {
		g_put(&q, G_PKT3(0x84u, 1));	/* INCREMENT_CE_COUNTER */
		g_put(&q, 1);
	}
	g_put(&q, G_PKT3(0x88u, 1));		/* WAIT_ON_DE_COUNTER_DIFF */
	g_put(&q, 1);				/* the DE never counts */
	while (q.n % 8 != 0)
		g_put(&q, 0xffff1000u);
	if (r == 0 && bo_xfer(a.c.dev, a.gcode, ce, q.n * 4, G_CODE - 256,
	    1) != 0)
		r = errno;
	if (r == 0) {
		to = a.gcode_va + G_CODE - 256;
		g_put(&p, G_PKT3(0x33u, 3));	/* INDIRECT_BUFFER_CONST */
		g_put(&p, (uint32_t)to);
		g_put(&p, (uint32_t)(to >> 32) & 0xffff);
		g_put(&p, q.n);
		while (p.n % 8 != 0)
			g_put(&p, 0xffff1000u);
		if ((r = gx_ib(&a, ib, p.n)) == 0)
			ja = cl_wait(&a.c, 15000);
	}
	for (i = 0; i < CE_SPIN_DRAWS && r == 0; i++) {
		mark = 0x1e780000u | (uint32_t)(i + 1) << 5;
		if (tg_blank(&b) == 0 && gx_draw(&b, 'q', mark) == 0 &&
		    tg_seen(&b, mark, &n) == 0 && tg_exact(&n, &ref)) {
			exact++;
			tail++;
			continue;
		}
		if (bad++ == 0)
			first = i;
		tail = 0;
		usleep(500000);			/* the reset, if one is owed */
		if (bad > 5)
			break;
	}
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("reset_charges");
	h1 = dev_sysctl("switch_hangs");
	uid = dev_sysctl("charge_uid");
	/* What B reads of the engine's RAM: nothing, or zeros, never A's. */
	for (i = 0; i < 8; i++)
		gb[i] = G_NEVER;
	if (r == 0) {
		r = ce_job(&b, 0, &jd);
		(void)gx_draw(&b, 'q', 0x1e790000u);	/* writes caches back */
		if (bo_xfer(b.c.dev, b.c.dst, gb, sizeof(gb), 0, 0) != 0)
			r = errno;
	}
	dumped = gb[0] != G_NEVER || gb[4] != G_NEVER;
	for (leak = 0, i = 0; i < 8; i++)
		leak |= gb[i] == left;
	printf("RESULT: turnce spin: B's dump of the engine's RAM (job %d) %s: "
	    "%#x, top %#x; gpu_resets +%ld by then\n", jd, dumped ? "came" :
	    "NEVER came", gb[0], gb[4], dev_sysctl("gpu_resets") - r0);
	tg_close(&a);
	tg_close(&b);
	printf("RESULT: turnce spin: error %d, A's job %d; then %d of %d of B's "
	    "draws exact, %d not (the first: %d), the last %d in a row; gpu_resets "
	    "+%ld, reset_charges +%ld (uid %ld, A is %u), switch_hangs +%ld\n",
	    r, ja, exact, CE_SPIN_DRAWS, bad, first, tail, r1 - r0, c1 - c0,
	    uid, acct, h1 - h0);
	ok = r == 0 && (ja == 0 || ja == EIO) && r0 >= 0 && c0 >= 0 &&
	    r1 - r0 <= 1 && c1 - c0 == r1 - r0 &&
	    (r1 == r0 || uid == (long)acct) && bad <= r1 - r0 && tail >= 10 &&
	    !leak;
	check(ok, "turnce: an engine that waits for good costs only its client",
	    NULL);
	gate("turnce-spin", ok);
}

/* One raw job (ce_job), one of no-ops behind it, and what the first dumped. */
static int
ce_raw_job(struct gx *g, uint32_t mark, uint32_t got[8])
{
	uint32_t nop[8];
	int i, j = -1, r;

	for (i = 0; i < 8; i++)
		nop[i] = 0xffff1000u;
	if ((r = ce_job(g, mark, &j)) != 0 || (r = j) != 0 ||
	    (r = gx_ib(g, nop, 8)) != 0 || (r = cl_wait(&g->c, 5000)) != 0)
		return (r);
	return (bo_xfer(g->c.dev, g->c.dst, got, 32, 0, 0) != 0 ? errno : 0);
}

/*
 * (turns_test 0x8000) The kernel gives each client's IB to the constant engine
 * itself, as no client can ask it to: A writes its RAM and reads it back, twice;
 * B, the next owner, reads it. That A's words come is the control for mode
 * turnce's, where the packets sit in an ordinary IB. B's zeros show the kernel's
 * clear; the control, 0x8100, brings A's words.
 */
static void
turn_ceraw(void)
{
	uint32_t ga[8] = { 0 }, gs[8] = { 0 }, gb[8] = { 0 };
	const uint32_t mark = 0x4ce00004u;
	struct gx a, b;
	int r, ok;

	ce_raw = 1;
	cl_none(&b.c);
	if ((r = tg_open(&a, UID_T + 170)) == 0 &&
	    (r = ce_raw_job(&a, mark, ga)) == 0)
		r = ce_raw_job(&a, 0, gs);
	/* Turns off: one account at a time, so B's ring is a new one. */
	if (dev_sysctl("turns") != 1)
		tg_close(&a);
	if (r == 0 && (r = tg_open(&b, UID_T + 171)) == 0)
		r = ce_raw_job(&b, 0, gb);
	tg_close(&a);
	tg_close(&b);
	ce_raw = 0;
	printf("RESULT: turnceraw: error %d; A dumped %#x, top %#x; at its next "
	    "job %#x, %#x; B dumped %#x, %#x\n", r, ga[0], ga[4], gs[0], gs[4],
	    gb[0], gb[4]);
	ok = r == 0 && ce_same(ga, mark) && ce_same(ga + 4, mark) &&
	    ce_same(gs, mark) && ce_same(gs + 4, mark);
	gate("turnceraw-ran", ok);
	check(ok && ce_same(gb, 0) && ce_same(gb + 4, 0), "turnceraw: the next "
	    "owner finds the engine's RAM at zero", NULL);
	gate("turnceraw-clear", ok && ce_same(gb, 0) && ce_same(gb + 4, 0));
	gate("turnceraw-left", ok && ce_same(gb, mark) && ce_same(gb + 4, mark));
}

/*
 * The constant engine from a client, an account a case, each with another
 * account after. "ram": A writes the engine's RAM and dumps it (turnce-ran);
 * its next job, a dump alone, still finds it (turnce-stays); B's dump, before
 * any write of its own, reads zeros (turnce-clear; the control, turns_test
 * 0x100, reads A's mark: turnce-left). The other cases leave the engines' two
 * counters unlike, or wait for good: the job may land or be killed, a GPU reset
 * it needs is charged to it, never to nobody. The next draw is always exact.
 */
static void
turn_ce(void)
{
	static const char *name[4] = { "ram", "wait", "count", "both" };
	uint32_t ga[8] = { 0 }, gs[8] = { 0 }, gb[8] = { 0 }, ib[8];
	const uint32_t mark = 0x4ce00001u;
	struct g_pm4 p = { ib, 0, 8 };
	int i, r, ja, js, jb, ok, ran = 0, stays = 0, clear = 0, left = 0;
	long r0, r1, c0, c1, m;
	struct g_seen ref, n;
	struct gx a, b;
	char tok[32];

	for (i = 0; i < 4; i++) {
		const uint32_t uid = UID_T + 130 + 2 * (uint32_t)i;

		ja = js = jb = -1;
		memset(&n, 0, sizeof(n));
		cl_none(&b.c);
		if ((r = tg_open(&a, uid)) == 0)
			r = tg_open(&b, uid + 1);
		if (r == 0 && (r = tg_ref(&b, 0x1e730000u, &ref)) == 0)
			r = tg_blank(&a);
		r0 = dev_sysctl("gpu_resets");
		c0 = dev_sysctl("reset_charges");
		p.n = 0;
		if (r == 0 && i == 0) {
			if ((r = ce_job(&a, mark, &ja)) == 0 &&
			    (r = gx_draw(&a, 'q', 0x1e730020u)) == 0 &&
			    bo_xfer(a.c.dev, a.c.dst, ga, sizeof(ga), 0, 0) != 0)
				r = errno;
			if (r == 0 && (r = ce_job(&a, 0, &js)) == 0 &&
			    (r = gx_draw(&a, 'q', 0x1e730040u)) == 0 &&
			    bo_xfer(a.c.dev, a.c.dst, gs, sizeof(gs), 0, 0) != 0)
				r = errno;
			if (r == 0)
				r = ce_job(&b, 0, &jb);
		}
		if (i == 1 || i == 3) {
			g_put(&p, G_PKT3(0x86u, 1));	/* WAIT_ON_CE_COUNTER */
			g_put(&p, 1);
		}
		if (i == 2 || i == 3) {
			g_put(&p, G_PKT3(0x85u, 1));	/* INCREMENT_DE_COUNTER */
			g_put(&p, 0);
		}
		if (r == 0 && i != 0) {
			while (p.n % 8 != 0)
				g_put(&p, 0xffff1000u);
			if ((r = gx_ib(&a, ib, p.n)) == 0) {
				ja = cl_wait(&a.c, 15000);
				usleep(300000);	/* a reset it owes is done */
			}
		}
		if (r == 0 && (r = tg_blank(&b)) == 0 &&
		    (r = gx_draw(&b, 'q', 0x1e730100u)) == 0)
			r = tg_seen(&b, 0x1e730100u, &n);
		if (r == 0 && i == 0 && bo_xfer(b.c.dev, b.c.dst, gb,
		    sizeof(gb), 0, 0) != 0)
			r = errno;
		r1 = dev_sysctl("gpu_resets");
		c1 = dev_sysctl("reset_charges");
		m = dev_sysctl("me_cntl");
		tg_close(&a);
		tg_close(&b);
		if (i == 0) {
			ran = r == 0 && ja == 0 && ce_same(ga, mark);
			stays = r == 0 && js == 0 && ce_same(gs, mark);
			clear = r == 0 && jb == 0 && ce_same(gb, 0) &&
			    ce_same(gb + 4, 0);
			left = r == 0 && jb == 0 && ce_same(gb, mark);
			printf("RESULT: turnce ram: A dumped %#x, top %#x; at its "
			    "next job %#x, %#x; B (job %d) dumped %#x, %#x\n",
			    ga[0], ga[4], gs[0], gs[4], jb, gb[0], gb[4]);
		}
		printf("RESULT: turnce %s: error %d, A's job %d; gpu_resets +%ld, "
		    "reset_charges +%ld; me_cntl %#lx; B's draw %s\n", name[i],
		    r, ja, r1 - r0, c1 - c0, m,
		    r == 0 && tg_exact(&n, &ref) ? "exact" : "WRONG");
		ok = r == 0 && (ja == 0 || ja == EIO) && r0 >= 0 && c0 >= 0 &&
		    r1 - r0 == c1 - c0 && (r1 == r0 ||
		    dev_sysctl("charge_uid") == (long)uid) &&
		    tg_exact(&n, &ref);
		check(ok, "turnce: only A pays, and the next draw is exact", "%s",
		    name[i]);
		snprintf(tok, sizeof(tok), "turnce-%s", name[i]);
		gate(tok, ok);
	}
	/* Did the packets in an ordinary IB reach the engine at all? */
	gate("turnce-reach", ran);
	check(!left, "turnce: B reads none of A's words", NULL);
	gate("turnce-stays", ran ? stays : -1);
	gate("turnce-clear", ran ? clear : -1);
	gate("turnce-left", ran ? left : -1);	/* the control's */
	ce_spin();
}

/*
 * One owner, two clients on the one ring (nobody else waits, so all four are on
 * it at once): A, B, A, B, and A's second never ends. The hang check kills it:
 * B's two read done, with their words there, and so does A's first.
 */
static const char *ab_name[3] = { "alone", "behind", "first" };
static void
turn_abab_one(int v)
{
	uint32_t ids[2 * 16];
	struct cl c[4];
	long r0 = dev_sysctl("gpu_resets"), r1, h[4] = { 0 };
	const int bad = v == 2 ? 0 : 2;		/* whose job never ends */
	const int n = v == 0 ? 3 : v == 1 ? 4 : 2;
	int d, i, k, r, j[4] = { -1, -1, -1, -1 }, ok;
	char tok[32];

	K = &kinds[2];
	nwg = 16;
	for (k = 0; k < 4; k++)
		cl_none(&c[k]);
	r = (d = mint_uid(UID_T + 180 + (uint32_t)v)) < 0 ? errno : 0;
	/* Each client has a VM and an IB of its own, all of one owner. */
	for (k = 0; k < n && r == 0; k++)
		if (cl_open(&c[k], d, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
		    cl_clear(&c[k]) != 0)
			r = errno;
	for (k = 0; k < n && r == 0; k++)
		r = k == bad ? cl_endless(&c[k]) :
		    cl_pass(&c[k], 1, 0x7a770001u + (uint32_t)k, 0);
	for (k = 0; k < n && r == 0; k++) {
		j[k] = cl_wait(&c[k], 10000);
		if (k != bad && bo_xfer(d, c[k].dst, ids, sizeof(ids), IDS_OFF,
		    0) == 0)
			for (i = 0; i < 32; i++)
				h[k] += ids[i] != 0;
	}
	r1 = dev_sysctl("gpu_resets");
	ok = r == 0 && r0 >= 0 && r1 == r0;
	for (k = 0; k < n; k++)
		ok = ok && (k == bad ? j[k] == EIO : j[k] == 0 && h[k] > 0);
	for (k = 0; k < 4; k++)
		cl_close(&c[k]);
	if (d >= 0)
		close(d);
	printf("RESULT: turnabab %s: setup %d; %d clients, number %d never ends; "
	    "jobs %d, %d, %d, %d; words %ld, %ld, %ld, %ld; gpu_resets +%ld\n",
	    ab_name[v], r, n, bad + 1, j[0], j[1], j[2], j[3], h[0], h[1], h[2],
	    h[3], r1 - r0);
	check(ok, "turnabab: a kill leaves the other clients' jobs on the ring "
	    "done", "%s", ab_name[v]);
	snprintf(tok, sizeof(tok), "turnabab-%s", ab_name[v]);
	gate(tok, ok);
}

/* The third of three with nothing behind it, with one behind it, the first. */
static void
turn_abab(void)
{
	int v;

	for (v = 0; v < 3; v++)
		turn_abab_one(v);
}

/* A failed syncobj keeps its error: a new one, from 0. 0 or an errno. */
static int
cl_fresh_so(struct cl *c)
{
	close(c->so);
	return (cl_new_so(c) != 0 ? errno : 0);
}

#define CS_BO	(16u << 20)
#define CS_OPS	16			/* 256 MiB a submission */

/* One submission of fills, or EAGAIN while the queue is full. */
static int
cs_fill(struct cl *c, uint64_t va)
{
	struct atrium_gpu_copy_op o[CS_OPS];
	struct atrium_gpu_queue_submit sb;
	struct atrium_gpu_syncobj_point pt;
	int i;

	memset(o, 0, sizeof(o));
	for (i = 0; i < CS_OPS; i++) {
		o[i].op = ATRIUM_GPU_COPY_OP_FILL;
		o[i].dst_va = va;
		o[i].size = CS_BO;
		o[i].value = 0x1d0d5c71u;
	}
	memset(&sb, 0, sizeof(sb));
	memset(&pt, 0, sizeof(pt));
	sb.struct_size = sizeof(sb);
	sb.blob_va = (uint64_t)(uintptr_t)o;
	sb.blob_size = sizeof(o);
	pt.syncobj_fd = c->so;
	pt.value = c->value + 1;
	sb.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	sb.out_dep_count = 1;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &sb) != 0)
		return (errno);
	c->value++;
	return (0);
}

/*
 * (kenv copy 1, turns 0, turns_test 8) Copies of two accounts are kept in
 * flight while an endless compute job of the first is closed and its queue
 * does not stop: one GPU reset, charged to that account. The other's copies
 * read ECANCELED and its queue runs on. The culprit's read EIO, or are done:
 * it is banned before the reset, and what it had sent may finish until then.
 * copyhang is the case where the culprit's are sure to be lost.
 */
static void
copy_spare(void)
{
	const uint32_t uid = UID_T + 210;
	long r0 = dev_sysctl("gpu_resets"), c0 = dev_sysctl("reset_charges");
	long s0 = dev_sysctl("spared_jobs"), r1, c1, s1;
	int bo[2] = { -1, -1 }, e[2] = { -1, -1 }, i, r, x, jn = -1, mb, st = 0;
	int sent[2] = { 0, 0 }, ok;
	uint64_t va[2] = { 0, 0 };
	struct timespec t0;
	struct cl c[2], n;
	pid_t child;

	for (i = 0, r = 0; i < 2; i++) {	/* 0: the culprit's, 1: B's */
		cl_none(&c[i]);
		if (r == 0 && ((c[i].dev = mint_uid(uid + (uint32_t)i)) < 0 ||
		    cl_open(&c[i], c[i].dev, ATRIUM_GPU_QUEUE_FAMILY_COPY) != 0 ||
		    (bo[i] = bo_alloc(c[i].dev, CS_BO)) < 0 ||
		    vm_bind(c[i].dev, c[i].vm, bo[i], 0, &va[i]) != 0))
			r = errno != 0 ? errno : EINVAL;
	}
	fflush(stdout);
	if (r == 0 && (child = fork()) == 0) {
		K = &kinds[2];
		nwg = 16;
		tc_family = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
		if (tc_open(&n, uid) != 0 || cl_endless(&n) != 0)
			_exit(1);
		usleep(300000);
		close(n.q);		/* its stop fails: the reset is owed */
		_exit(0);
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (r == 0 && dev_sysctl("gpu_resets") == r0 && ms_since(&t0) < 15000) {
		for (i = 0; i < 2; i++)
			while ((x = cs_fill(&c[i], va[i])) == 0)
				sent[i]++;
		usleep(1000);
	}
	if (r == 0)
		(void)waitpid(child, &st, 0);
	/*
	 * The reset is over. The culprit's last copy: it landed before the
	 * reset (0) or was lost to it (EIO). B's: a value never submitted, so
	 * the syncobj's error, if any job of it was lost.
	 */
	for (i = 0; i < 2 && r == 0; i++) {
		uint64_t v = c[i].value;

		if (i == 1)
			c[i].value += 1000000;
		e[i] = cl_wait(&c[i], 5000);
		c[i].value = v;
	}
	mb = mint_err(uid + 1);
	if (r == 0 && (jn = cl_fresh_so(&c[1])) == 0) {
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while ((jn = cs_fill(&c[1], va[1])) == EAGAIN &&
		    ms_since(&t0) < 5000)
			usleep(1000);
		if (jn == 0)
			jn = cl_wait(&c[1], 5000);
	}
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("reset_charges");
	s1 = dev_sysctl("spared_jobs");
	printf("RESULT: copyspare: setup %d, child %d; %d and %d submissions "
	    "sent; the culprit's copies %d, B's %d, B's next on that queue %d; "
	    "gpu_resets +%ld, reset_charges +%ld, spared_jobs +%ld, B's mint "
	    "%d\n", r, st, sent[0], sent[1], e[0], e[1], jn, r1 - r0, c1 - c0,
	    s1 - s0, mb);
	for (i = 0; i < 2; i++) {
		if (bo[i] >= 0)
			close(bo[i]);
		x = c[i].dev;
		cl_close(&c[i]);
		if (x >= 0)
			close(x);
	}
	ok = r == 0 && st == 0 && r1 == r0 + 1 && c1 == c0 + 1 && s1 > s0 &&
	    dev_sysctl("charge_uid") == (long)uid && (e[0] == EIO ||
	    e[0] == 0) && e[1] == ECANCELED && jn == 0 && mb == 0;
	check(ok, "copies lost to another account's reset read ECANCELED, never "
	    "the culprit's own", NULL);
	gate("copyspare", ok);
}

/* One fill of 4 KiB at va; `value` RDNA2_INJECT_SDMA_MARK hangs with inject 16. */
static int
cs_one(struct cl *c, uint64_t va, uint32_t value)
{
	struct atrium_gpu_copy_op o;
	struct atrium_gpu_queue_submit sb;
	struct atrium_gpu_syncobj_point pt;

	memset(&o, 0, sizeof(o));
	o.op = ATRIUM_GPU_COPY_OP_FILL;
	o.dst_va = va;
	o.size = 4096;
	o.value = value;
	memset(&sb, 0, sizeof(sb));
	memset(&pt, 0, sizeof(pt));
	sb.struct_size = sizeof(sb);
	sb.blob_va = (uint64_t)(uintptr_t)&o;
	sb.blob_size = sizeof(o);
	pt.syncobj_fd = c->so;
	pt.value = ++c->value;
	sb.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	sb.out_dep_count = 1;
	return (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &sb) != 0 ? errno : 0);
}

/*
 * (kenv copy 1, inject 16) A's copy hangs the engine; behind it wait a copy of
 * another client of A's uid and one of B's. The engine alone is reset, charged
 * to A: both of A's read EIO, B's ECANCELED, and B's queue runs on.
 */
static void
copy_hang(void)
{
	const uint32_t uid = UID_T + 220;
	long r0 = dev_sysctl("gpu_resets"), s0 = dev_sysctl("spared_jobs"), r1, s1;
	long c0 = dev_sysctl("copy_charges"), c1;
	int e[3] = { -1, -1, -1 }, i, r = 0, jn = -1, mb, ok;
	struct cl c[3];			/* A, A's other client, B */

	tc_family = ATRIUM_GPU_QUEUE_FAMILY_COPY;
	for (i = 0; i < 3; i++) {
		cl_none(&c[i]);
		if (r == 0)
			r = tc_open(&c[i], uid + (i == 2));
	}
	for (i = 0; i < 3 && r == 0; i++)
		r = cs_one(&c[i], c[i].dst_va, i == 0 ? 0x4a4e4721u : 0x55u);
	for (i = 0; i < 3 && r == 0; i++)
		e[i] = cl_wait(&c[i], 15000);
	mb = mint_err(uid + 1);
	if (r == 0 && (jn = cl_fresh_so(&c[2])) == 0 &&
	    (jn = cs_one(&c[2], c[2].dst_va, 0x56u)) == 0)
		jn = cl_wait(&c[2], 5000);
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("copy_charges");
	s1 = dev_sysctl("spared_jobs");
	for (i = 0; i < 3; i++)
		tc_close(&c[i]);
	printf("RESULT: copyhang: setup %d; A's hung copy %d, its other client's "
	    "%d, B's %d, B's next on that queue %d; gpu_resets +%ld, "
	    "copy_charges +%ld, spared_jobs +%ld, B's mint %d\n", r, e[0], e[1],
	    e[2], jn, r1 - r0, c1 - c0, s1 - s0, mb);
	ok = r == 0 && r0 >= 0 && r1 == r0 && c1 == c0 + 1 && s1 == s0 + 1 &&
	    e[0] == EIO && e[1] == EIO && e[2] == ECANCELED && jn == 0 && mb == 0;
	check(ok, "a copy lost to another account's engine reset reads "
	    "ECANCELED, every one of the culprit's account EIO", NULL);
	gate("copyhang", ok);
}

/* The next flush of a client's VMID fails as `how` says (sysctl flush_fail). */
static int
flush_fail(uint32_t how)
{
	return (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.flush_fail", NULL,
	    NULL, &how, sizeof(how)) != 0 ? errno : 0);
}

/* Up to `ms` until sysctl `leaf` reads `want`: 1 if it did. */
static int
sysctl_becomes(const char *leaf, long want, long ms)
{
	struct timespec t0;

	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (dev_sysctl(leaf) != want) {
		if (ms_since(&t0) > ms)
			return (0);
		usleep(1000);
	}
	return (1);
}

/* One fill on a copy queue, waited for. 0 or an errno. */
static int
copy_once(struct cl *c, uint32_t v)
{
	int r = cs_one(c, c->dst_va, v);

	return (r != 0 ? r : cl_wait(c, 5000));
}

/*
 * (kenv copy 1, turns 0; root) A copy queue's close, then a VM's, while the TLB
 * flush of each fails as `how` says. Its window, or its VMID and tables, are
 * kept until a GPU reset has completed, and given back then; new clients work.
 */
static void
flush_park(uint32_t how, const char *tok)
{
	static const char *const leaf[] = { "cq_parked", "vmids_dead" };
	const uint32_t uid = UID_T + 230;
	int i, r = 0, back[2] = { 0, 0 }, in[2] = { 0, 0 }, jc = -1, jq = -1, ok;
	long r0 = dev_sysctl("gpu_resets"), kept[2] = { -1, -1 }, r1;
	long g0 = dev_sysctl("gpu_resets_ok"), good[2] = { 0, 0 }, f0, p0;
	long kiq = 0, ping = 0;
	struct atrium_gpu_vm_create v;
	struct cl c;

	tc_family = ATRIUM_GPU_QUEUE_FAMILY_COPY;
	for (i = 0; i < 2 && r == 0; i++) {
		cl_none(&c);
		memset(&v, 0, sizeof(v));
		if (i == 0) {
			if ((r = tc_open(&c, uid)) == 0)
				r = copy_once(&c, 0x51u);
		} else if (ioctl(fd, ATRIUM_GPU_IOC_VM_CREATE, &v) != 0)
			r = errno;
		if (r == 0 && dev_sysctl(leaf[i]) != 0)
			r = EALREADY;
		if (r == 0 && (r = flush_fail(how)) == 0) {
			if (i == 0) {
				close(c.q);
				c.q = -1;
			} else
				close((int)v.out_fd);
			kept[i] = dev_sysctl(leaf[i]);
			in[i] = dev_sysctl("gpu_resets") == r0 + i;
			/* Its reset, and only then the thing kept. */
			back[i] = sysctl_becomes("gpu_resets", r0 + i + 1,
			    15000) && sysctl_becomes(leaf[i], 0, 5000);
			good[i] = dev_sysctl("gpu_resets_ok") - g0;
		}
		if (i == 0)
			tc_close(&c);
	}
	f0 = dev_sysctl("flush_kiq");
	if (r == 0) {
		if ((jc = tc_open(&c, uid + 1)) == 0) {
			jc = copy_once(&c, 0x52u);
			tc_close(&c);
		}
		jq = job_of(uid + 2, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE);
	}
	kiq = dev_sysctl("flush_kiq") - f0;
	/* With GFXOFF: the KIQ answers after the next wake too. */
	if (r == 0 && jq == 0 && dev_sysctl("gfxoff_allows") > 0) {
		p0 = dev_sysctl("pings");
		usleep(1500000);		/* idle: GFX is let go */
		jq = job_of(uid + 3, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE);
		ping = dev_sysctl("pings") - p0;
		if (jq == 0 && ping < 1)
			jq = ENOTCONN;
	}
	r1 = dev_sysctl("gpu_resets");
	printf("RESULT: %s: setup %d; window kept %ld (before the reset %d), given "
	    "back %d; VMIDs kept %#lx (before the reset %d), given back %d; then "
	    "a copy %d, a job %d; gpu_resets +%ld, good +%ld and +%ld, gpu_dead %ld; then "
	    "%ld flushes by the KIQ, %ld pings\n", tok, r,
	    kept[0], in[0], back[0], kept[1], in[1], back[1], jc, jq, r1 - r0,
	    good[0], good[1], dev_sysctl("gpu_dead"), kiq, ping);
	ok = r == 0 && good[0] == 1 && good[1] == 2 && (how == 1 || kiq > 0) &&
	    kept[0] == 1 && kept[1] > 0 &&
	    (kept[1] & (kept[1] - 1)) == 0 && in[0] && in[1] && back[0] &&
	    back[1] && jc == 0 && jq == 0 && r1 == r0 + 2 &&
	    dev_sysctl("gpu_dead") == 0;
	check(ok, "what a failed TLB flush leaves is kept until a GPU reset, "
	    "then given back", NULL);
	gate(tok, ok);
}

/*
 * (turns 0) excl's last step many times: an app with 16 passes in flight is
 * killed. How often does its queue not stop? A count, as stopmany.
 */
static void
kill_busy(void)
{
	const char *e = getenv("SI_STOPS");
	int n = e != NULL ? atoi(e) : 40, i, r = 0, st, pfd[2];
	long r0 = dev_sysctl("gpu_resets"), last = r0, now = r0;
	pid_t child;
	char go;

	for (i = 0; i < n && now - r0 < 3; i++) {
		if (pipe(pfd) != 0) {
			r = errno;
			break;
		}
		if ((child = fork()) == 0) {
			struct cl a;
			int d = mint_uid(UID_T + 2000 + (uint32_t)i);

			close(pfd[0]);
			if (d < 0 || cl_open(&a, d,
			    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
				_exit(2);
			for (int k = 0; k < 16; k++)
				(void)cl_pass(&a, 1, 0x1ecc0000u, 0);
			(void)write(pfd[1], "g", 1);
			for (;;)
				pause();
		}
		close(pfd[1]);
		r = child < 0 ? errno : read(pfd[0], &go, 1) == 1 ? 0 : ECHILD;
		close(pfd[0]);
		if (child > 0) {
			kill(child, SIGKILL);
			(void)waitpid(child, &st, 0);
		}
		if (r != 0)
			break;
		usleep(400000);		/* the stop, and a reset if it is owed */
		if ((now = dev_sysctl("gpu_resets")) != last) {
			printf("RESULT: killbusy: kill %d: the queue did not "
			    "stop, a GPU reset\n", i + 1);
			last = now;
			usleep(500000);
		}
	}
	printf("RESULT: killbusy: %d kills, %ld GPU resets, error %d\n", i,
	    now - r0, r);
	check(r == 0 && r0 >= 0 && (i == n || now - r0 >= 3), "killbusy ran",
	    NULL);
	gate("killbusy-ran", r == 0 && r0 >= 0 && (i == n || now - r0 >= 3));
}

/*
 * (kenv gfxoff 1) The first job after GFX was let off for a second, five ways
 * by turns: a client's on a queue it had already; on a new queue; a new
 * owner's, behind the cleaner's job; the driver's GDS read (sysctl gds_word);
 * and that read 20 ms after something else woke GFX. Counts, not a pass: next43
 * and next44 saw the GDS read not land. A driver without gds_word and me_cntl
 * (main's) runs the first three. SI_WAKES of each, 8 if not set.
 */
static void
wake_job(void)
{
	static const char *const how[] = { "a queue made before", "a new queue",
	    "a new owner", "GDS read", "GDS read 20 ms after the wake" };
	const char *e = getenv("SI_WAKES");
	int n = e != NULL ? atoi(e) : 8, i, k, d, r = 0, setup = 0;
	int kinds_n = dev_sysctl("me_cntl") >= 0 ? 5 : 3, bad[5] = { 0 };
	int ran[5] = { 0 };
	long a0, r0 = dev_sysctl("gpu_resets"), c0;
	uint32_t v;
	size_t len;
	struct cl c;

	K = &kinds[2];
	nwg = 1;
	for (i = 0; i < n * kinds_n && setup == 0; i++) {
		const int w = i % kinds_n;

		if (dev_sysctl("gpu_resets") - r0 >= 3)
			break;
		if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0) {
			setup = errno;
			cl_close(&c);
			break;
		}
		if (w != 0)
			cl_close(&c);
		a0 = dev_sysctl("gfxoff_allows");
		for (k = 0; dev_sysctl("gfxoff_allows") == a0 && k < 50; k++)
			usleep(100000);
		if (k == 50) {
			setup = ETIMEDOUT;
			if (w == 0)
				cl_close(&c);
			break;
		}
		usleep(1000000);
		ran[w]++;
		c0 = dev_sysctl("cleans");
		if (w < 3) {
			d = w == 2 ? mint_uid(UID_T + 2400 + (uint32_t)i) : fd;
			r = 0;
			if (d < 0 || (w != 0 && cl_open(&c, d,
			    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0))
				r = errno;
			if (r == 0)
				r = cl_pass(&c, 1, 0x1ecc0000u, 1);
			if (d >= 0)
				cl_close(&c);
			if (w == 2 && d >= 0)
				close(d);
			if (w == 2 && r == 0 && dev_sysctl("cleans") == c0)
				setup = EDOOFUS;	/* no handover ran */
		} else {
			if (w == 4) {
				(void)dev_sysctl("me_cntl");
				usleep(20000);
			}
			len = sizeof(v);
			r = sysctlbyname("dev.atrium_gpu_amd_rdna2.0.gds_word",
			    &v, &len, NULL, 0) != 0 ? errno : 0;
		}
		if (r != 0) {
			bad[w]++;
			printf("RESULT: wakejob: %s, try %d: %d\n", how[w],
			    ran[w], r);
		}
	}
	for (i = 0; i < kinds_n; i++)
		printf("RESULT: wakejob: first job after GFX was off, %s: %d of "
		    "%d failed\n", how[i], bad[i], ran[i]);
	printf("RESULT: wakejob: setup %d, gpu_resets +%ld\n", setup,
	    dev_sysctl("gpu_resets") - r0);
	check(setup == 0, "wakejob ran", NULL);
	gate("wakejob-ran", setup == 0);
}

/*
 * Graphics alone: SI_GFXJOB rounds (4) of a second's idle and one job on a queue
 * kept open; then on a new queue each time on the same VM, a second after the
 * last one closed; then on a new VM and queue. No compute work, no kill.
 */
static void
gfx_job(void)
{
	static const char *const how[] = { "a queue kept open",
	    "a new queue on its VM", "a new VM and queue" };
	struct atrium_gpu_queue_create qc;
	const char *e = getenv("SI_GFXJOB");
	int n = e != NULL ? atoi(e) : 4, i, w, r, bad[3] = { 0, 0, 0 };
	long r0 = dev_sysctl("gpu_resets");
	struct cl c;

	K = &kinds[2];
	nwg = 1;
	for (w = 0; w < 3; w++) {
		r = 0;
		if (w == 0 && cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
			r = errno;
		for (i = 0; i < n; i++) {
			if (w != 1)
				usleep(1000000);
			if (w == 1 && c.vm >= 0) {
				close(c.q);
				c.q = -1;
				usleep(1000000);
				memset(&qc, 0, sizeof(qc));
				qc.struct_size = sizeof(qc);
				qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_GFX;
				if (ioctl(c.vm, ATRIUM_GPU_IOC_QUEUE_CREATE,
				    &qc) != 0)
					r = errno;
				else
					c.q = qc.out_queue_fd;
			}
			if (w == 2)
				r = cl_open(&c, fd,
				    ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ?
				    errno : 0;
			if (r == 0)
				r = cl_pass(&c, 1, 0x1ecc0000u, 1);
			if (w == 2)
				cl_close(&c);
			if (r != 0) {
				bad[w]++;
				break;
			}
		}
		if (w == 1)
			cl_close(&c);
		printf("RESULT: gfxjob: %s: %d of %d ran, then %s\n", how[w], i,
		    n, r == 0 ? "done" : strerror(r));
	}
	printf("RESULT: gfxjob: gpu_resets +%ld\n",
	    dev_sysctl("gpu_resets") - r0);
	check(bad[0] + bad[1] + bad[2] == 0, "gfxjob: graphics alone, after idle", NULL);
	gate("gfxjob", bad[0] + bad[1] + bad[2] == 0);
}

static double
us_since(const struct timespec *t0)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return ((t.tv_sec - t0->tv_sec) * 1e6 +
	    (t.tv_nsec - t0->tv_nsec) / 1e3);
}

static int
set_sysctl(const char *leaf, int v)
{
	char name[96];

	snprintf(name, sizeof(name), "dev.atrium_gpu_amd_rdna2.0.%s", leaf);
	return (sysctlbyname(name, NULL, NULL, &v, sizeof(v)) != 0 ? errno : 0);
}

static int
first_queue(struct cl *c, uint32_t fam)
{
	struct atrium_gpu_queue_create qc;

	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = fam;
	if (ioctl(c->vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		return (errno);
	c->q = qc.out_queue_fd;
	return (0);
}

/*
 * gfxpace: one kept graphics queue, a small job each SI_PACE_US (16000) for
 * SI_PACE_S (6) seconds, asleep between: the driver logs the power once a second.
 */
static void
gfx_pace(void)
{
	int us = env_int("SI_PACE_US", 16000), s = env_int("SI_PACE_S", 6);
	int sec = 0, jobs = 0, e = 0;
	struct timespec t0;
	struct cl c;

	K = &kinds[2];
	nwg = 1;
	cl_none(&c);
	if ((e = cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX)) == 0)
		usleep(10000);
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (e == 0 && us_since(&t0) < s * 1e6) {
		if ((e = cl_pass(&c, 1, 0x6b200000u, 1)) != 0)
			break;
		jobs++;
		if (us_since(&t0) >= (sec + 1) * 1e6) {
			sec++;
			(void)set_sysctl("power_sample", 1);
		}
		usleep(us);
	}
	cl_close(&c);
	printf("RESULT: gfxpace: %d jobs, one each %d us, %d samples (%d)\n",
	    jobs, us, sec, e);
	check(e == 0 && sec > 0, "gfxpace: every job ran", NULL);
	gate("gfxpace", e == 0 && sec > 0);
}

/*
 * gpuload: the vector units busy for SI_LOAD_S (60) seconds, two jobs in flight
 * and the CPU asleep: what a power reading must see.
 */
static void
gpu_load(void)
{
	static const struct kind loadk = { "load", left_load, left_load,
	    sizeof(left_load), sizeof(left_load), LOAD_OFF, LOAD_OFF,
	    RSRC1(2, 0), RSRC2(0), 0, 0, 0, INIT_W32 };
	int s = env_int("SI_LOAD_S", 60), i, e = 0, jobs = 0;
	struct timespec t0;
	struct cl c[2];

	K = &loadk;
	nwg = 16;
	cl_none(&c[0]);
	cl_none(&c[1]);
	for (i = 0; i < 2 && e == 0; i++)
		if (cl_open(&c[i], fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
		    bo_xfer(c[i].dev, c[i].code, __DECONST(void *, left_load),
		    sizeof(left_load), LOAD_OFF, 1) != 0)
			e = errno != 0 ? errno : EINVAL;
	for (i = 0; i < 2 && e == 0; i++)
		e = cl_pass(&c[i], 1, 0, 0);
	clock_gettime(CLOCK_MONOTONIC, &t0);
	for (i = 0; e == 0 && us_since(&t0) < s * 1e6; i ^= 1) {
		if ((e = cl_wait(&c[i], 5000)) == 0) {
			jobs++;
			e = cl_pass(&c[i], 1, 0, 0);
		}
	}
	for (i = 0; i < 2 && e == 0; i++)
		e = cl_wait(&c[i], 5000);
	printf("RESULT: gpuload: %d jobs in %.1f s, %.1f ms each (%d)\n", jobs,
	    us_since(&t0) / 1e6, jobs > 0 ? us_since(&t0) / 1e3 / jobs : 0, e);
	cl_close(&c[0]);
	cl_close(&c[1]);
	check(e == 0 && jobs > 0, "gpuload: every job ran", NULL);
	gate("gpuload", e == 0 && jobs > 0);
}

/*
 * wakenew: (kenv gfxoff 1) graphics queues made while GFX is off, so that making
 * one is what wakes GFX, its first job at once, 100 and 150 us after: SI_WN (30)
 * of each. Then queues made, used once and closed back to back: SI_WN_TIGHT
 * (200) at once, 30 each at 100 and 150 us. The IB is written before, so a round
 * is a queue made and a submit. Says how long after the queue was made its submit
 * began and returned: the driver may clean before it rings the doorbell, so the
 * job came between the two. Ends at a loss.
 */
static void
wake_new(void)
{
	static const int gap[] = { 0, 100, 150 };
	int n = env_int("SI_WN", 30), m = env_int("SI_WN_TIGHT", 200);
	int i, k, p, w, g, want, ran, e = 0, setup = 0, lost = 0, all = 1;
	double t, b[2], r[2];
	struct timespec t0;
	struct cl c;
	long a = -1;

	K = &kinds[2];
	nwg = 1;
	cl_none(&c);
	if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
		setup = 1;
	cl_step = 1;
	if (setup == 0 && cl_pass(&c, 1, 0x6b300000u, 0) != 0)
		setup = 1;
	cl_step = 2;
	if (c.q >= 0) {
		close(c.q);
		c.q = -1;
	}
	for (p = 0; p < 6 && setup == 0 && lost == 0; p++) {
		w = p < 3;
		g = gap[p % 3];
		want = p == 3 ? m : n;
		b[0] = r[0] = 1e9;
		b[1] = r[1] = 0;
		for (ran = i = 0; i < want && lost == 0; i++) {
			/* GFX off: an allow since the last round, and a while. */
			for (k = 0; w && k < 500 &&
			    dev_sysctl("gfxoff_allows") <= a; k++)
				usleep(10000);
			if (k == 500) {
				setup = 2;
				break;
			}
			if (w)
				usleep(100000);
			a = dev_sysctl("gfxoff_allows");
			if ((e = first_queue(&c,
			    ATRIUM_GPU_QUEUE_FAMILY_GFX)) != 0) {
				setup = 3;
				break;
			}
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while (us_since(&t0) < g)
				;
			t = us_since(&t0);
			b[0] = t < b[0] ? t : b[0];
			b[1] = t > b[1] ? t : b[1];
			e = cl_pass(&c, 1, 0, 0);
			t = us_since(&t0);
			r[0] = t < r[0] ? t : r[0];
			r[1] = t > r[1] ? t : r[1];
			if (e != 0 || (e = cl_wait(&c, 5000)) != 0)
				lost++;
			ran++;
			close(c.q);
			c.q = -1;
		}
		all = all && ran == want;
		printf("RESULT: wakenew: %s, %d us: %d of %d lost (%d), setup "
		    "%d; submit began %.0f to %.0f us and returned %.0f to "
		    "%.0f us after the queue was made\n", w ? "made by the wake" :
		    "back to back", g, lost, ran, e, setup, b[0], b[1], r[0],
		    r[1]);
	}
	cl_step = 0;
	cl_close(&c);
	check(setup == 0 && lost == 0, "wakenew: no first job lost", NULL);
	gate("wakenew-ran", setup == 0);
	gate("wakenew", setup == 0 && lost == 0 && all && p == 6);
}

/* A new client, its IB written, no queue. */
static int
gap_client(struct cl *c)
{
	cl_step = 0;
	cl_close(c);
	if (cl_open(c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
		return (-1);
	cl_step = 1;
	if (cl_pass(c, 1, 0x6b500000u, 0) != 0)
		return (-1);
	cl_step = 2;
	close(c->q);
	c->q = -1;
	return (0);
}

/*
 * wakeat: (kenv gfxoff 1) a graphics queue made, and its first job sent, at a
 * set time after an allow: `now` is as the allow begins (the call that makes the
 * queue waits for it), then 0 us to 200 ms after. SI_WA (20) of each, one of each in
 * turn; a time that lost SI_WA_LOST (2) is not tried again. Every job is on a new
 * queue. By the driver: off, from the allow to the wake; smu and
 * ping, the middle time the wake's DisallowGfxOff (with any retry) and KIQ ping
 * took; a sample counts only when ours was the one wake since. Run it alone.
 */
#define WA_MAX	100
static int
long_cmp(const void *a, const void *b)
{
	const long x = *(const long *)a, y = *(const long *)b;

	return (x < y ? -1 : x > y);
}

static void
wake_at(void)
{
	static const int at[] = { -1, 0, 50, 100, 200, 300, 500, 1000, 2000,
	    5000, 10000, 100000, 200000 };
	static long dis[nitems(at)][WA_MAX], ping[nitems(at)][WA_MAX];
	int n = env_int("SI_WA", 20), most = env_int("SI_WA_LOST", 2);
	int done[nitems(at)] = { 0 }, lost[nitems(at)] = { 0 };
	int m[nitems(at)] = { 0 }, first = 0, other = 0;
	long lo[nitems(at)], hi[nitems(at)], off, a, w;
	int i, r, e, setup = 0, all = 0, tried = 0;
	const char *leaf;
	struct timespec t0;
	struct cl c;

	if (n > WA_MAX)
		n = WA_MAX;
	K = &kinds[2];
	nwg = 1;
	cl_none(&c);
	if (cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0)
		setup = 1;
	cl_step = 1;
	if (setup == 0 && cl_pass(&c, 1, 0x6b500000u, 0) != 0)
		setup = 1;
	cl_step = 2;
	if (c.q >= 0) {
		close(c.q);
		c.q = -1;
	}
	for (r = 0; r < n && setup == 0; r++) {
		for (i = 0; i < (int)nitems(at) && setup == 0; i++) {
			if (lost[i] >= most)
				continue;
			leaf = at[i] < 0 ? "allow_pings" : "gfxoff_allows";
			a = dev_sysctl(leaf);
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while (dev_sysctl(leaf) == a && us_since(&t0) < 5e6)
				;
			if (us_since(&t0) >= 5e6) {
				setup = 2;
				break;
			}
			clock_gettime(CLOCK_MONOTONIC, &t0);
			while (us_since(&t0) < at[i])
				;
			w = dev_sysctl("gfxoff_wakes");
			if (first_queue(&c, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0) {
				setup = 3;
				break;
			}
			off = dev_sysctl("off_last_us");
			dis[i][m[i]] = dev_sysctl("dis_last_us");
			ping[i][m[i]] = dev_sysctl("ping_last_us");
			w = dev_sysctl("gfxoff_wakes") - w;
			if (w == 0)
				setup = 4;	/* it woke nothing */
			/* The three are the last wake's: ours only if it is the one. */
			if (w == 1) {
				if (m[i]++ == 0)
					lo[i] = hi[i] = off;
				lo[i] = off < lo[i] ? off : lo[i];
				hi[i] = off > hi[i] ? off : hi[i];
				first += off < 1000;
			}
			if ((e = cl_pass(&c, 1, 0, 0)) == 0)
				e = cl_wait(&c, 5000);
			if (e != 0) {
				lost[i]++;
				printf("wakeat: lost (%d): at %d us, off %ld "
				    "us\n", e, at[i], off);
			}
			done[i]++;
			close(c.q);
			c.q = -1;
			/* Its sync object keeps the error: each loss once. */
			if (e != 0 && gap_client(&c) != 0)
				setup = 6;
		}
	}
	for (i = 0; i < (int)nitems(at); i++) {
		tried += done[i];
		all += lost[i];
		other += done[i] - m[i];
		if (m[i] == 0) {
			if (done[i] != 0)
				printf("RESULT: wakeat: %d us: %d of %d lost, "
				    "no wake of ours alone\n", at[i], lost[i],
				    done[i]);
			continue;
		}
		qsort(dis[i], (size_t)m[i], sizeof(long), long_cmp);
		qsort(ping[i], (size_t)m[i], sizeof(long), long_cmp);
		printf("RESULT: wakeat: %d us: %d of %d lost, off %ld to %ld "
		    "us; smu %ld (%ld to %ld), ping %ld (%ld to %ld) us\n",
		    at[i], lost[i], done[i], lo[i], hi[i],
		    dis[i][m[i] / 2], dis[i][0], dis[i][m[i] - 1],
		    ping[i][m[i] / 2], ping[i][0], ping[i][m[i] - 1]);
	}
	printf("RESULT: wakeat: %d of %d lost, setup %d; %d woke in the first "
	    "ms, %d not timed (another wake came too)\n", all, tried, setup,
	    first, other);
	cl_step = 0;
	cl_close(&c);
	check(setup == 0 && all == 0, "wakeat: no first job lost", NULL);
	gate("wakeat-ran", setup == 0 && tried > 0);
	gate("wakeat", setup == 0 && all == 0 && tried == n * (int)nitems(at));
}

/*
 * wakesoak: (kenv gfxoff 1) SI_WA (1000) wakes, each by the call that makes a new
 * graphics queue, whose first job is sent at once. Each comes one to three times
 * ws_at[] after the allow, SI_SOAK_US (1000000) the longest of them, the ones near
 * 100 ms the most often. A lost job costs a GPU reset and that client, so the next one
 * is a new client: each loss is counted once, and SI_WA_LOST (3) end it. By that
 * time: the wakes and the losses. Run it alone: a wake that is not ours is left out,
 * and more than 5 % of those is a failure.
 */
#define WS_N	8192	/* wakes whose times are kept */
#define WS_SLOW	10	/* and the slowest pings, each with what came before */
static void
wake_soak(void)
{
	static const int ws_at[] = { 100, 300, 1000, 3000, 10000, 30000, 30000,
	    100000, 100000, 100000, 300000, 1000000 };
	static long dis[WS_N], ping[WS_N];
	struct { long ping, off, smu, idle, last; int wake; } slow[WS_SLOW + 1];
	struct timespec tq;
	long idle, last = -1;
	int ns = 0;
	int n = env_int("SI_WA", 1000), most = env_int("SI_WA_LOST", 3);
	int top = env_int("SI_SOAK_US", 1000000), nt = 0;
	int hn[nitems(ws_at)] = { 0 }, hl[nitems(ws_at)] = { 0 };
	int r, e, i, k, setup = 0, done = 0, lost = 0, other = 0, nd = 0;
	long a, w, off, ds, pg, us;
	struct timespec t0;
	struct cl c;

	while (nt < (int)nitems(ws_at) && ws_at[nt] <= top)
		nt++;
	K = &kinds[2];
	nwg = 1;
	srandom((unsigned int)env_int("SI_SEED", 1));
	cl_none(&c);
	if (nt == 0 || gap_client(&c) != 0)
		setup = 1;
	clock_gettime(CLOCK_MONOTONIC, &tq);
	for (r = 0; r < n && setup == 0 && lost < most; r++) {
		a = dev_sysctl("gfxoff_allows");
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while (dev_sysctl("gfxoff_allows") == a && us_since(&t0) < 5e6)
			usleep(200);
		if (us_since(&t0) >= 5e6) {
			setup = 2;
			break;
		}
		clock_gettime(CLOCK_MONOTONIC, &t0);
		i = (int)(random() % nt);
		us = ws_at[i] + random() % (2 * ws_at[i]);
		for (k = 0; ws_at[k] != ws_at[i]; k++)
			;
		if (us > 20000)
			usleep((useconds_t)us - 10000);
		while (us_since(&t0) < (double)us)
			;
		w = dev_sysctl("gfxoff_wakes");
		idle = (long)us_since(&tq);
		if (first_queue(&c, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0) {
			setup = 3;
			break;
		}
		off = dev_sysctl("off_last_us");
		ds = dev_sysctl("dis_last_us");
		pg = dev_sysctl("ping_last_us");
		w = dev_sysctl("gfxoff_wakes") - w;
		if ((e = cl_pass(&c, 1, 0, 0)) == 0)
			e = cl_wait(&c, 5000);
		if (w == 1) {
			done++;
			hn[k]++;
			hl[k] += e != 0;
			if (nd < WS_N) {
				dis[nd] = ds;
				ping[nd++] = pg;
			}
			/* Kept in order, slowest first; the last place is spare. */
			for (i = ns; i > 0 && slow[i - 1].ping < pg; i--)
				slow[i] = slow[i - 1];
			slow[i].ping = pg;
			slow[i].off = off;
			slow[i].smu = ds;
			slow[i].idle = idle;
			slow[i].last = last;
			slow[i].wake = r;
			ns += ns < WS_SLOW;
		} else
			other++;
		clock_gettime(CLOCK_MONOTONIC, &tq);
		close(c.q);
		c.q = -1;
		last = (long)us_since(&tq);	/* this queue's close took */
		clock_gettime(CLOCK_MONOTONIC, &tq);
		if (e != 0) {
			lost++;
			printf("wakesoak: lost (%d): wake %d, %ld us after the "
			    "allow, SMU %ld us, ping %ld us, wakes %ld\n", e, r,
			    off, ds, pg, w);
			if (gap_client(&c) != 0)
				setup = 6;
		}
	}
	for (k = 0; k < nt; k++)
		if (hn[k] != 0)
			printf("RESULT: wakesoak: from %d us after the allow: %d of "
			    "%d lost\n", ws_at[k], hl[k], hn[k]);
	qsort(dis, (size_t)nd, sizeof(long), long_cmp);
	qsort(ping, (size_t)nd, sizeof(long), long_cmp);
	if (nd > 0)
		printf("RESULT: wakesoak: SMU's OK after %ld us (%ld to %ld), "
		    "ping %ld us (%ld to %ld)\n", dis[nd / 2], dis[0],
		    dis[nd - 1], ping[nd / 2], ping[0], ping[nd - 1]);
	for (i = 0; i < ns; i++)
		printf("wakesoak: slow ping %d: %ld us at wake %d, %ld us after "
		    "the allow, SMU %ld us; the queue before it was closed %ld us "
		    "earlier, in %ld us\n", i + 1, slow[i].ping, slow[i].wake,
		    slow[i].off, slow[i].smu, slow[i].idle, slow[i].last);
	printf("RESULT: wakesoak: %d lost, %d wakes of ours, %d left out, setup "
	    "%d\n", lost, done, other, setup);
	cl_step = 0;
	cl_close(&c);
	gate("wakesoak-ran", setup == 0 && done > 0 && other * 20 < done);
	gate("wakesoak", setup == 0 && lost == 0 && done + other == n);
}

/*
 * (kenv gfxoff 1, GFX off when this starts) One client job on a new queue, the
 * first compute job since the attach. Prints 0, or 60 if it never landed.
 */
static void
wake_first(void)
{
	struct cl c;
	const char *u = getenv("SI_MINT");	/* an account of its own */
	int d, r;

	K = &kinds[2];
	nwg = 1;
	d = u != NULL ? mint_uid(UID_T + 2300 + (uint32_t)atoi(u)) : fd;
	r = d < 0 || cl_open(&c, d, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ?
	    1000 + errno : cl_pass(&c, 1, 0x1ecc0000u, 1);
	if (d >= 0)
		cl_close(&c);
	if (u != NULL && d >= 0)
		close(d);
	printf("wakefirst: error %d\n", r);
	printf("RESULT: wakefirst: %d\n", r == EIO ? ETIMEDOUT : r);
	check(r == 0 || r == EIO || r == ETIMEDOUT, "wakefirst ran", NULL);
}

/*
 * (turns 0, turns_test 0x1000: GDS is never zeroed) An owner, then another.
 * SI_GDS_WANT=blocked (inject 0x2000: a client may have a range): the second
 * gets no queue in 3 s. Not set (ranges closed): it gets one and runs.
 */
static void
gds_block(void)
{
	const char *e = getenv("SI_GDS_WANT");
	int want = e != NULL && strcmp(e, "blocked") == 0, first, r, last = 0;
	int got = 0, d, ok;
	long z0 = dev_sysctl("gds_zero_failed");
	struct timespec t0;
	struct cl c;

	K = &kinds[2];
	nwg = 1;
	first = cl_open(&c, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ? errno :
	    cl_pass(&c, 1, 0x1ecc0000u, 1);
	cl_close(&c);
	if ((d = mint_uid(UID_T + 230)) < 0)
		last = errno;
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while (d >= 0 && !got && ms_since(&t0) < 3000) {
		r = cl_open(&c, d, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ?
		    errno : 0;
		if (r == 0) {
			got = 1;
			r = cl_pass(&c, 1, 0x1ecc0000u, 1);
		}
		last = r;
		cl_close(&c);
		usleep(50000);
	}
	if (d >= 0)
		close(d);
	printf("RESULT: gdsblock: want %s; first owner %d; second %s, last "
	    "error %d; gds_zero_failed %ld -> %ld\n", want ? "blocked" : "made",
	    first, got ? "made" : "not made", last, z0,
	    dev_sysctl("gds_zero_failed"));
	ok = d >= 0 && z0 >= 1 && dev_sysctl("gds_zero_failed") > z0 &&
	    (want ? !got && last != 0 : got && last == 0);
	check(ok, "GDS that could not be zeroed holds up the next owner only "
	    "where a client may read it", NULL);
	gate("gdsblock", ok);
}

/*
 * (turns 0) How often does a compute queue not stop under an endless job?
 * SI_STOPS closes, each by an account of its own. A count, not a pass: each
 * failure shows as a GPU reset. Ends early at three.
 */
static void
stop_many(void)
{
	const char *e = getenv("SI_STOPS");
	int n = e != NULL ? atoi(e) : 100, i, r = 0;
	long r0 = dev_sysctl("gpu_resets"), last = r0, now = r0;
	struct cl a;

	K = &kinds[2];
	nwg = 16;
	tc_family = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	for (i = 0; i < n && now - r0 < 3; i++) {
		if ((r = tc_open(&a, UID_T + 1000 + (uint32_t)i)) != 0)
			break;
		if ((r = cl_endless(&a)) == 0)
			usleep(5000);
		tc_close(&a);
		if (r != 0)
			break;
		if ((now = dev_sysctl("gpu_resets")) != last) {
			printf("RESULT: stopmany: stop %d did not take: a GPU "
			    "reset\n", i + 1);
			last = now;
		}
	}
	usleep(1500000);		/* the last stop's reset, if any */
	now = dev_sysctl("gpu_resets");
	printf("RESULT: stopmany: %d stops, %ld GPU resets, error %d\n", i,
	    now - r0, r);
	check(r == 0 && r0 >= 0 && (i == n || now - r0 >= 3), "stopmany ran",
	    NULL);
	gate("stopmany-ran", r == 0 && r0 >= 0 && (i == n || now - r0 >= 3));
}

/*
 * Work lost to a reset its account did not owe: ECANCELED, counted, nobody of
 * that account charged or banned, and the same queue takes new work.
 * turninno (inject 8, turns_test 1): B's job is written behind A's endless one,
 * whose kill does not help; A reads EIO and is charged. turnasked: root asks
 * for a reset under one endless job; no one is charged.
 */
static void
turn_inno(int asked)
{
	const uint32_t uid = UID_T + 200 + 2 * (uint32_t)asked;
	long r0 = dev_sysctl("gpu_resets"), c0 = dev_sysctl("reset_charges");
	long s0 = dev_sysctl("spared_jobs"), r1, c1, s1;
	int r, ja = -1, jb = -1, jn = -1, ma, mb, one = 1, ok;
	struct cl a, b;

	K = &kinds[2];
	nwg = 16;
	cl_none(&a);
	r = tc_open(&b, uid + 1);
	if (asked) {
		if (r == 0 && (r = cl_endless(&b)) == 0) {
			usleep(20000);
			if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.recover",
			    NULL, NULL, &one, sizeof(one)) != 0)
				r = errno;
		}
	} else {
		if (r == 0)
			r = tc_open(&a, uid);
		if (r == 0 && (r = cl_endless(&a)) == 0) {
			usleep(20000);
			r = cl_pass(&b, 1, 0x7a990001u, 0);
		}
	}
	if (r == 0) {
		jb = cl_wait(&b, 15000);
		if (!asked)
			ja = cl_wait(&a, 5000);
		if ((jn = cl_fresh_so(&b)) == 0)
			jn = cl_pass(&b, 1, 0x7a990002u, 1);
	}
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("reset_charges");
	s1 = dev_sysctl("spared_jobs");
	ma = mint_err(uid);
	mb = mint_err(uid + 1);
	tc_close(&a);
	tc_close(&b);
	printf("RESULT: %s: setup %d; A's job %d, B's %d, B's next on that queue "
	    "%d; gpu_resets +%ld, reset_charges +%ld, spared_jobs +%ld; A's mint "
	    "%d, B's %d\n", asked ? "turnasked" : "turninno", r, ja, jb, jn,
	    r1 - r0, c1 - c0, s1 - s0, ma, mb);
	ok = r == 0 && r0 >= 0 && s0 >= 0 && jb == ECANCELED && jn == 0 &&
	    r1 == r0 + 1 && s1 == s0 + 1 && mb == 0 && (asked ? c1 == c0 :
	    ja == EIO && c1 == c0 + 1 && ma == EBUSY &&
	    dev_sysctl("charge_uid") == (long)uid);
	check(ok, "a job lost to a reset its account did not owe reads ECANCELED "
	    "and costs its account nothing else", NULL);
	gate(asked ? "turnasked" : "turninno", ok);
}

/*
 * (inject 8) turnabab's ring, stuck: the kill leaves the waves. The job behind
 * the endless one never ran, so it reads EIO after the GPU reset, never done.
 */
static void
turn_lost(void)
{
	long r0 = dev_sysctl("gpu_resets"), s0 = dev_sysctl("spared_jobs"), r1;
	int d, r, ja = -1, jb = -1, ok;
	struct timespec t0;
	struct cl a, b;

	K = &kinds[2];
	nwg = 1;
	cl_none(&a);
	cl_none(&b);
	r = (d = mint_uid(UID_T + 142)) < 0 ? errno : 0;
	if (r == 0 && (cl_open(&a, d, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0 ||
	    cl_open(&b, d, ATRIUM_GPU_QUEUE_FAMILY_GFX) != 0))
		r = errno;
	if (r == 0 && (r = cl_endless(&a)) == 0) {
		usleep(500000);		/* A's hang check comes first */
		r = cl_pass(&b, 1, 0, 0);
	}
	if (r == 0) {
		ja = cl_wait(&a, 30000);
		jb = cl_wait(&b, 30000);
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	while ((r1 = dev_sysctl("gpu_resets")) == r0 && ms_since(&t0) < 20000)
		usleep(100000);
	cl_close(&a);
	cl_close(&b);
	if (d >= 0)
		close(d);
	printf("RESULT: turnlost: setup %d, the endless job %d, the one behind "
	    "it %d, gpu_resets +%ld\n", r, ja, jb, r1 - r0);
	ok = r == 0 && ja == EIO && jb == EIO && r1 == r0 + 1 &&
	    s0 >= 0 && dev_sysctl("spared_jobs") == s0;	/* one account */
	check(ok, "turnlost: a job the stuck ring dropped reads EIO", NULL);
	gate("turnlost", ok);
}

/*
 * A hangs on the graphics ring while B, another account, frees memory over and
 * over (each free flushes GL2 and the TLB), three accounts in turn: no flush
 * times out, so no GPU reset, charged or not.
 */
static void
turn_free(void)
{
	long r0 = dev_sysctl("gpu_resets"), r1, frees = 0;
	struct timespec t0;
	struct cl a, b;
	uint64_t va;
	int i, r = 0, bo, ja = 0, ok;

	K = &kinds[2];
	nwg = 1;
	for (i = 0; i < 3 && r == 0; i++) {
		cl_none(&b);
		if ((r = tc_open(&a, UID_T + 144 + (uint32_t)i)) == 0 &&
		    (r = tc_open(&b, UID_T + 147)) == 0)
			r = cl_endless(&a);
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while (r == 0 && ms_since(&t0) < 3000) {
			if ((bo = bo_alloc(b.dev, 65536)) < 0 ||
			    vm_bind(b.dev, b.vm, bo, 0, &va) != 0)
				r = errno;
			if (bo >= 0)
				close(bo);
			frees++;
		}
		if (r == 0)
			ja = cl_wait(&a, 10000);
		if (ja != EIO && r == 0)
			r = EIO;
		tc_close(&a);
		tc_close(&b);
	}
	r1 = dev_sysctl("gpu_resets");
	printf("RESULT: turnfree: error %d, %ld buffers freed beside three "
	    "hangs, gpu_resets +%ld\n", r, frees, r1 - r0);
	ok = r == 0 && frees > 100 && r0 >= 0 && r1 == r0;
	check(ok, "turnfree: freeing memory beside a hang resets nothing", NULL);
	gate("turnfree", ok);
}

/* Submit `n` dwords as `c`'s IB and wait; 0 or an errno. */
static int
cl_ib(struct cl *c, uint32_t *w, u_int n)
{
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;

	while (n % 8 != 0)
		w[n++] = 0xffff1000u;
	if (bo_xfer(c->dev, c->ib, w, n * 4, 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = c->ib_va;
	s.blob_size = n * 4;
	pt.syncobj_fd = c->so;
	pt.value = ++c->value;
	s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (cl_wait(c, 10000));
}

/* A register (byte address) into `va`; `perf`: a performance counter. */
static void
g_get(struct g_pm4 *p, uint32_t reg, int perf, uint64_t va)
{
	g_put(p, G_PKT3(0x40u, 5));		/* COPY_DATA */
	g_put(p, (perf ? 4u : 0u) | 5u << 8 | 1u << 20);
	g_put(p, reg >> 2);
	g_put(p, 0);
	g_put(p, (uint32_t)va);
	g_put(p, (uint32_t)(va >> 32));
}

static void
g_mem(struct g_pm4 *p, uint64_t va, uint32_t v)
{
	g_put(p, G_PKT3(0x37u, 4));		/* WRITE_DATA */
	g_put(p, 5u << 8 | 1u << 20);
	g_put(p, (uint32_t)va);
	g_put(p, (uint32_t)(va >> 32));
	g_put(p, v);
}

#define R_GDS_RD_ADDR		0x31000u
#define R_GDS_RD_DATA		0x31004u
#define R_GDS_WR_ADDR		0x31014u
#define R_GDS_WR_DATA		0x31018u
#define R_GRBM_PERF0_LO		0x34100u
#define R_GRBM_PERF0_SELECT	0x36100u
#define R_CP_PERFMON_CNTL	0x36020u

/* An IB on `c` that ends at dst: words 0..3, G_NEVER where nothing came. */
static int
g_words(struct cl *c, struct g_pm4 *p, uint32_t got[4])
{
	uint32_t w[4] = { G_NEVER, G_NEVER, G_NEVER, G_NEVER };
	int r;

	memcpy(got, w, sizeof(w));
	if (bo_xfer(c->dev, c->dst, w, sizeof(w), 0, 1) != 0)
		return (errno);
	r = cl_ib(c, p->w, p->n);
	if (bo_xfer(c->dev, c->dst, got, sizeof(w), 0, 0) != 0)
		return (errno);
	return (r);
}

static u_int
gds_word(const uint32_t *set)
{
	uint32_t v = G_NEVER;
	size_t n = sizeof(v);

	if (sysctlbyname("dev.atrium_gpu_amd_rdna2.0.gds_word", &v, &n, set,
	    set != NULL ? sizeof(*set) : 0) != 0)
		return (G_NEVER);
	return (v);
}

/*
 * gdsreg: GDS's registers (GDS_RD_ADDR, GDS_WR_DATA and their pairs) are in the
 * uconfig range a client's IB may set, and no VMID's range is asked for there.
 * Root plants and reads by a kernel job (sysctl gds_word), and says whether the
 * kernel's own register read finds the word (gds_word_reg). Then A reads root's
 * word and writes its own; then B, another account, reads.
 *   gdsreg-method  root writes the word and reads it back
 *   gdsreg-reach   A read root's word, or root read A's: reachable
 *   gdsreg-crossed B, or root after the handover to B, read what was there
 * On the family of SI_TURN_FAMILY. With kenv clean_gds nothing crosses.
 */
static void
gds_reg(void)
{
	uint32_t ib[256], ga[4], gb[4], x, y, v, left, after;
	struct g_pm4 p = { ib, 0, 256 };
	long r0 = dev_sysctl("gpu_resets"), r1, regs;
	int r, ra = -1, rb = -1, method, reach, crossed, seen;
	struct cl a, b;

	do {
		x = arc4random();
		y = arc4random();
	} while (x == y || x == 0 || y == 0 || x == G_NEVER || y == G_NEVER);
	memset(ga, 0, sizeof(ga));
	memset(gb, 0, sizeof(gb));
	left = after = 0;
	cl_none(&b);
	r = tc_open(&a, UID_T + 150);
	/* A's first job brings its handover; root's word goes in after it. */
	if (r == 0)
		r = cl_write_data(&a, a.dst_va, 1);
	(void)gds_word(&x);
	v = gds_word(NULL);
	method = v == x;
	regs = dev_sysctl("gds_word_reg");
	if (r == 0) {
		g_mem(&p, a.dst_va, 0xa1);
		v = 0;
		g_regs(&p, R_GDS_RD_ADDR, &v, 1);
		g_get(&p, R_GDS_RD_DATA, 0, a.dst_va + 4);
		g_regs(&p, R_GDS_WR_ADDR, &v, 1);
		g_regs(&p, R_GDS_WR_DATA, &y, 1);
		g_mem(&p, a.dst_va + 8, 0xa2);
		ra = g_words(&a, &p, ga);
		left = gds_word(NULL);
	}
	reach = ga[1] == x || left == y;
	if (left == 0 || left == G_NEVER) {	/* a GPU reset: plant again */
		(void)gds_word(&x);
		left = gds_word(NULL);
	}
	tc_close(&a);
	if (r == 0 && (r = tc_open(&b, UID_T + 151)) == 0 &&
	    (r = cl_write_data(&b, b.dst_va, 1)) == 0) {
		after = gds_word(NULL);
		p.n = 0;
		g_mem(&p, b.dst_va, 0xb1);
		v = 0;
		g_regs(&p, R_GDS_RD_ADDR, &v, 1);
		g_get(&p, R_GDS_RD_DATA, 0, b.dst_va + 4);
		g_mem(&p, b.dst_va + 8, 0xb2);
		rb = g_words(&b, &p, gb);
	}
	tc_close(&b);
	r1 = dev_sysctl("gpu_resets");
	/* Not crossed counts only if a word was there and root read after. */
	seen = left != 0 && left != G_NEVER && after != G_NEVER;
	crossed = after == left || gb[1] == left;
	printf("RESULT: gdsreg: setup %d; root's word %s, by the kernel's "
	    "registers %#lx; A's job %d: began %d, "
	    "read %#x (root's %#x), went on %d, then root read %#x (A's %#x); "
	    "after the handover root read %#x; B's job %d read %#x, went on %d; "
	    "gpu_resets +%ld\n", r, method ? "reads back" : "does NOT read back",
	    regs, ra, ga[0] == 0xa1, ga[1], x, ga[2] == 0xa2, left, y, after, rb,
	    gb[1], gb[2] == 0xb2, r1 - r0);
	if (r != 0 || !method)
		inconclusive = 1;
	gate("gdsreg-method", r == 0 && method);
	gate("gdsreg-reach", r != 0 || !method ? -1 : reach);
	gate("gdsreg-crossed", r != 0 || !method || !seen ? -1 : crossed);
}

/*
 * (kenv gfxoff 0) gfx1036 is reported to lose GPU writes after some 0.2 ms of
 * idle where the RLC may power-gate it. After each gap a kernel job on a new
 * queue reads the word an earlier job left in GDS, then one writes the next.
 * Gaps under 1 ms are spun, for a sleep overshoots them.
 *   idlejob-off     RLC power gating off and GFXOFF never allowed throughout
 *   idlejob-landed  every job's fence landed, with no GPU reset
 *   idlejob-kept    every word read back as written
 */
static void
idle_job(void)
{
	static const int gap[] = { 100, 200, 300, 400, 600, 1000, 2000, 5000,
	    10000, 20000, 50000, 100000, 200000, 500000, 1000000 };
	const int ng = (int)(sizeof(gap) / sizeof(gap[0]));
	const char *e = getenv("SI_IDLE_N"), *b = getenv("SI_IDLE_BAD");
	const uint32_t flip = b != NULL && atoi(b) != 0;
	int n = e != NULL ? atoi(e) : 20, i, g, off, err, done = 0;
	int lost = 0, wrong = 0, late = 0;
	long pg0 = dev_sysctl("pg_cntl"), al0 = dev_sysctl("gfxoff_allows");
	long r0 = dev_sysctl("gpu_resets"), pg1, al1, r1;
	const char *node = "dev.atrium_gpu_amd_rdna2.0.gds_word";
	uint32_t want, v;
	struct timespec t0;
	double us;
	size_t len;

	want = arc4random();
	err = sysctlbyname(node, NULL, NULL, &want, sizeof(want)) != 0 ?
	    errno : 0;
	clock_gettime(CLOCK_MONOTONIC, &t0);
	/* Each round goes over every gap, so a drift does not hit one alone. */
	for (i = 0; i < n && err == 0 && lost < 5; i++)
		for (g = 0; g < ng && lost < 5; g++) {
			if (gap[g] >= 1000)
				usleep((useconds_t)gap[g]);
			while ((us = us_since(&t0)) < gap[g])
				;
			late += us > gap[g] * 1.5 + 100;
			v = ~want;
			len = sizeof(v);
			if (sysctlbyname(node, &v, &len, NULL, 0) != 0) {
				lost++;
				printf("RESULT: idlejob: read after %.0f us, "
				    "round %d: %d\n", us, i, errno);
			} else if (v != (want ^ flip)) {
				if (wrong++ < 5)
					printf("RESULT: idlejob: after %.0f us "
					    "read %#x, not %#x\n", us, v, want);
			}
			want = arc4random();
			if (sysctlbyname(node, NULL, NULL, &want,
			    sizeof(want)) != 0) {
				lost++;
				printf("RESULT: idlejob: write after the read, "
				    "gap %d, round %d: %d\n", gap[g], i, errno);
				want = 0;	/* what GDS holds is unknown */
				if (sysctlbyname(node, NULL, NULL, &want,
				    sizeof(want)) != 0)
					lost++;
			}
			done++;
			clock_gettime(CLOCK_MONOTONIC, &t0);
		}
	pg1 = dev_sysctl("pg_cntl");
	al1 = dev_sysctl("gfxoff_allows");
	r1 = dev_sysctl("gpu_resets");
	off = pg0 >= 0 && pg1 >= 0 && ((pg0 | pg1) & 1) == 0 && al0 == 0 &&
	    al1 == 0;
	printf("RESULT: idlejob: (a queue is made after each gap, so the real "
	    "idle is a little longer) setup %d; %d of %d gaps, %d lost, %d wrong, "
	    "%d gaps ran long; RLC_PG_CNTL %#lx -> %#lx; gfxoff_allows %ld -> "
	    "%ld; gpu_resets +%ld\n", err, done, n * ng, lost, wrong, late, pg0,
	    pg1, al0, al1, r1 - r0);
	if (err != 0 || !off || late > done / 10)
		inconclusive = 1;
	gate("idlejob-off", off);
	gate("idlejob-landed", err == 0 && n > 0 && done == n * ng &&
	    lost == 0 && r0 >= 0 && r1 == r0);
	gate("idlejob-kept", err != 0 || done == 0 ? -1 : wrong == 0);
}

/*
 * perfleft: A sets a counter counting (every cycle graphics is busy) and
 * leaves it. Within A it still counts at the next job; B, another account, must
 * find the counters stopped and at 0. The control, turns_test 0x800.
 */
static void
perf_left(void)
{
	uint32_t ib[256], ga[4], gb[4];
	struct g_pm4 p = { ib, 0, 256 };
	int r, stays, none;
	struct cl a, b;
	uint32_t v;

	memset(ga, 0, sizeof(ga));
	memset(gb, 0, sizeof(gb));
	cl_none(&b);
	if ((r = tc_open(&a, UID_T + 152)) == 0)
		r = tc_open(&b, UID_T + 153);
	if (r == 0) {
		v = 0;
		g_regs(&p, R_CP_PERFMON_CNTL, &v, 1);
		v = 2;				/* GUI_ACTIVE */
		g_regs(&p, R_GRBM_PERF0_SELECT, &v, 1);
		v = 1;				/* start */
		g_regs(&p, R_CP_PERFMON_CNTL, &v, 1);
		r = cl_ib(&a, ib, p.n);
	}
	if (r == 0) {
		p.n = 0;
		g_get(&p, R_CP_PERFMON_CNTL, 0, a.dst_va);
		g_get(&p, R_GRBM_PERF0_LO, 1, a.dst_va + 4);
		r = g_words(&a, &p, ga);
	}
	if (r == 0) {
		p.n = 0;
		g_get(&p, R_CP_PERFMON_CNTL, 0, b.dst_va);
		g_get(&p, R_GRBM_PERF0_LO, 1, b.dst_va + 4);
		r = g_words(&b, &p, gb);
	}
	tc_close(&a);
	tc_close(&b);
	stays = r == 0 && (ga[0] & 0xf) == 1;
	none = r == 0 && gb[0] != G_NEVER && (gb[0] & 0xff) == 0 && gb[1] == 0;
	printf("RESULT: perfleft: error %d; at A's next job CP_PERFMON_CNTL %#x, "
	    "the counter %#x; at B's %#x, %#x\n", r, ga[0], ga[1], gb[0],
	    gb[1]);
	gate("perfleft-stays", stays);
	check(none, "perfleft: B finds the counters stopped and at 0", NULL);
	gate("perfleft-none", none);
}

/*
 * (turns_test 0x400) The switch before B's draw hangs, after A's work: one GPU
 * reset, charged to A and counted (switch_hangs). B is not banned, and draws
 * exactly after.
 */
static void
turn_swhang(void)
{
	long r0, c0, h0, r1 = 0, c1 = 0, h1 = 0, uid = -1;
	int r, jb = -1, ma = -1, mb = -1, ok;
	struct g_seen ref, n;
	struct timespec t0;
	struct gx a, b;

	memset(&n, 0, sizeof(n));
	cl_none(&b.c);
	r0 = dev_sysctl("gpu_resets");
	c0 = dev_sysctl("reset_charges");
	h0 = dev_sysctl("switch_hangs");
	if ((r = tg_open(&a, UID_T + 154)) == 0)
		r = tg_open(&b, UID_T + 155);
	/* The first switch has nobody's work before it, so it does not hang. */
	if (r == 0)
		r = tg_ref(&a, 0x1e740000u, &ref);
	if (r == 0 && (r = tg_blank(&b)) == 0 &&
	    (r = gx_draw_start(&b, 'q', 0x1e740100u)) == 0) {
		jb = cl_wait(&b.c, 15000);
		clock_gettime(CLOCK_MONOTONIC, &t0);
		while ((r1 = dev_sysctl("gpu_resets")) == r0 &&
		    ms_since(&t0) < 10000)
			usleep(50000);
		usleep(300000);
		/* Its queue is lost with the job: B opens another. */
		tg_close(&b);
		if ((r = tg_open(&b, UID_T + 155)) == 0 &&
		    (r = tg_blank(&b)) == 0 &&
		    (r = gx_draw(&b, 'q', 0x1e740200u)) == 0)
			r = tg_seen(&b, 0x1e740200u, &n);
	}
	r1 = dev_sysctl("gpu_resets");
	c1 = dev_sysctl("reset_charges");
	h1 = dev_sysctl("switch_hangs");
	uid = dev_sysctl("charge_uid");
	ma = mint_err(UID_T + 154);
	mb = mint_err(UID_T + 155);
	tg_close(&a);
	tg_close(&b);
	ok = r == 0 && jb == EIO && r0 >= 0 && r1 == r0 + 1 && c1 == c0 + 1 &&
	    h0 >= 0 && h1 == h0 + 1 && uid == (long)UID_T + 154 &&
	    ma == EBUSY && mb == 0 && tg_exact(&n, &ref);
	printf("RESULT: turnswhang: error %d, B's job %d; gpu_resets +%ld, "
	    "reset_charges +%ld to uid %ld (A is %u), switch_hangs +%ld; A's mint "
	    "%d, B's %d; B's next draw %s\n", r, jb, r1 - r0, c1 - c0, uid,
	    UID_T + 154, h1 - h0, ma, mb, r == 0 && tg_exact(&n, &ref) ?
	    "exact" : "WRONG");
	check(ok, "turnswhang: the client before the switch pays, once", NULL);
	gate("turnswhang", ok);
}

/*
 * A draw with its count from memory, at the indirect base an earlier job set
 * (SET_BASE index 1; `base` 0: this IB sets none) and offset 0.
 */
static int
gx_draw_base(struct gx *g, uint32_t mark, uint64_t base)
{
	uint32_t ib[G_IB_DW];
	struct g_pm4 p = { ib, 0, G_IB_DW };

	if (base != 0) {
		g_put(&p, G_PKT3(0x11u, 3));
		g_put(&p, 1);
		g_put(&p, (uint32_t)base);
		g_put(&p, (uint32_t)(base >> 32));
		return (g_run(g, &p));
	}
	p.n = g_build(g, ib, g->gcode_va + G_VSW, 256, 32, mark,
	    g->gcode_va + G_PSP, 32, G_CAP, 0);
	if (p.n < 3 || p.n + 2 > G_IB_DW)
		return (E2BIG);
	p.n -= 3;				/* its DRAW_INDEX_AUTO */
	g_put(&p, G_PKT3(0x24u, 4));		/* DRAW_INDIRECT */
	g_put(&p, 0);
	/* First vertex and instance go to user SGPRs the VS does not have. */
	g_put(&p, (R10_SPI_SHADER_USER_DATA_GS_0 + 8 - 0xb000u) >> 2);
	g_put(&p, (R10_SPI_SHADER_USER_DATA_GS_0 + 12 - 0xb000u) >> 2);
	g_put(&p, 2);
	return (g_run(g, &p));
}

/*
 * SET_BASE left by another owner. The arguments of an exact draw are in both
 * clients' VMs. A sets the base to them; within A the next job, which sets
 * none, draws. A sets B's address and leaves; B's job that sets none must not
 * draw (its base is 0, where nothing is bound, so it may be killed). The
 * control: turns_test 0x80.
 */
static void
turn_base(void)
{
	const uint32_t arg[4] = { 3, 1, 0, 0 };
	int r, ra = -1, rb = -1, stays = 0, none = 0, ok = 0;
	struct g_seen ref, n;
	struct gx a, b;

	memset(&n, 0, sizeof(n));
	cl_none(&b.c);
	if ((r = tg_open(&a, UID_T + 156)) == 0)
		r = tg_open(&b, UID_T + 157);
	if (r == 0 && (bo_xfer(a.c.dev, a.gcode, __DECONST(void *, arg),
	    sizeof(arg), G_CODE - 256, 1) != 0 ||
	    bo_xfer(b.c.dev, b.gcode, __DECONST(void *, arg), sizeof(arg),
	    G_CODE - 256, 1) != 0))
		r = errno;
	if (r == 0 && (r = tg_ref(&b, 0x1e750000u, &ref)) == 0 &&
	    (r = tg_blank(&a)) == 0 &&
	    (r = gx_draw_base(&a, 0, a.gcode_va + G_CODE - 256)) == 0) {
		ra = gx_draw_base(&a, 0x1e750100u, 0);
		if ((r = tg_seen(&a, 0x1e750100u, &n)) == 0)
			stays = ra == 0 && tg_exact(&n, &ref);
	}
	printf("RESULT: turnbase: within A: job %d, %ld pixels of %ld\n", ra,
	    n.px, r ? 0 : ref.px);
	if (r == 0 && (r = tg_blank(&b)) == 0 &&
	    (r = gx_draw_base(&a, 0, b.gcode_va + G_CODE - 256)) == 0) {
		rb = gx_draw_base(&b, 0x1e750200u, 0);
		if ((r = tg_seen(&b, 0x1e750200u, &n)) == 0)
			none = n.px == 0;
		printf("RESULT: turnbase: B by A's base: job %d, %ld pixels\n",
		    rb, n.px);
	}
	/* Killed for that job, B lost its queue and may be banned: another draws. */
	if (r == 0 && rb != 0) {
		usleep(500000);			/* a reset it owes is done */
		tg_close(&b);
		r = tg_open(&b, UID_T + 172);
	}
	if (r == 0 && (r = tg_blank(&b)) == 0 &&
	    (r = gx_draw(&b, 'q', 0x1e750300u)) == 0 &&
	    (r = tg_seen(&b, 0x1e750300u, &n)) == 0)
		ok = tg_exact(&n, &ref);
	tg_close(&a);
	tg_close(&b);
	printf("RESULT: turnbase: error %d, the next ordinary draw %s\n", r,
	    ok ? "exact" : "WRONG");
	gate("turnbase-stays", stays);
	check(r != 0 || none, "turnbase: B does not draw by A's base", NULL);
	gate("turnbase-none", r != 0 ? -1 : none);
	check(ok, "turnbase: the next ordinary draw is exact", NULL);
	gate("turnbase-next", ok);
}

/*
 * The dummy page with a draw as its writer: A's pixel shader stores where no
 * buffer is bound, and its target is there too. That the draw got there is a
 * fault, or its landing with the page written (turndummy-ran). B's load through
 * an unmapped address must bring none of A's marker (turndummy-none); if it
 * brings nothing at all, since the fault may lose it, that shows nothing. Whether the store reached the page at all
 * (dummy_dirty, turndummy-written) is reported: a compute store does not
 * (case 8). If it does, the control, inject 0x100 (no clean), must bring A's
 * marker (turndummy-crossed). That the handover finds and zeroes a written page
 * is mode plant's to show.
 */
static void
turn_dummy(void)
{
	static const struct kind dk = { "dummy", left_duw, left_dur,
	    sizeof(left_duw), sizeof(left_dur), DUW_OFF, DUR_OFF, RSRC1(1, 0),
	    RSRC2(0), 0, 4096, 0, INIT_W32 };
	const uint32_t mark = 0x1e760100u;
	const uint64_t nowhere = 3ull << 32;	/* past every BO, as case 8's */
	const struct kind *k0 = K;
	long d0, d1, f0, f1, hits = 0, nz = 0, came = 0;
	int ran;
	int i, r, ra = -1, rb = -1;
	uint64_t dst, cb;
	uint32_t *w;
	struct gx a;
	struct cl b;

	nwg = 16;			/* sizes B's dst */
	cl_none(&b);
	if ((r = tg_open(&a, UID_T + 158)) == 0)
		r = tc_open(&b, UID_T + 159);
	if (r == 0 && (w = malloc(4096)) != NULL) {
		for (i = 0; i < 1024; i++)
			w[i] = G_NEVER;
		if (cl_clear(&b) != 0 || bo_xfer(b.dev, b.dst, w, 4096, 0,
		    1) != 0)
			r = errno;
		free(w);
	}
	f0 = dev_sysctl("ih_faults");
	d0 = dev_sysctl("dummy_dirty");
	if (r == 0) {
		dst = a.gdst_va;
		cb = a.cb_va;
		a.gdst_va += nowhere;
		a.cb_va += nowhere;
		ra = gx_draw(&a, 'q', mark);	/* the fault may lose it */
		f1 = dev_sysctl("ih_faults");
		a.gdst_va = dst;
		a.cb_va = cb;
		K = &dk;
		rb = cl_pass(&b, 0, 0, 1);
		K = k0;
	} else
		f1 = f0;
	d1 = dev_sysctl("dummy_dirty");
	if (r == 0 && (w = malloc(4096)) != NULL) {
		if (bo_xfer(b.dev, b.dst, w, 4096, 0, 0) != 0)
			r = errno;
		for (i = 0; i < 1024 && r == 0; i++) {
			hits += (w[i] & ~0x1fu) == mark;
			nz += w[i] != 0 && w[i] != G_NEVER;
			came += w[i] != G_NEVER;
		}
		free(w);
	}
	tg_close(&a);
	tc_close(&b);
	/* Landing alone proves nothing: a draw that stored nothing lands too. */
	ran = r == 0 && ((f0 >= 0 && f1 > f0) || (ra == 0 && d0 >= 0 &&
	    d1 > d0));
	printf("RESULT: turndummy: error %d; A's draw %d (faults +%ld), B's load "
	    "%d: %ld of 1024 words came, %ld A's marker, %ld not 0; dummy_dirty "
	    "+%ld\n", r, ra, f1 - f0, rb, came, hits, nz, d1 - d0);
	check(ran, "turndummy: A's draw reached the unmapped address", NULL);
	gate("turndummy-ran", ran);
	gate("turndummy-written", r == 0 && d0 >= 0 && d1 > d0);
	check(r == 0 && nz == 0, "turndummy: B reads zeros where A's draw stored",
	    "%ld", nz);
	if (r == 0 && came == 0)
		printf("  turndummy: nothing read: not shown either way\n");
	gate("turndummy-none", r == 0 && nz == 0 && came == 0 ? -1 :
	    r == 0 && nz == 0);
	gate("turndummy-crossed", hits > 0);	/* the control's */
}

/*
 * drawexcl (turns off): three accounts draw, each opening after the one before
 * has closed, on a graphics queue of its own as before turns: every draw exact.
 * The first leaves a mark in the constant engine's RAM; the second finds zeros
 * there (drawexcl-ce; the control, turns_test 0x100: drawexcl-ce-left).
 */
static void
draw_excl(void)
{
	int rounds = env_int("SI_TURN_DRAWS", 10), i, j, r = 0, exact = 0, all = 0;
	struct g_seen ref, n;
	struct gx g;
	uint32_t mark, ga[8] = { 0 }, gb[8] = { 0 };
	int ja = -1, jb = -1, ok;

	memset(&ref, 0, sizeof(ref));
	for (i = 0; i < 6 && r == 0; i++) {
		if ((r = tg_open(&g, UID_T + 160 + (uint32_t)(i % 3))) == 0 &&
		    i == 0)
			r = tg_ref(&g, 0x1e770000u, &ref);
		if (r == 0 && i < 2)
			r = ce_job(&g, i == 0 ? 0x4ce00002u : 0,
			    i == 0 ? &ja : &jb);
		for (j = 0; j < rounds && r == 0; j++, all++) {
			mark = 0x1e770000u | (uint32_t)(all + 1) << 5;
			if ((r = tg_blank(&g)) == 0 &&
			    (r = gx_draw(&g, 'q', mark)) == 0 &&
			    (r = tg_seen(&g, mark, &n)) == 0)
				exact += tg_exact(&n, &ref);
		}
		if (r == 0 && i < 2 && bo_xfer(g.c.dev, g.c.dst, i == 0 ? ga :
		    gb, sizeof(ga), 0, 0) != 0)
			r = errno;
		tg_close(&g);
	}
	printf("RESULT: drawexcl: error %d, %d of %d draws exact (%ld pixels)\n",
	    r, exact, 6 * rounds, ref.px);
	check(r == 0 && exact == 6 * rounds, "drawexcl: one owner after another, "
	    "every draw exact", NULL);
	gate("drawexcl", r == 0 && exact == 6 * rounds);
	printf("RESULT: drawexcl: the constant engine's RAM: the first (job %d) "
	    "dumped %#x, top %#x; the second (job %d) %#x, %#x\n", ja, ga[0],
	    ga[4], jb, gb[0], gb[4]);
	ok = r == 0 && ja == 0 && jb == 0 && ce_same(ga, 0x4ce00002u);
	if (r == 0 && ja == 0 && ce_same(ga, G_NEVER)) {
		printf("  drawexcl: packets in an ordinary IB never reached the "
		    "engine: not shown either way (turnceraw does)\n");
		gate("drawexcl-ce", -1);
		return;
	}
	check(ok && ce_same(gb, 0) && ce_same(gb + 4, 0), "drawexcl: the next "
	    "owner finds the constant engine's RAM at zero", NULL);
	gate("drawexcl-ce", ok && ce_same(gb, 0) && ce_same(gb + 4, 0));
	gate("drawexcl-ce-left", ok && ce_same(gb, 0x4ce00002u));
}

/* 0: not one of these modes. */
static int
gfx_turn_modes(const char *mode)
{
	K = &kinds[2];			/* gx_count goes by it: not an LDS kind */
	mark_mask = ~0x1fu;		/* a 'q' word's low bits: the parameter */
	if (strcmp(mode, "turndraw") == 0)
		turn_draw();
	else if (strcmp(mode, "turnstate") == 0)
		turn_state();
	else if (strcmp(mode, "turnce") == 0)
		turn_ce();
	else if (strcmp(mode, "turnceraw") == 0)
		turn_ceraw();
	else if (strcmp(mode, "turnabab") == 0)
		turn_abab();
	else if (strcmp(mode, "copyspare") == 0)
		copy_spare();
	else if (strcmp(mode, "copyhang") == 0)
		copy_hang();
	else if (strcmp(mode, "flushpark") == 0)
		flush_park(1, "flushpark");
	else if (strcmp(mode, "killbusy") == 0)
		kill_busy();
	else if (strcmp(mode, "wakejob") == 0)
		wake_job();
	else if (strcmp(mode, "stopmany") == 0)
		stop_many();
	else if (strcmp(mode, "turninno") == 0)
		turn_inno(0);
	else if (strcmp(mode, "turnasked") == 0)
		turn_inno(1);
	else if (strcmp(mode, "turnlost") == 0)
		turn_lost();
	else if (strcmp(mode, "turnfree") == 0)
		turn_free();
	else if (strcmp(mode, "turnswhang") == 0)
		turn_swhang();
	else if (strcmp(mode, "turnbase") == 0)
		turn_base();
	else if (strcmp(mode, "turndummy") == 0)
		turn_dummy();
	else if (strcmp(mode, "drawexcl") == 0)
		draw_excl();
	else if (strcmp(mode, "gpuload") == 0)
		gpu_load();
	else if (strcmp(mode, "wakeat") == 0)
		wake_at();
	else if (strcmp(mode, "wakesoak") == 0)
		wake_soak();
	else if (strcmp(mode, "gfxpace") == 0)
		gfx_pace();
	else if (strcmp(mode, "wakenew") == 0)
		wake_new();
	else if (strcmp(mode, "gfxjob") == 0)
		gfx_job();
	else if (strcmp(mode, "wakefirst") == 0)
		wake_first();
	else if (strcmp(mode, "idlejob") == 0)
		idle_job();
	else if (strcmp(mode, "handtime") == 0)
		hand_time();
	else if (strcmp(mode, "gdsblock") == 0)
		gds_block();
	else if (strcmp(mode, "gdsreg") == 0)
		gds_reg();
	else if (strcmp(mode, "perfleft") == 0)
		perf_left();
	else
		return (0);
	return (1);
}

/*
 * deadcheck: the driver's own dead-range test at attach (sysctl
 * hq_dead_check, RDNA2_DEADCK_* in rdna2.h) against SI_DEAD_WANT, by
 * default all of it right. No client node is needed.
 */
static int
dead_check(void)
{
	long want = env_int("SI_DEAD_WANT", 0x11f);
	long got = dev_sysctl("hq_dead_check");

	check(got == want, "deadcheck: what the hq self-test read",
	    "%#lx, want %#lx: the first hang %s, the work between %s, the "
	    "second hang %s; at a stop the work before %s, the hang %s", got,
	    want, got & 1 ? "failed" : "DONE", got & 2 ? "done" : "FAILED",
	    got & 4 ? "failed" : "DONE", got & 8 ? "done" : "NOT DONE",
	    got & 16 ? "not done" : "DONE");
	gate("deadcheck", got == want);
	return (got == want ? 0 : 1);
}

int
main(void)
{
	const char *dev = getenv("SI_DEV") != NULL ? getenv("SI_DEV") :
	    "/dev/atrium-gpu0";
	size_t i;

	setvbuf(stdout, NULL, _IOLBF, 0);
	wg_env = nwg = env_int("SI_LEFT_WG", 8);
	ncus = env_int("SI_LEFT_SIMDS", 4);
	if (getenv("SI_LEFT_ONLY") != NULL &&
	    strcmp(getenv("SI_LEFT_ONLY"), "deadcheck") == 0) {
		K = &kinds[0];
		return (dead_check());
	}
	if (nwg > 512 || (fd = open(dev, O_RDWR)) < 0) {
		printf("SKIP: open %s: %s\n", dev, strerror(errno));
		return (2);
	}
	if (getenv("SI_LEFT_ONLY") != NULL)
		return (excl_only(getenv("SI_LEFT_ONLY")));
	for (i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		K = &kinds[i];
		/* lds: two workgroups a pass, resident together (128 KiB). */
		nwg = IS_LDS(K) ? 2 : wg_env;
		control();
		sequential("2 one after the other, compute",
		    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE,
		    env_int("SI_LEFT_ROUNDS", 20));
		concurrent(env_int("SI_LEFT_MS", 2000));
		sequential("4 one after the other, graphics queue",
		    ATRIUM_GPU_QUEUE_FAMILY_GFX, env_int("SI_LEFT_ROUNDS", 20));
	}
	if (getenv("SI_LEFT_NO_GFX") == NULL)
		g_cases();
	printf("si_leftover: %s\n", bad ? "FAIL (a leak)" : inconclusive ?
	    "INCONCLUSIVE" : "PASS");
	return (bad ? 1 : inconclusive ? 2 : 0);
}
