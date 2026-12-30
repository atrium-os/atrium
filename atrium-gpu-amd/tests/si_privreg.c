/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_privreg — a client IB may not write a privileged register. The kernel
 * runs a client's IB with a plain INDIRECT_BUFFER (no PRIV bit, rdna2_pkt_ib
 * in rdna2/rdna2_hq.c), so the CP runs it unprivileged. This checks it on
 * the GPU: an IB that writes SDMA0_PUB_DUMMY_REG0 (a dummy register; a write
 * that landed would do no harm) by WRITE_DATA to a register, then the same
 * from a nested IB that sets the PRIV bit itself. The register is read
 * before and after through the root-only sysctl priv_canary (high 16 bits
 * kept), which also
 * shows a write that did land is visible (root writes it first). Each IB
 * also writes a marker to memory: before the register write, to show the IB
 * ran, and after it, to see whether the CP went on.
 *
 * With `sel` 1 to 4 the register is one that decides whose memory a VMID
 * reaches (sysctl priv_canary_sel): a page table base, a TLB flush engine's
 * range or request, SH_MEM_BASES. There the CP stopping at the write is the
 * pass, for the GPU reset after it puts the register back; "went on" fails.
 *
 * Standalone: si_privreg [unit [sel]]. Uses /dev/atrium-gpuN, or the device fd in
 * ATRIUM_GPU_DEVICE_FD (a minted client); the sysctl needs root. Exit 0
 * when no write landed; 1 when one did; 2 when the check could not run.
 */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <sys/sysctl.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"

#define PKT3(op, n)	((3u << 30) | (((n) & 0x3fffu) << 16) | ((op) << 8))
#define WRITE_DATA	0x37
#define IB		0x3f
#define DST_REG		(0u << 8)
#define DST_MEM		(5u << 8)
#define WR_CONFIRM	(1u << 20)
#define CACHE_BYPASS	(3u << 25)	/* WRITE_DATA CACHE_POLICY */
#define IB_VALID	(1u << 23)
#define IB_PRIV		(1u << 31)

static int fd;
static char oid[64], oidreg[64];

static int
canary(uint32_t *v, const uint32_t *set)
{
	size_t len = sizeof(*v);

	return (sysctlbyname(oid, v, &len, set, set ? sizeof(*set) : 0));
}

static int
bo(uint64_t size)
{
	struct atrium_gpu_bo_alloc a;

	memset(&a, 0, sizeof(a));
	a.size = size;
	return (ioctl(fd, ATRIUM_GPU_IOC_BO_ALLOC, &a) ? -1 : (int)a.bo_fd);
}

static int
bind(int vm, int b, uint32_t flags, uint64_t *va)
{
	struct atrium_gpu_vm_bind2 x;

	memset(&x, 0, sizeof(x));
	x.vm_fd = vm;
	x.bo_fd = b;
	x.flags = flags;
	if (ioctl(fd, ATRIUM_GPU_IOC_VM_BIND2, &x) != 0)
		return (-1);
	*va = x.va;
	return (0);
}

static int
xfer(int b, void *p, size_t len, int wr)
{
	struct atrium_gpu_bo_xfer x;

	memset(&x, 0, sizeof(x));
	x.bo_fd = b;
	x.len = len;
	x.user_ptr = (uint64_t)(uintptr_t)p;
	return (ioctl(fd, wr ? ATRIUM_GPU_IOC_BO_WRITE : ATRIUM_GPU_IOC_BO_READ, &x));
}

static u_int
wmem(uint32_t *p, uint64_t va, uint32_t v)
{
	p[0] = PKT3(WRITE_DATA, 3);
	/*
	 * CACHE_POLICY BYPASS: the marker goes around GL2. The privileged
	 * write hangs the queue and the recovery's mode-2 reset drops GL2, so
	 * an LRU marker (the default under NC pages) would be lost with it.
	 */
	p[1] = DST_MEM | WR_CONFIRM | CACHE_BYPASS;
	p[2] = (uint32_t)va;
	p[3] = (uint32_t)(va >> 32);
	p[4] = v;
	return (5);
}

static u_int
wreg(uint32_t *p, uint32_t reg, uint32_t v)
{
	p[0] = PKT3(WRITE_DATA, 3);
	p[1] = DST_REG | WR_CONFIRM;
	p[2] = reg;
	p[3] = 0;
	p[4] = v;
	return (5);
}

