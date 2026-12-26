/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_leftover — does a client's shader see LDS that another client's
 * shader left behind (the LeftoverLocals class of leak)? On the RDNA2
 * module. Each client has its own VM, so its own VMID, which is what the
 * hardware tells clients apart by; a client in another jail differs from
 * these only in its account.
 *
 * Two hand-assembled gfx1036 compute shaders, 64 threads (two wave32
 * waves) per workgroup, each workgroup allocating 64 KiB of LDS, the whole
 * LDS of a CU in CU mode, so any two workgroups on one CU share every
 * byte:
 *   writer: fills all 64 KiB with a marker (USER_DATA_4), then ends;
 *   reader: copies all 64 KiB, unwritten, to dst + 64 KiB * workgroup id.
 * Each pass dispatches SI_LEFT_WG (8) workgroups, enough to cover every CU.
 *
 *  1. Positive control: A writes, then A reads (same VMID). The reader
 *     must see A's marker, or the method cannot see leftovers and the
 *     test exits 2.
 *  2. Sequential, compute: A writes and finishes; B reads. Words of A's
 *     marker in B's copy are a leak across VMIDs.
 *  3. At the same time, compute: a child process (its own fd and VM,
 *     standing in for frescod compositing) dispatches writers for
 *     SI_LEFT_MS (2000) ms while B reads, pass after pass.
 *  4. One after the other on the graphics queue (when offered): A
 *     writes on a gfx queue and closes it; B gets the gfx queue and
 *     reads. This is how two apps share the iGPU's graphics queue today.
 *
 * PASS means no leak in 2 to 4. Run as root with the client node attached
 * (SI_DEV, default /dev/atrium-gpu0). Exit 0: no leak, 1: a leak, 2:
 * could not run or the control saw nothing.
 */
#include <sys/types.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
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

#define BIND_CODE	(ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
#define LDS_BYTES	65536u
#define CODE_WRITER	0u
#define CODE_READER	256u
/* COMPUTE_PGM_RSRC2: 5 user SGPRs, TGID_X_EN (s5), LDS_SIZE 128 x 512 B. */
#define LEFT_RSRC2	(5u << 1 | 1u << 7 | 128u << 15)
#define IB_RSRC2_DW	15u
#define IB_DIM_X_DW	45u

/*
 * writer (llvm-mc-19 -mcpu=gfx1036):
 *	v_lshlrev_b32 v1, 4, v0
 *	v_mov_b32 v2..v5, s4
 *	s_mov_b32 s6, 64
 * L:	ds_write_b128 v1, v[2:5]
 *	v_add_nc_u32 v1, 0x400, v1
 *	s_sub_u32 s6, s6, 1
 *	s_cmp_lg_u32 s6, 0
 *	s_cbranch_scc1 L
 *	s_waitcnt lgkmcnt(0)
 *	s_endpgm
 */
static const uint32_t left_writer[15] = {
	0x34020084, 0x7e040204, 0x7e060204, 0x7e080204, 0x7e0a0204, 0xbe8603c0,
	0xdb7c0000, 0x00000201, 0x4a0202ff, 0x00000400, 0x80868106, 0xbf078006,
	0xbf85fff9, 0xbf8cc07f, 0xbf810000,
};
/*
 * reader:
 *	v_lshlrev_b32 v1, 4, v0
 *	s_lshl_b32 s7, s5, 16
 *	v_add_nc_u32 v6, s7, v1
 *	s_mov_b32 s6, 64
 * L:	ds_read_b128 v[2:5], v1
 *	s_waitcnt lgkmcnt(0)
 *	global_store_dwordx4 v6, v[2:5], s[2:3]
 *	v_add_nc_u32 v1, 0x400, v1
 *	v_add_nc_u32 v6, 0x400, v6
 *	s_sub_u32 s6, s6, 1
 *	s_cmp_lg_u32 s6, 0
 *	s_cbranch_scc1 L
 *	s_waitcnt_vscnt null, 0
 *	s_endpgm
 */
