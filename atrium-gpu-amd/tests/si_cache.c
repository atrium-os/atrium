/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_cache — the GPU's shared caches carry nothing between the CPU and a
 * client, or from one client to the next, whatever the clients' IBs ask
 * for. Every IB here leaves out the ACQUIRE_MEM a careful client starts
 * with (tests/si_ops_gfx1036.h's IB without its first packet), so only the kernel's
 * own cache upkeep stands between the reads and stale lines.
 *
 *  1. Host writes reach the shader: the CPU writes a pattern into a BO
 *     (BO_WRITE), a shader copies it to another BO, the CPU reads that
 *     back; a new pattern each round, SI_CACHE_ROUNDS rounds (1000).
 *  2. Freed pages come back clean: client A (its own VM, queue and BO
 *     fds) fills the first 256 bytes of each page of an SI_CACHE_PAGES
 *     (16) page BO with a pattern and closes it all; client B allocates a
 *     BO of the same size and copies the same bytes out before writing
 *     anything: every word must be 0. SI_CACHE_FREES rounds (300).
 *  3. FEATURES_V1 has CACHE_ISOLATED.
 *  4. Dirty lines of a killed queue never reach the next owner: A's IB
 *     fills the start of every page, then waits forever (WAIT_REG_MEM on
 *     a word that never changes), so its closing RELEASE_MEM never runs;
 *     A closes its queue (the kernel kills it), then everything; B
 *     allocates the same size and reads before writing: every word 0.
 *     SI_CACHE_DIRTY rounds (20).
 *
 *  5. A client killed during a GPU reset does not take the GPU from others
 *     (root: writes dev.atrium_gpu_amd_rdna2.0.recover): a child hangs a
 *     queue as in 4, the parent asks for a reset and kills the child at
 *     once, so its VM and BOs are freed while the reset runs. Then the
 *     reset must have succeeded (gpu_resets_ok up, gpu_dead 0), a client
 *     opened before it must still copy correctly, and no freed page may
 *     stay parked. SI_CACHE_RECOVER rounds (3).
 *
 * The negative control: with kenv hw.atrium_rdna2.inject=0x40 (no kernel
 * cache upkeep) 1, 2 and 4 must fail, and 3 too (the bit is withheld).
 *
 * Run as root with the client node attached (SI_DEV, default
 * /dev/atrium-gpu0). Exit 0 when all hold, 1 when one does not, 2 when it
 * could not run.
 */
#include <sys/types.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <sys/time.h>
#include <errno.h>
#include <signal.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"
#include "si_ops_gfx1036.h"

#define BIND_CODE	(ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
/* The IB starts with an 8-dword ACQUIRE_MEM; this test drops it. */
#define ACQ_DW		SIOPS10_ACQ_DW
#define IB_DW		(SIOPS10_IB_DW - ACQ_DW)

static int fd, bad;

static int
env_int(const char *name, int dflt)
{
	const char *e = getenv(name);

	return (e != NULL && atoi(e) > 0 ? atoi(e) : dflt);
}

static int
bo_alloc(uint64_t size)
{
	struct atrium_gpu_bo_alloc a;

	memset(&a, 0, sizeof(a));
	a.size = size;
	if (ioctl(fd, ATRIUM_GPU_IOC_BO_ALLOC, &a) != 0)
		return (-1);
	return ((int)a.bo_fd);
}

static int
vm_bind(int vm, int bo, uint32_t flags, uint64_t *va)
{
	struct atrium_gpu_vm_bind2 b;

	memset(&b, 0, sizeof(b));
	b.vm_fd = (uint32_t)vm;
	b.bo_fd = (uint32_t)bo;
	b.flags = flags;
	if (ioctl(fd, ATRIUM_GPU_IOC_VM_BIND2, &b) != 0)
		return (-1);
	*va = b.va;
	return (0);
}

static int
bo_xfer(int bo, void *p, size_t len, uint64_t off, int write)
{
	struct atrium_gpu_bo_xfer x;

	memset(&x, 0, sizeof(x));
	x.bo_fd = (uint32_t)bo;
	x.offset = off;
	x.len = len;
	x.user_ptr = (uint64_t)(uintptr_t)p;
	return (ioctl(fd, write ? ATRIUM_GPU_IOC_BO_WRITE :
	    ATRIUM_GPU_IOC_BO_READ, &x));
}

/* A client: a VM, a compute queue, a syncobj, the three shaders, an IB. */
struct cl {
	int vm, q, so, code, ib;
	uint64_t code_va, ib_va, value;
};

static void
cl_close(struct cl *c)
{
	int *fds[] = { &c->so, &c->ib, &c->code, &c->q, &c->vm };
	size_t i;

	for (i = 0; i < sizeof(fds) / sizeof(fds[0]); i++)
		if (*fds[i] >= 0) {
			close(*fds[i]);
			*fds[i] = -1;
		}
}

/* Shaders at code + 0 (copy) and code + 256 (fill). */
#define CODE_COPY	0u
#define CODE_FILL	256u

static int
cl_open(struct cl *c)
{
	struct atrium_gpu_vm_create v;
	struct atrium_gpu_queue_create qc;
	struct atrium_gpu_syncobj_create sc;

	memset(c, 0, sizeof(*c));
	c->vm = c->q = c->so = c->code = c->ib = -1;
	memset(&v, 0, sizeof(v));
	if (ioctl(fd, ATRIUM_GPU_IOC_VM_CREATE, &v) != 0)
		return (-1);
	c->vm = (int)v.out_fd;
	memset(&sc, 0, sizeof(sc));
	if (ioctl(fd, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
		return (-1);
	c->so = (int)sc.out_fd;
	if ((c->code = bo_alloc(4096)) < 0 || (c->ib = bo_alloc(4096)) < 0 ||
	    vm_bind(c->vm, c->code, BIND_CODE, &c->code_va) != 0 ||
	    vm_bind(c->vm, c->ib, BIND_CODE, &c->ib_va) != 0 ||
	    bo_xfer(c->code, __DECONST(void *, siops10_copy),
	    sizeof(siops10_copy), CODE_COPY, 1) != 0 ||
	    bo_xfer(c->code, __DECONST(void *, siops10_fill),
	    sizeof(siops10_fill), CODE_FILL, 1) != 0)
		return (-1);
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	if (ioctl(c->vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		return (-1);
	c->q = qc.out_queue_fd;
	return (0);
}

/* Wait for the client's syncobj to reach its value: 0 or an errno. */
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
 * One dispatch of 64 threads: dst[i] = src[i] (fill 0: copy) or `value`,
 * for i in [0, 64), with no ACQUIRE_MEM of the client's own. 0 or an errno.
 */
static int
cl_run(struct cl *c, int fill, uint64_t src, uint64_t dst, uint32_t value)
{
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;
	uint32_t ib[SIOPS10_IB_DW];
	uint64_t prm[4];
	u_int i;

	prm[0] = c->code_va + (fill ? CODE_FILL : CODE_COPY);
	prm[1] = src;
	prm[2] = dst;
	prm[3] = value;
	memcpy(ib, siops10_ib, sizeof(ib));
	for (i = 0; i < SIOPS10_NPATCH; i++)
		ib[siops10_patch[i].dw] = (uint32_t)(prm[siops10_patch[i].which] >>
		    siops10_patch[i].shift);
	if (bo_xfer(c->ib, ib + ACQ_DW, IB_DW * 4, 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = c->ib_va;
	s.blob_size = IB_DW * 4;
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

#include <stdarg.h>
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

static void
host_writes(int rounds)
{
	uint32_t in[SIOPS10_N], out[SIOPS10_N];
	uint64_t src_va, dst_va;
	struct cl c;
	int src = -1, dst = -1, r = 0, stale = 0, round, first = -1;
	u_int i, wrong;

	if (cl_open(&c) != 0 || (src = bo_alloc(4096)) < 0 ||
	    (dst = bo_alloc(4096)) < 0 ||
	    vm_bind(c.vm, src, ATRIUM_GPU_BIND_READONLY, &src_va) != 0 ||
	    vm_bind(c.vm, dst, 0, &dst_va) != 0) {
		check(0, "1 host writes reach the shader", "setup: %s",
		    strerror(errno));
		goto out;
	}
	for (round = 0; round < rounds; round++) {
		for (i = 0; i < SIOPS10_N; i++)
			in[i] = 0x10000000u + ((uint32_t)round << 8) + i;
		if (bo_xfer(src, in, sizeof(in), 0, 1) != 0) {
			r = errno;
			break;
		}
		if ((r = cl_run(&c, 0, src_va, dst_va, 0)) != 0)
			break;
		if (bo_xfer(dst, out, sizeof(out), 0, 0) != 0) {
			r = errno;
			break;
		}
		for (i = 0, wrong = 0; i < SIOPS10_N; i++)
			wrong += out[i] != in[i];
		if (wrong != 0) {
			stale++;
			if (first < 0) {
				first = round;
				printf("  round %d: %u of 64 words stale, word 0 "
				    "%#x (want %#x)\n", round, wrong, out[0],
				    in[0]);
			}
		}
	}
	check(r == 0 && stale == 0, "1 host writes reach the shader",
	    "%d rounds run of %d, %d with stale words, first %d%s%s", round,
	    rounds, stale, first, r ? ", " : "", r ? strerror(r) : "");
out:
	if (src >= 0)
		close(src);
	if (dst >= 0)
		close(dst);
	cl_close(&c);
}

static void
freed_pages(int rounds, int pages)
{
	uint32_t out[SIOPS10_N];
	uint64_t a_va, b_va, out_va, sz = (uint64_t)pages * 4096;
	struct cl a, b;
	int abo, bbo, obo = -1, r = 0, dirty = 0, round, p, first = -1;
	u_int i, wrong;
	uint32_t mark;

	if (cl_open(&b) != 0 || (obo = bo_alloc(4096)) < 0 ||
	    vm_bind(b.vm, obo, 0, &out_va) != 0) {
		check(0, "2 freed pages come back clean", "setup: %s",
		    strerror(errno));
		goto out;
	}
	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0xa5000000u | ((uint32_t)round & 0xffffffu);
		/* A: fill the start of every page, then close everything. */
		if (cl_open(&a) != 0 || (abo = bo_alloc(sz)) < 0 ||
		    vm_bind(a.vm, abo, 0, &a_va) != 0) {
			r = errno;
			cl_close(&a);
			break;
		}
		for (p = 0; p < pages && r == 0; p++)
			r = cl_run(&a, 1, 0, a_va + (uint64_t)p * 4096, mark);
		close(abo);
		cl_close(&a);
		if (r != 0)
			break;
		/* B: a fresh BO of the same size, read before any write. */
		if ((bbo = bo_alloc(sz)) < 0 ||
		    vm_bind(b.vm, bbo, ATRIUM_GPU_BIND_READONLY, &b_va) != 0) {
			r = errno;
			break;
		}
		for (p = 0; p < pages && r == 0; p++) {
			if ((r = cl_run(&b, 0, b_va + (uint64_t)p * 4096,
			    out_va, 0)) != 0 ||
			    bo_xfer(obo, out, sizeof(out), 0, 0) != 0) {
				if (r == 0)
					r = errno;
				break;
			}
			for (i = 0, wrong = 0; i < SIOPS10_N; i++)
				wrong += out[i] != 0;
			if (wrong != 0) {
				dirty++;
				if (first < 0) {
					first = round;
					printf("  round %d page %d: %u of 64 "
					    "words not 0, word 0 %#x (A wrote "
					    "%#x)\n", round, p, wrong, out[0],
					    mark);
				}
			}
		}
		{
			struct atrium_gpu_vm_unbind u;

			memset(&u, 0, sizeof(u));
			u.vm_fd = (uint32_t)b.vm;
			u.bo_fd = (uint32_t)bbo;
			if (ioctl(fd, ATRIUM_GPU_IOC_VM_UNBIND, &u) != 0 &&
			    r == 0)
				r = errno;
		}
		close(bbo);
	}
	check(r == 0 && dirty == 0, "2 freed pages come back clean",
	    "%d rounds of %d x %d pages, %d pages read not 0, first round "
	    "%d%s%s", round, rounds, pages, dirty, first, r ? ", " : "",
	    r ? strerror(r) : "");
out:
	if (obo >= 0)
		close(obo);
	cl_close(&b);
}

#define WAIT_REG_MEM	0x3c
/*
 * A's hung IB: one fill (cl_run's, without its ACQUIRE_MEM) at the start
 * of each of `pages` pages from `dst`, then WAIT_REG_MEM until the word at
 * `never` equals 0xdeadbeef, which no one writes. Submitted without
 * waiting.
 */
static int
cl_hang(struct cl *c, uint64_t dst, int pages, uint32_t value,
    uint64_t never)
{
	struct atrium_gpu_queue_submit s;
	static uint32_t ib[1024];
	uint64_t prm[4];
	u_int i, n = 0;
	int p;

	if ((size_t)pages * IB_DW + 7 > sizeof(ib) / 4)
		return (E2BIG);
	for (p = 0; p < pages; p++) {
		prm[0] = c->code_va + CODE_FILL;
		prm[1] = 0;
		prm[2] = dst + (uint64_t)p * 4096;
		prm[3] = value;
		memcpy(ib + n, siops10_ib + ACQ_DW, IB_DW * 4);
		for (i = 0; i < SIOPS10_NPATCH; i++)
			ib[n + siops10_patch[i].dw - ACQ_DW] = (uint32_t)(prm[
			    siops10_patch[i].which] >> siops10_patch[i].shift);
		n += IB_DW;
	}
	ib[n++] = (3u << 30) | (5u << 16) | (WAIT_REG_MEM << 8);
	ib[n++] = 3u | (1u << 4);		/* equal, memory */
	ib[n++] = (uint32_t)never;
	ib[n++] = (uint32_t)(never >> 32);
	ib[n++] = 0xdeadbeefu;
	ib[n++] = 0xffffffffu;
	ib[n++] = 4;				/* poll interval */
	if (bo_xfer(c->ib, ib, n * 4, 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	s.struct_size = sizeof(s);
	s.blob_va = c->ib_va;
	s.blob_size = (uint64_t)n * 4;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (0);
}

static void
dirty_lines(int rounds, int pages)
{
	uint32_t out[SIOPS10_N];
	uint64_t a_va, b_va, out_va, sz = (uint64_t)pages * 4096;
	struct cl a, b;
	int abo, bbo, obo = -1, r = 0, dirty = 0, round, p, first = -1;
	u_int i, wrong;
	uint32_t mark;

	if (cl_open(&b) != 0 || (obo = bo_alloc(4096)) < 0 ||
	    vm_bind(b.vm, obo, 0, &out_va) != 0) {
		check(0, "4 a killed queue's dirty lines stay away", "setup: %s",
		    strerror(errno));
		goto out;
	}
	for (round = 0; round < rounds && r == 0; round++) {
		mark = 0xd1000000u | ((uint32_t)round & 0xffffffu);
		if (cl_open(&a) != 0 || (abo = bo_alloc(sz)) < 0 ||
		    vm_bind(a.vm, abo, 0, &a_va) != 0) {
			r = errno;
			cl_close(&a);
			break;
		}
		/* Page 0's last word is the one the wait watches. */
		r = cl_hang(&a, a_va, pages, mark, a_va + 4092);
		usleep(50000);		/* the fills land in GL2; the wait spins */
		close(a.q);		/* the kernel kills the hung queue */
		a.q = -1;
		close(abo);
		cl_close(&a);
		if (r != 0)
			break;
		if ((bbo = bo_alloc(sz)) < 0 ||
		    vm_bind(b.vm, bbo, ATRIUM_GPU_BIND_READONLY, &b_va) != 0) {
			r = errno;
			break;
		}
		for (p = 0; p < pages && r == 0; p++) {
			if ((r = cl_run(&b, 0, b_va + (uint64_t)p * 4096,
			    out_va, 0)) != 0 ||
			    bo_xfer(obo, out, sizeof(out), 0, 0) != 0) {
				if (r == 0)
					r = errno;
				break;
			}
			for (i = 0, wrong = 0; i < SIOPS10_N; i++)
				wrong += out[i] != 0;
			if (wrong != 0) {
				dirty++;
				if (first < 0) {
					first = round;
					printf("  round %d page %d: %u of 64 "
					    "words not 0, word 0 %#x (A wrote "
					    "%#x)\n", round, p, wrong, out[0],
					    mark);
				}
			}
		}
		{
			struct atrium_gpu_vm_unbind u;

			memset(&u, 0, sizeof(u));
			u.vm_fd = (uint32_t)b.vm;
			u.bo_fd = (uint32_t)bbo;
			if (ioctl(fd, ATRIUM_GPU_IOC_VM_UNBIND, &u) != 0 &&
			    r == 0)
				r = errno;
		}
		close(bbo);
	}
	check(r == 0 && dirty == 0, "4 a killed queue's dirty lines stay away",
	    "%d rounds of %d x %d pages, %d pages read not 0, first round "
	    "%d%s%s", round, rounds, pages, dirty, first, r ? ", " : "",
	    r ? strerror(r) : "");
out:
	if (obo >= 0)
		close(obo);
	cl_close(&b);
}

#define SYSCTL_PFX	"dev.atrium_gpu_amd_rdna2.0."

static long
sysctl_num(const char *leaf)
{
	char name[96];
	uint64_t v = 0;
	size_t len = sizeof(v);

	snprintf(name, sizeof(name), SYSCTL_PFX "%s", leaf);
	if (sysctlbyname(name, &v, &len, NULL, 0) != 0)
		return (-1);
	if (len == 1)
		return (*(uint8_t *)&v);
	if (len == 4)
		return (*(uint32_t *)&v);
	return ((long)v);
}

/* The child of 5: hang a queue over a fresh BO, say so, wait to be killed. */
static void __attribute__((noreturn))
hang_child(int wfd)
{
	struct cl a;
	uint64_t va;
	int bo;
	char ok = 1;

	if (cl_open(&a) != 0 || (bo = bo_alloc(16 * 4096)) < 0 ||
	    vm_bind(a.vm, bo, 0, &va) != 0 ||
	    cl_hang(&a, va, 16, 0xc1d00000u, va + 4092) != 0)
		ok = 0;
	(void)write(wfd, &ok, 1);
	for (;;)
		pause();
}

static void
reset_exit(int rounds)
{
	uint32_t in[SIOPS10_N], out[SIOPS10_N];
	uint64_t src_va, dst_va;
	struct cl b;
	int src = -1, dst = -1, round, pfd[2], one = 1, st, ms;
	long ok0, ok1, dead, parked = -1;
	const char *why = NULL;
	pid_t pid;
	char ok;
	u_int i, wrong;

	if (cl_open(&b) != 0 || (src = bo_alloc(4096)) < 0 ||
	    (dst = bo_alloc(4096)) < 0 ||
	    vm_bind(b.vm, src, ATRIUM_GPU_BIND_READONLY, &src_va) != 0 ||
	    vm_bind(b.vm, dst, 0, &dst_va) != 0) {
		check(0, "5 a client killed in a reset leaves the GPU up",
		    "setup: %s", strerror(errno));
		goto out;
	}
	for (round = 0; round < rounds && why == NULL; round++) {
		if ((ok0 = sysctl_num("gpu_resets_ok")) < 0) {
			why = "no gpu_resets_ok sysctl (old module?)";
			break;
		}
		if (pipe(pfd) != 0 || (pid = fork()) < 0) {
			why = strerror(errno);
			break;
		}
		if (pid == 0) {
			close(pfd[0]);
			hang_child(pfd[1]);
		}
		close(pfd[1]);
		if (read(pfd[0], &ok, 1) != 1 || !ok) {
			kill(pid, SIGKILL);
			waitpid(pid, &st, 0);
			close(pfd[0]);
			why = "the child could not hang a queue";
			break;
		}
		close(pfd[0]);
		usleep(20000);
		if (sysctlbyname(SYSCTL_PFX "recover", NULL, NULL, &one,
		    sizeof(one)) != 0) {
			kill(pid, SIGKILL);
			waitpid(pid, &st, 0);
			why = "writing recover failed (not root?)";
			break;
		}
		kill(pid, SIGKILL);		/* its frees race the reset */
		waitpid(pid, &st, 0);
		for (ms = 0; ms < 15000; ms += 50) {
			ok1 = sysctl_num("gpu_resets_ok");
			dead = sysctl_num("gpu_dead");
			if (ok1 != ok0 || dead != 0)
				break;
			usleep(50000);
		}
		if (dead != 0) {
			why = "the device was given up";
			break;
		}
		if (ok1 == ok0) {
			why = "no successful reset within 15 s";
			break;
		}
		for (i = 0; i < SIOPS10_N; i++)
			in[i] = 0x50000000u + ((uint32_t)round << 8) + i;
		if (bo_xfer(src, in, sizeof(in), 0, 1) != 0 ||
		    cl_run(&b, 0, src_va, dst_va, 0) != 0 ||
		    bo_xfer(dst, out, sizeof(out), 0, 0) != 0) {
			why = "the surviving client's copy failed";
			break;
		}
		for (i = 0, wrong = 0; i < SIOPS10_N; i++)
			wrong += out[i] != in[i];
		if (wrong != 0) {
			printf("  round %d: %u of 64 words wrong after the "
			    "reset\n", round, wrong);
			why = "the surviving client's copy was wrong";
			break;
		}
		for (ms = 0; ms < 2000; ms += 50) {
			if ((parked = sysctl_num("gl2_parked_pages")) == 0)
				break;
			usleep(50000);
		}
		if (parked != 0) {
			why = "freed pages stayed parked";
			break;
		}
	}
	check(why == NULL, "5 a client killed in a reset leaves the GPU up",
	    "%d rounds of %d, parked %ld%s%s", round, rounds, parked,
	    why ? ": " : "", why ? why : "");
out:
	if (src >= 0)
		close(src);
	if (dst >= 0)
		close(dst);
	cl_close(&b);
}

static void
features(void)
{
	uint8_t buf[512];
	struct atrium_gpu_caps_query cq;
	uint32_t f = 0;
	size_t off;

	memset(&cq, 0, sizeof(cq));
	cq.caps_ptr = (uintptr_t)buf;
	cq.caps_size = sizeof(buf);
	if (ioctl(fd, ATRIUM_GPU_IOC_QUERY_CAPS, &cq) == 0 &&
	    cq.caps_size <= sizeof(buf))
		for (off = 0; off + sizeof(struct atrium_gpu_cap_record) <=
		    cq.caps_size; ) {
			const struct atrium_gpu_cap_record *rec =
			    (const struct atrium_gpu_cap_record *)(buf + off);

			if (off + sizeof(*rec) + rec->cap_size > cq.caps_size)
				break;
			if (rec->cap_id == ATRIUM_GPU_CAP_FEATURES_V1 &&
			    rec->cap_size >= 4)
				memcpy(&f, buf + off + sizeof(*rec), 4);
			off += (sizeof(*rec) + rec->cap_size + 3u) & ~3u;
		}
	check((f & ATRIUM_GPU_FEAT_CACHE_ISOLATED) != 0,
	    "3 FEATURES_V1 has CACHE_ISOLATED", "features %#x", f);
}

int
main(void)
{
	const char *dev = getenv("SI_DEV") != NULL ? getenv("SI_DEV") :
	    "/dev/atrium-gpu0";

	setvbuf(stdout, NULL, _IOLBF, 0);
	if ((fd = open(dev, O_RDWR)) < 0) {
		printf("SKIP: open %s: %s\n", dev, strerror(errno));
		return (2);
	}
	host_writes(env_int("SI_CACHE_ROUNDS", 1000));
	freed_pages(env_int("SI_CACHE_FREES", 300), env_int("SI_CACHE_PAGES",
	    16));
	features();
	dirty_lines(env_int("SI_CACHE_DIRTY", 20), env_int("SI_CACHE_PAGES",
	    16));
	reset_exit(env_int("SI_CACHE_RECOVER", 3));
	printf("si_cache: %s\n", bad ? "FAIL" : "PASS");
	return (bad);
}
