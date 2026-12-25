/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_map_speed — whether a CPU mapping of a BO through its map fd
 * (BO_EXPORT_MAP) is coherent with the GPU both ways with no flush or
 * invalidate of the client's own, and what it costs to read and write
 * 8 MiB through it next to the other paths. It decides the memory type a
 * direct host mapping can offer (docs/spec/atrium-gpu-bo-export.md).
 *
 *  1. GPU writes, CPU reads: each round the CPU first reads (so caches)
 *     the start of SI_MAP_PAGES (4) pages of an 8 MiB exportable BO through
 *     its map fd, the GPU fills them with a new value, and after the fence
 *     the CPU reads them again through the same mapping: every word must
 *     be new. SI_MAP_ROUNDS (1000) rounds.
 *  2. CPU writes, GPU reads: each round the CPU writes a new pattern into
 *     those pages through the mapping (the GPU read the old one last round,
 *     so its caches may hold it), a shader copies each page's start into
 *     another BO, and BO_READ must return the new pattern. 1000 rounds.
 *  3. Timing, 8 MiB, SI_MAP_RUNS (3) runs, the arms alternated and the CPU
 *     caches pushed out (a 64 MiB sweep) before each: a read through the
 *     map fd, through an mmap of the BO fd, BO_READ, a write through the
 *     map fd, a malloc-to-malloc copy, and the bytes through a socketpair
 *     to a child (the size of the socket leg of today's copy path; the
 *     real path is split by loader_map_readback_prof with
 *     ATRIUM_VK_PULL_PROF=1). Medians and the spread, in MB/s.
 *  4. The memory type the mapping behaves as: the map read against the
 *     malloc copy (cached reads run at a large fraction of it, uncached
 *     and write-combined ones at a small one), and the guest's PAT MSR
 *     when cpuctl(4) can read it. The guest's page attribute is what
 *     the pager inserts; a hypervisor may still force another type in its
 *     own tables, which only the timing shows.
 *
 * Run as root on the client node (SI_DEV, default /dev/atrium-gpu0).
 * Exit 0 when 1 and 2 hold, 1 when one does not, 2 when it could not run.
 */
#include <sys/types.h>
#include <sys/cpuctl.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"
#include "si_ops_gfx1036.h"

#define BIND_CODE	(ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
#define BO_BYTES	(8u << 20)
#define PAGE_STRIDE	(BO_BYTES / 16)
#define SWEEP_BYTES	(64u << 20)
#define MAX_RUNS	15

static int fd, bad;

static int
env_int(const char *name, int dflt)
{
	const char *e = getenv(name);

	return (e != NULL && atoi(e) > 0 ? atoi(e) : dflt);
}