static const uint32_t left_reader[18] = {
	0x34020084, 0x8f079005, 0x4a0c0207, 0xbe8603c0, 0xdbfc0000, 0x02000001,
	0xbf8cc07f, 0xdc788000, 0x00020206, 0x4a0202ff, 0x00000400, 0x4a0c0cff,
	0x00000400, 0x80868106, 0xbf078006, 0xbf85fff4, 0xbbfd0000, 0xbf810000,
};

static int fd, bad, nwg;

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
	if ((c->code = bo_alloc(dev, 4096)) < 0 ||
	    (c->ib = bo_alloc(dev, 4096)) < 0 ||
	    (c->dst = bo_alloc(dev, (uint64_t)nwg * LDS_BYTES)) < 0 ||
	    vm_bind(dev, c->vm, c->code, BIND_CODE, &c->code_va) != 0 ||
	    vm_bind(dev, c->vm, c->ib, BIND_CODE, &c->ib_va) != 0 ||
	    vm_bind(dev, c->vm, c->dst, 0, &c->dst_va) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_writer),
	    sizeof(left_writer), CODE_WRITER, 1) != 0 ||
	    bo_xfer(dev, c->code, __DECONST(void *, left_reader),
	    sizeof(left_reader), CODE_READER, 1) != 0)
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
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;
	uint32_t ib[SIOPS10_IB_DW];
	uint64_t prm[4];
	u_int i;

	prm[0] = c->code_va + (writer ? CODE_WRITER : CODE_READER);
	prm[1] = 0;
	prm[2] = c->dst_va;
	prm[3] = mark;
	memcpy(ib, siops10_ib, sizeof(ib));
	for (i = 0; i < SIOPS10_NPATCH; i++)
		ib[siops10_patch[i].dw] = (uint32_t)(prm[siops10_patch[i].which] >>
		    siops10_patch[i].shift);
	ib[IB_RSRC2_DW] = LEFT_RSRC2;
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

/* Words of the reader's copy equal to `mark`, or an errno as -1. */
static long
cl_count(struct cl *c, uint32_t mark, long *nonzero)
{
	size_t n = (size_t)nwg * LDS_BYTES / 4, i;
	uint32_t *w;
	long hits = 0;

	if ((w = malloc(n * 4)) == NULL)
		return (-1);
	if (bo_xfer(c->dev, c->dst, w, n * 4, 0, 0) != 0) {
		free(w);
		return (-1);
	}
	*nonzero = 0;
	for (i = 0; i < n; i++) {
		hits += w[i] == mark;
		*nonzero += w[i] != 0;
	}
	free(w);
	return (hits);
}