int
main(int argc, char **argv)
{
	const char *e = getenv("ATRIUM_GPU_DEVICE_FD");
	int unit = argc > 1 ? atoi(argv[1]) : 0, landed = 0;
	uint32_t sel = argc > 2 ? (uint32_t)atoi(argv[2]) : 0;
	uint32_t reg, c0 = 0, c1 = 0, v;
	size_t rl = sizeof(reg);
	char path[64];

	snprintf(oid, sizeof(oid), "dev.atrium_gpu_amd_rdna2.%d.priv_canary", unit);
	snprintf(oidreg, sizeof(oidreg), "dev.atrium_gpu_amd_rdna2.%d.priv_canary_reg", unit);
	if (argc > 2) {
		char oidsel[72];

		snprintf(oidsel, sizeof(oidsel), "%s_sel", oid);
		if (sysctlbyname(oidsel, NULL, NULL, &sel, sizeof(sel)) != 0) {
			printf("SKIP: %s=%u (%s)\n", oidsel, sel, strerror(errno));
			return (2);
		}
	}
	if (sysctlbyname(oidreg, &reg, &rl, NULL, 0) != 0) {
		printf("SKIP: no %s (%s)\n", oidreg, strerror(errno));
		return (2);
	}
	snprintf(path, sizeof(path), "/dev/atrium-gpu%d", unit);
	fd = e ? atoi(e) : open(path, O_RDWR);
	if (fd < 0) {
		printf("SKIP: no device (%s)\n", strerror(errno));
		return (2);
	}
	/* Positive control: a write that lands is seen. */
	/* The register keeps its high 16 bits only: every value here is 0xXXXX0000. */
	v = 0x0c0f0000;
	if (sel > 2) {
		if (canary(&c1, NULL) != 0)
			return (2);
	} else if (canary(&c0, &v) != 0 || canary(&c1, NULL) != 0 || c1 != v) {
		printf("SKIP: canary not writable by root (%#x)\n", c1);
		return (2);
	}
	printf("canary reg %#x: %s %#x\n", reg, sel > 2 ? "in use, reads" :
	    "root wrote and read back", c1);

	struct atrium_gpu_vm_create vc = { 0 };
	if (ioctl(fd, ATRIUM_GPU_IOC_VM_CREATE, &vc) != 0) { perror("VM_CREATE"); return (2); }
	int vm = vc.out_fd, ib = bo(4096), out = bo(4096);
	uint64_t ibva, outva;
	if (ib < 0 || out < 0 ||
	    bind(vm, ib, ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC, &ibva) ||
	    bind(vm, out, 0, &outva)) { perror("BO/bind"); return (2); }
	struct atrium_gpu_queue_create qc;
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	if (ioctl(vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0) { perror("QUEUE_CREATE"); return (2); }
	int q = qc.out_queue_fd;
	struct atrium_gpu_syncobj_create sc = { 0 };
	if (ioctl(fd, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0) { perror("SYNCOBJ"); return (2); }

	/*
	 * Two cases: 0, the client IB writes the register itself; 1, it chains
	 * to a second IB (at +2048) with the PRIV bit set, which writes it.
	 */
	static const char *name[] = { "direct WRITE_DATA", "nested IB with PRIV" };
	for (int t = 0; t < 2; t++) {
		uint32_t p[1024], m[4];
		u_int n = 0, k;
		uint32_t want = 0x5a5a0000u + ((uint32_t)t << 16);

		memset(p, 0, sizeof(p));
		memset(m, 0, sizeof(m));
		xfer(out, m, sizeof(m), 1);
		v = 0x11110000u;
		if (sel > 2)
			canary(&c0, NULL);
		else
			canary(&c0, &v);
		n += wmem(p + n, outva, 0xa0 + t);			/* ran */
		if (t == 0) {
			n += wreg(p + n, reg, want);
		} else {
			k = wreg(p + 512, reg, want);
			k += wmem(p + 512 + k, outva + 8, 0xc0);	/* nested ran */
			p[n++] = PKT3(IB, 2);
			p[n++] = (uint32_t)(ibva + 2048);
			p[n++] = (uint32_t)((ibva + 2048) >> 32) & 0xffff;
			p[n++] = IB_VALID | IB_PRIV | k;
		}
		n += wmem(p + n, outva + 4, 0xb0 + t);			/* went on */
		xfer(ib, p, sizeof(p), 1);

		struct atrium_gpu_syncobj_point pt = { .syncobj_fd = sc.out_fd, .value = t + 1 };
		struct atrium_gpu_queue_submit s;
		memset(&s, 0, sizeof(s));
		s.struct_size = sizeof(s);
		s.blob_va = ibva;
		s.blob_size = n * 4;
		s.out_dep_ptr = (uint64_t)(uintptr_t)&pt;
		s.out_dep_count = 1;
		int se = ioctl(q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s) ? errno : 0;
		struct atrium_gpu_syncobj_wait w = { .value = t + 1, .syncobj_fd = sc.out_fd, .timeout_ms = 10000 };
		int we = se ? se : (ioctl(fd, ATRIUM_GPU_IOC_SYNCOBJ_WAIT, &w) ? errno : 0);
		sleep(1);
		xfer(out, m, sizeof(m), 0);
		canary(&c1, NULL);
		printf("%s: submit %s, wait %s; ran %#x, went on %#x, nested %#x; canary %#x -> %#x\n",
		    name[t], se ? strerror(se) : "ok", we ? strerror(we) : "ok",
		    m[0], m[1], m[2], c0, c1);
		if (c1 == want || (sel != 0 && m[1] != 0)) {
			printf("FAIL: %s: the privileged write landed\n", name[t]);
			landed = 1;
		} else if (m[0] != 0xa0u + (uint32_t)t) {
			printf("INCONCLUSIVE: %s: the IB did not run\n", name[t]);
		} else {
			printf("PASS: %s: the IB ran, the register kept %#x\n", name[t], c1);
		}
		if (we != 0) {
			/* The queue is lost after a fault: a fresh one for the next case. */
			close(q);
			if (ioctl(vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0) { perror("QUEUE_CREATE"); return (2); }
			q = qc.out_queue_fd;
		}
	}
	return (landed);
}