static int
bo_alloc(uint64_t size, uint32_t flags)
{
	struct atrium_gpu_bo_alloc a;

	memset(&a, 0, sizeof(a));
	a.size = size;
	a.flags = flags;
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

/* A VM, a compute queue, a syncobj, the copy and fill shaders, an IB. */
static int vm = -1, q = -1, so = -1, code = -1, ib = -1;
static uint64_t code_va, ib_va, so_value;

#define CODE_COPY	0u
#define CODE_FILL	256u

static int
open_client(void)
{
	struct atrium_gpu_vm_create v;
	struct atrium_gpu_queue_create qc;
	struct atrium_gpu_syncobj_create sc;

	memset(&v, 0, sizeof(v));
	if (ioctl(fd, ATRIUM_GPU_IOC_VM_CREATE, &v) != 0)
		return (-1);
	vm = (int)v.out_fd;
	memset(&sc, 0, sizeof(sc));
	if (ioctl(fd, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
		return (-1);
	so = (int)sc.out_fd;
	if ((code = bo_alloc(4096, 0)) < 0 || (ib = bo_alloc(4096, 0)) < 0 ||
	    vm_bind(vm, code, BIND_CODE, &code_va) != 0 ||
	    vm_bind(vm, ib, BIND_CODE, &ib_va) != 0 ||
	    bo_xfer(code, __DECONST(void *, siops10_copy),
	    sizeof(siops10_copy), CODE_COPY, 1) != 0 ||
	    bo_xfer(code, __DECONST(void *, siops10_fill),
	    sizeof(siops10_fill), CODE_FILL, 1) != 0)
		return (-1);
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	if (ioctl(vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		return (-1);
	q = qc.out_queue_fd;
	return (0);
}

static int
wait_so(int ms)
{
	struct kevent kev;
	struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
	int kq, n, r;

	if ((kq = kqueue()) < 0)
		return (errno);
	EV_SET(&kev, so, EVFILT_READ, EV_ADD, 0, (intptr_t)so_value, NULL);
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
 * One dispatch of 64 threads, the IB whole (its ACQUIRE_MEM included, as
 * a careful client's): dst[i] = src[i] (copy) or `value` (fill), i < 64.
 */
static int
run(int fill, uint64_t src, uint64_t dst, uint32_t value)
{
	struct atrium_gpu_queue_submit s;
	struct atrium_gpu_syncobj_point pt;
	uint32_t w[SIOPS10_IB_DW];
	uint64_t prm[4];
	u_int i;

	prm[0] = code_va + (fill ? CODE_FILL : CODE_COPY);
	prm[1] = src;
	prm[2] = dst;
	prm[3] = value;
	memcpy(w, siops10_ib, sizeof(w));
	for (i = 0; i < SIOPS10_NPATCH; i++)
		w[siops10_patch[i].dw] = (uint32_t)(prm[siops10_patch[i].which] >>
		    siops10_patch[i].shift);
	if (bo_xfer(ib, w, sizeof(w), 0, 1) != 0)
		return (errno);
	memset(&s, 0, sizeof(s));
	memset(&pt, 0, sizeof(pt));
	s.struct_size = sizeof(s);
	s.blob_va = ib_va;
	s.blob_size = sizeof(w);
	pt.syncobj_fd = so;
	pt.value = ++so_value;
	s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) != 0)
		return (errno);
	return (wait_so(5000));
}

static void
result(int ok, const char *what, int r, int rounds, int done, int stale,
    int first)
{
	printf("%s: %s (%d rounds run of %d, %d with stale words, first %d%s%s)\n",
	    ok ? "PASS" : "FAIL", what, done, rounds, stale, first,
	    r ? ", " : "", r ? strerror(r) : "");
	bad |= !ok;
}

static volatile uint32_t *
page(volatile uint32_t *base, int p)
{
	return (base + (size_t)p * (PAGE_STRIDE / 4));
}

/* 1: the GPU writes pages the CPU has cached; the CPU must see the writes. */
static void
gpu_to_cpu(volatile uint32_t *m, uint64_t va, int rounds, int pages)
{
	int round, p, r = 0, stale = 0, first = -1;
	uint32_t want, sink = 0;
	u_int i, wrong;

	for (round = 0; round < rounds && r == 0; round++) {
		for (p = 0; p < pages; p++)
			for (i = 0; i < SIOPS10_N; i++)
				sink += page(m, p)[i];
		for (p = 0; p < pages && r == 0; p++)
			r = run(1, 0, va + (uint64_t)p * PAGE_STRIDE,
			    0x6c000000u | ((uint32_t)round << 4) | (uint32_t)p);
		if (r != 0)
			break;
		for (p = 0, wrong = 0; p < pages; p++) {
			want = 0x6c000000u | ((uint32_t)round << 4) | (uint32_t)p;
			for (i = 0; i < SIOPS10_N; i++)
				wrong += page(m, p)[i] != want;
		}
		if (wrong != 0) {
			stale++;
			if (first < 0) {
				first = round;
				printf("  round %d: %u words stale, page 0 word 0 "
				    "%#x\n", round, wrong, page(m, 0)[0]);
			}
		}
	}
	(void)sink;
	result(r == 0 && stale == 0, "1 GPU writes reach a cached CPU mapping",
	    r, rounds, round, stale, first);
}

/* 2: the CPU writes through the mapping; the GPU must read the new bytes. */
static void
cpu_to_gpu(volatile uint32_t *m, uint64_t va, int rounds, int pages)
{
	uint32_t out[SIOPS10_N], want;
	uint64_t out_va;
	int obo, round, p, r = 0, stale = 0, first = -1;
	u_int i, wrong;

	if ((obo = bo_alloc(4096, 0)) < 0 || vm_bind(vm, obo, 0, &out_va) != 0) {
		printf("FAIL: 2 setup: %s\n", strerror(errno));
		bad = 1;
		return;
	}
	for (round = 0; round < rounds && r == 0; round++) {
		for (p = 0; p < pages; p++)
			for (i = 0; i < SIOPS10_N; i++)
				page(m, p)[i] = 0x93000000u |
				    ((uint32_t)round << 12) | ((uint32_t)p << 6) | i;
		for (p = 0, wrong = 0; p < pages && r == 0; p++) {
			if ((r = run(0, va + (uint64_t)p * PAGE_STRIDE, out_va,
			    0)) != 0)
				break;
			if (bo_xfer(obo, out, sizeof(out), 0, 0) != 0) {
				r = errno;
				break;
			}
			for (i = 0; i < SIOPS10_N; i++) {
				want = 0x93000000u | ((uint32_t)round << 12) |
				    ((uint32_t)p << 6) | i;
				wrong += out[i] != want;
			}
		}
		if (wrong != 0) {
			stale++;
			if (first < 0) {
				first = round;
				printf("  round %d: %u words stale, word 0 %#x\n",
				    round, wrong, out[0]);
			}
		}
	}
	result(r == 0 && stale == 0, "2 CPU writes through the mapping reach "
	    "the GPU", r, rounds, round, stale, first);
	close(obo);
}

static double
now_us(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (ts.tv_sec * 1e6 + ts.tv_nsec / 1e3);
}

static uint8_t *sweep;

/* Push the measured bytes out of the CPU's caches. */
static void
evict(void)
{
	size_t i;

	for (i = 0; i < SWEEP_BYTES; i += 64)
		sweep[i]++;
}

/* The bytes through a socketpair to a child that reads them all. */
static double
socket_leg(const uint8_t *src, uint8_t *dst)
{
	int sv[2], st;
	pid_t pid;
	size_t off;
	ssize_t n;
	double t;

	if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0)
		return (-1);
	if ((pid = fork()) == 0) {
		close(sv[0]);
		for (off = 0; off < BO_BYTES; off += (size_t)n)
			if ((n = read(sv[1], dst + off, BO_BYTES - off)) <= 0)
				_exit(1);
		(void)write(sv[1], "k", 1);
		_exit(0);
	}
	close(sv[1]);
	t = now_us();
	for (off = 0; off < BO_BYTES; off += (size_t)n)
		if ((n = write(sv[0], src + off, BO_BYTES - off)) <= 0)
			break;
	{
		char k;

		(void)read(sv[0], &k, 1);
	}
	t = now_us() - t;
	close(sv[0]);
	waitpid(pid, &st, 0);
	return (off == BO_BYTES && WIFEXITED(st) && WEXITSTATUS(st) == 0 ?
	    t : -1);
}

static int
cmp_d(const void *a, const void *b)
{
	double x = *(const double *)a, y = *(const double *)b;

	return (x < y ? -1 : x > y);
}

enum { A_MAP_RD, A_BO_RD, A_IOCTL_RD, A_MAP_WR, A_MALLOC, A_SOCKET, A_N };
static const char *arm_name[A_N] = {
	"read through the map fd", "read through the BO fd's mmap",
	"BO_READ ioctl", "write through the map fd", "malloc to malloc copy",
	"socketpair to a child",
};

static void
timing(int bo, uint8_t *m, uint8_t *mb, int runs)
{
	double us[A_N][MAX_RUNS], med[A_N];
	uint8_t *a = malloc(BO_BYTES), *b = malloc(BO_BYTES);
	int run_i, arm, k, failed = 0;
	double t;

	if (a == NULL || b == NULL || sweep == NULL) {
		printf("FAIL: 3 timing: no memory\n");
		bad = 1;
		return;
	}
	memset(a, 0x3c, BO_BYTES);
	memset(b, 0, BO_BYTES);
	for (run_i = 0; run_i < runs; run_i++) {
		/* Each run starts at another arm, so no arm always goes first. */
		for (k = 0; k < A_N; k++) {
			arm = (k + run_i) % A_N;
			evict();
			t = now_us();
			switch (arm) {
			case A_MAP_RD:
				memcpy(a, m, BO_BYTES);
				break;
			case A_BO_RD:
				if (mb != NULL)
					memcpy(a, mb, BO_BYTES);
				break;
			case A_IOCTL_RD:
				if (bo_xfer(bo, a, BO_BYTES, 0, 0) != 0)
					failed = 1;
				break;
			case A_MAP_WR:
				memcpy(m, b, BO_BYTES);
				break;
			case A_MALLOC:
				memcpy(b, a, BO_BYTES);
				break;
			case A_SOCKET:
				t = now_us() - socket_leg(a, b);
				break;
			}
			us[arm][run_i] = now_us() - t;
			if ((arm == A_BO_RD && mb == NULL) ||
			    (arm == A_IOCTL_RD && failed))
				us[arm][run_i] = -1;
		}
	}
	for (arm = 0; arm < A_N; arm++) {
		qsort(us[arm], runs, sizeof(double), cmp_d);
		med[arm] = us[arm][runs / 2];
		if (us[arm][0] < 0) {
			printf("  %-30s not measured\n", arm_name[arm]);
			continue;
		}
		printf("  %-30s median %8.0f us (%6.0f MB/s), %0.f..%0.f us\n",
		    arm_name[arm], med[arm], BO_BYTES / med[arm], us[arm][0],
		    us[arm][runs - 1]);
	}
	if (med[A_MALLOC] > 0 && med[A_MAP_RD] > 0) {
		double f = med[A_MALLOC] / med[A_MAP_RD];

		printf("  4 the map fd reads at %.0f%% of a malloc copy: it "
		    "behaves as %s\n", f * 100, f >= 0.3 ? "cached (WB)" :
		    "uncached or write-combined");
	}
	free(a);
	free(b);
}

static void
pat(void)
{
	cpuctl_msr_args_t a = { .msr = 0x277 };
	int c = open("/dev/cpuctl0", O_RDONLY);

	if (c < 0 || ioctl(c, CPUCTL_RDMSR, &a) != 0) {
		printf("  4 IA32_PAT: not readable (%s; kldload cpuctl)\n",
		    strerror(errno));
	} else {
		printf("  4 IA32_PAT %#018jx: entries", (uintmax_t)a.data);
		for (int i = 0; i < 8; i++)
			printf(" %d=%s", i, (const char *[]){ "UC", "WC", "?",
			    "?", "WT", "WP", "WB", "UC-" }[(a.data >> (i * 8)) & 7]);
		printf(" (WB is FreeBSD's default page attribute)\n");
	}
	if (c >= 0)
		close(c);
}

int
main(void)
{
	const char *dev = getenv("SI_DEV") != NULL ? getenv("SI_DEV") :
	    "/dev/atrium-gpu0";
	struct atrium_gpu_bo_export_map em = { .struct_size = sizeof(em) };
	int bo, rounds = env_int("SI_MAP_ROUNDS", 1000);
	int pages = env_int("SI_MAP_PAGES", 4), runs = env_int("SI_MAP_RUNS", 3);
	uint8_t *m, *mb;
	uint64_t va;

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (pages > 16)
		pages = 16;
	if (runs > MAX_RUNS)
		runs = MAX_RUNS;
	if ((fd = open(dev, O_RDWR)) < 0) {
		printf("SKIP: open %s: %s\n", dev, strerror(errno));
		return (2);
	}
	if (open_client() != 0 ||
	    (bo = bo_alloc(BO_BYTES, ATRIUM_GPU_BO_EXPORTABLE)) < 0 ||
	    vm_bind(vm, bo, 0, &va) != 0 ||
	    ioctl(bo, ATRIUM_GPU_IOC_BO_EXPORT_MAP, &em) != 0) {
		printf("SKIP: setup: %s\n", strerror(errno));
		return (2);
	}
	m = mmap(NULL, BO_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED,
	    em.out_map_fd, 0);
	if (m == MAP_FAILED) {
		printf("SKIP: mmap of the map fd: %s\n", strerror(errno));
		return (2);
	}
	mb = mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED, bo, 0);
	if (mb == MAP_FAILED) {
		printf("  the BO fd's mmap: %s\n", strerror(errno));
		mb = NULL;
	}
	sweep = malloc(SWEEP_BYTES);
	if (sweep != NULL)
		memset(sweep, 1, SWEEP_BYTES);
	gpu_to_cpu((volatile uint32_t *)m, va, rounds, pages);
	cpu_to_gpu((volatile uint32_t *)m, va, rounds, pages);
	printf("3 timing, 8 MiB, %d runs each:\n", runs);
	timing(bo, m, mb, runs);
	pat();
	printf("si_map_speed: %s\n", bad ? "FAIL" : "PASS");
	return (bad);
}