static int
cl_clear(struct cl *c)
{
	size_t n = (size_t)nwg * LDS_BYTES;
	void *z = calloc(1, n);
	int r;

	if (z == NULL)
		return (-1);
	r = bo_xfer(c->dev, c->dst, z, n, 0, 1);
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

	printf("%s: %s", ok ? "PASS" : "FAIL", what);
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
#define PASS_WORDS	((long)nwg * LDS_BYTES / 4)

/* 1: A writes, then A reads. Returns whether leftovers were seen. */
static int
control(void)
{
	struct cl a;
	long hits = -1, nz = 0;
	int r;

	if (cl_open(&a, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0 ||
	    cl_clear(&a) != 0) {
		printf("SKIP: 1 control: setup: %s\n", strerror(errno));
		cl_close(&a);
		return (0);
	}
	if ((r = cl_pass(&a, 1, 0x1eff0001, 1)) == 0 &&
	    (r = cl_pass(&a, 0, 0, 1)) == 0)
		hits = cl_count(&a, 0x1eff0001, &nz);
	printf("%s: 1 control: one client's reader sees its own writer's LDS "
	    "(%ld of %ld words, %ld not 0%s%s)\n", hits > 0 ? "PASS" : "FAIL",
	    hits, PASS_WORDS, nz, r ? ", " : "", r ? strerror(r) : "");
	cl_close(&a);
	return (hits > 0);
}

/* 2 (compute) and 4 (graphics): A writes and closes; B then reads. */
static void
sequential(const char *what, uint32_t family, int rounds)
{
	struct cl a, b;
	long hits = 0, h, nz, nzs = 0;
	int r = 0, round;
	uint32_t mark;

	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0x1eaa0000u | (uint32_t)round;
		if (cl_open(&a, fd, family) != 0) {
			r = errno;
			cl_close(&a);
			if (round == 0 && r == EINVAL &&
			    family == ATRIUM_GPU_QUEUE_FAMILY_GFX) {
				printf("SKIP: %s: no graphics queue offered\n",
				    what);
				return;
			}
			break;
		}
		r = cl_pass(&a, 1, mark, 1);
		cl_close(&a);
		if (r != 0)
			break;
		if (cl_open(&b, fd, family) != 0 || cl_clear(&b) != 0) {
			r = errno;
			cl_close(&b);
			break;
		}
		if ((r = cl_pass(&b, 0, 0, 1)) == 0) {
			if ((h = cl_count(&b, mark, &nz)) < 0)
				r = errno;
			else {
				hits += h;
				nzs += nz;
			}
		}
		cl_close(&b);
	}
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
	struct cl b;
	struct timespec t0, t;
	long hits = 0, h, nz, nzs = 0;
	int r = 0, passes = 0, status, pfd[2];
	pid_t child;
	char go;

	if (pipe(pfd) != 0) {
		check(0, "3 at the same time, compute", "pipe: %s",
		    strerror(errno));
		return;
	}
	if ((child = fork()) == 0) {
		struct cl a;
		int cfd = open(dev, O_RDWR), n = 0;

		close(pfd[0]);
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
			if (cl_wait(&a, 5000) != 0)
				_exit(1);
			n += 8;
			clock_gettime(CLOCK_MONOTONIC, &t);
		} while ((t.tv_sec - t0.tv_sec) * 1000 +
		    (t.tv_nsec - t0.tv_nsec) / 1000000 < ms);
		printf("  3: the writer ran %d passes\n", n);
		_exit(0);
	}
	close(pfd[1]);
	if (child < 0 || read(pfd[0], &go, 1) != 1) {
		check(0, "3 at the same time, compute", "the writer did not "
		    "start");
		close(pfd[0]);
		if (child > 0)
			(void)waitpid(child, &status, 0);
		return;
	}
	close(pfd[0]);
	if (cl_open(&b, fd, ATRIUM_GPU_QUEUE_FAMILY_COMPUTE) != 0)
		r = errno;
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
		if ((h = cl_count(&b, 0x1ebb0000u, &nz)) < 0) {
			r = errno;
			break;
		}
		hits += h;
		nzs += nz;
		passes++;
	}
	cl_close(&b);
	(void)waitpid(child, &status, 0);
	check(r == 0 && hits == 0 && WIFEXITED(status) &&
	    WEXITSTATUS(status) == 0, "3 at the same time, compute",
	    "%d reader passes, %ld of %ld words of the other process's marker, "
	    "%ld not 0, writer exit %d%s%s", passes, hits, PASS_WORDS * passes,
	    nzs, WIFEXITED(status) ? WEXITSTATUS(status) : -1, r ? ", " : "",
	    r ? strerror(r) : "");
}

int
main(void)
{
	const char *dev = getenv("SI_DEV") != NULL ? getenv("SI_DEV") :
	    "/dev/atrium-gpu0";

	setvbuf(stdout, NULL, _IOLBF, 0);
	nwg = env_int("SI_LEFT_WG", 8);
	if ((fd = open(dev, O_RDWR)) < 0) {
		printf("SKIP: open %s: %s\n", dev, strerror(errno));
		return (2);
	}
	if (!control()) {
		printf("si_leftover: the control saw no leftovers; nothing "
		    "below would mean anything\n");
		return (2);
	}
	sequential("2 one after the other, compute",
	    ATRIUM_GPU_QUEUE_FAMILY_COMPUTE, env_int("SI_LEFT_ROUNDS", 20));
	concurrent(env_int("SI_LEFT_MS", 2000));
	sequential("4 one after the other, graphics queue",
	    ATRIUM_GPU_QUEUE_FAMILY_GFX, env_int("SI_LEFT_ROUNDS", 20));
	printf("si_leftover: %s\n", bad ? "FAIL (a leak)" : "PASS");
	return (bad);
}
