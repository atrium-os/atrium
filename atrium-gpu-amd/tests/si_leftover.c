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
 *   fail:  (inject 0x200) the queue is refused with EIO, excl_n is back to
 *          0, and the next queue is made;
 *   over:  (inject 0x400) the cleaner's IB does not fit: EIO, excl_n 0,
 *          no clean counted;
 *   hang:  (inject 0x800) the first three cleans time out: EIO, one
 *          driver fault more each, a reset follows and the device lives,
 *          but the cores stay owed a clean; with three in 60 s a handover
 *          is refused at once (EIO); past the window the next handover's
 *          clean lands before its queue is let in.
 *
 * PASS means no leak in 2 to 4. Run as root with the client node attached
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

#define BIND_CODE	(ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
#define CODE_BYTES	8192u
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
	    sizeof(left_gpr_reader), kinds[2].roff, 1) != 0)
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
			hits += w[g * (REGION / 4) + i] == mark;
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
mint_fd(void)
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
	r = ioctl(c, ATRIUM_GPU_IOC_CLIENT_OPEN, &a);
	close(c);
	return (r != 0 ? -1 : (int)a.out_device_fd);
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

static int
excl_only(const char *mode)
{
	long n, c0, c1;

	K = &kinds[0];
	nwg = 2;
	if (strcmp(mode, "excl") == 0) {
		excl_owners();
		excl_killed();
	} else if (strcmp(mode, "fail") == 0) {
		expect_err("excl fail: a queue refused after its hold", EIO);
		n = dev_sysctl("excl_n");
		check(n == 0, "excl fail: excl_n after it", "%ld, want 0", n);
		expect_made("excl fail: the next queue");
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
	} else {
		printf("SKIP: SI_LEFT_ONLY=%s: excl, fail, over or hang\n", mode);
		return (2);
	}
	printf("si_leftover %s: %s\n", mode, bad ? "FAIL" : "PASS");
	return (bad ? 1 : 0);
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
	printf("si_leftover: %s\n", bad ? "FAIL (a leak)" : inconclusive ?
	    "INCONCLUSIVE" : "PASS");
	return (bad ? 1 : inconclusive ? 2 : 0);
}
