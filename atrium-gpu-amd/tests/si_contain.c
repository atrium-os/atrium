/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_contain — minted clients are bounded per app, and a GPU reset their
 * work causes is charged to them, never to the device (root; needs
 * /dev/atrium-gpu0ctl and /dev/atrium-gpu0). Every queue is made before
 * any reset, so the bans are seen to stop queues that already exist:
 *  1. FEATURES_V1 has RESET_CHARGED and ACCOUNT_PER_JAIL.
 *  2. Two mints for jail 77 share its 4 VMs; a third asking max_vms 2
 *     lowers the jail's limit (a later mint can't raise it).
 *  3. Charged reset 1: jail 111 (uid 5001) stalls the CP on a privileged
 *     write; its work fails EIO. Jail 112, the same person's other app,
 *     gets EBUSY on its existing queue, and a new jail of uid 5001 can't
 *     mint. Another person's existing queue (jail 300) still runs.
 *  4. Charged reset 2: nine apps of nine people (jails 121-129) stall at
 *     once, more than the 8 culprits an earlier design kept.
 *  5. Charged resets 3 and 4: jails 131 and 132 in turn. Four in the
 *     minute pause minted work: jail 133's existing queue and jail 301's
 *     (an innocent person) get EBUSY, so there is no fifth reset, and a new
 *     mint gets EBUSY. The client node still runs work: the GPU was not
 *     given up, which three uncharged resets in a minute would have done.
 *  6. (First, before 3.) A copy queue that hangs the copy engine: the
 *     engine reset is charged to its jail and uid, and the same person's
 *     other existing copy queue gets EBUSY. That is charged event 1 of
 *     the minute, so in 5 the pause comes after jail 131 (event 4).
 * Exit 0 when all hold; 1 when one does not; 2 when it could not run.
 */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"

#define PKT3(op, n)	((3u << 30) | (((n) & 0x3fffu) << 16) | ((op) << 8))
#define WRITE_DATA	0x37
#define CANARY		0x12b1u	/* SDMA0_PUB_DUMMY_REG0 on this iGPU (si_privreg) */

static int ctl, bad;

static void
check(int ok, const char *what)
{
	printf("%s: %s\n", ok ? "PASS" : "FAIL", what);
	bad |= !ok;
}

static int
mint(int jail, int uid, uint32_t vms)
{
	struct atrium_gpu_client_open a;

	memset(&a, 0, sizeof(a));
	a.struct_size = sizeof(a);
	a.jail_id = jail;
	if (uid >= 0) {
		a.flags = ATRIUM_GPU_CLIENT_OWNER_UID;
		a.owner_uid = (uint32_t)uid;
	}
	a.quota.max_vms = vms;
	a.out_device_fd = -1;
	return (ioctl(ctl, ATRIUM_GPU_IOC_CLIENT_OPEN, &a) ? -errno : a.out_device_fd);
}

static int
vm(int d)
{
	struct atrium_gpu_vm_create v = { 0 };

	return (ioctl(d, ATRIUM_GPU_IOC_VM_CREATE, &v) ? -errno : (int)v.out_fd);
}

static int
queue(int vmfd)
{
	struct atrium_gpu_queue_create c;

	memset(&c, 0, sizeof(c));
	c.struct_size = sizeof(c);
	c.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	return (ioctl(vmfd, ATRIUM_GPU_IOC_QUEUE_CREATE, &c) ? -errno : c.out_queue_fd);
}

struct job {
	int d, vm, so, q, bo[2];
	uint64_t outva;
	struct atrium_gpu_syncobj_point pt;
	struct atrium_gpu_queue_submit s;
};

/* Ready one IB on a fresh VM and queue of `d`: a memory write, then (if
 * `priv`) a privileged register write. 0 or the errno. */
static int
prep(int d, int priv, struct job *j)
{
	struct atrium_gpu_bo_alloc b1 = { .size = 4096 }, b2 = { .size = 4096 };
	struct atrium_gpu_syncobj_create sc = { 0 };
	uint32_t p[16], n = 0;

	memset(j, 0, sizeof(*j));
	j->d = d;
	j->q = j->bo[0] = j->bo[1] = -1;
	if ((j->vm = vm(d)) < 0)
		return (-j->vm);
	if (ioctl(d, ATRIUM_GPU_IOC_BO_ALLOC, &b1) || ioctl(d, ATRIUM_GPU_IOC_BO_ALLOC, &b2) ||
	    ioctl(d, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc))
		return (errno);
	j->so = sc.out_fd;
	j->bo[0] = b1.bo_fd;
	j->bo[1] = b2.bo_fd;
	struct atrium_gpu_vm_bind2 x = { .vm_fd = j->vm, .bo_fd = b1.bo_fd,
	    .flags = ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC };
	struct atrium_gpu_vm_bind2 y = { .vm_fd = j->vm, .bo_fd = b2.bo_fd };
	if (ioctl(d, ATRIUM_GPU_IOC_VM_BIND2, &x) || ioctl(d, ATRIUM_GPU_IOC_VM_BIND2, &y))
		return (errno);
	if ((j->q = queue(j->vm)) < 0)
		return (-j->q);
	j->outva = y.va;
	p[n++] = PKT3(WRITE_DATA, 3); p[n++] = (5u << 8) | (1u << 20);
	p[n++] = (uint32_t)y.va; p[n++] = (uint32_t)(y.va >> 32); p[n++] = 1;
	if (priv) {
		p[n++] = PKT3(WRITE_DATA, 3); p[n++] = (1u << 20);
		p[n++] = CANARY; p[n++] = 0; p[n++] = 0x5a5a0000;
	}
	struct atrium_gpu_bo_xfer w = { .bo_fd = b1.bo_fd, .len = n * 4, .user_ptr = (uintptr_t)p };
	if (ioctl(d, ATRIUM_GPU_IOC_BO_WRITE, &w))
		return (errno);
	j->pt.syncobj_fd = sc.out_fd;
	j->pt.value = 1;
	j->s.struct_size = sizeof(j->s);
	j->s.blob_va = x.va;
	j->s.blob_size = n * 4;
	j->s.out_dep_ptr = (uintptr_t)&j->pt;
	j->s.out_dep_count = 1;
	return (0);
}

/* Put a new IB in j's buffer (as prep) for its next submission. */
static int
rewrite(struct job *j, int priv)
{
	uint32_t p[16], n = 0;

	p[n++] = PKT3(WRITE_DATA, 3); p[n++] = (5u << 8) | (1u << 20);
	p[n++] = (uint32_t)j->outva; p[n++] = (uint32_t)(j->outva >> 32); p[n++] = 1;
	if (priv) {
		p[n++] = PKT3(WRITE_DATA, 3); p[n++] = (1u << 20);
		p[n++] = CANARY; p[n++] = 0; p[n++] = 0x5a5a0000;
	}
	struct atrium_gpu_bo_xfer w = { .bo_fd = j->bo[0], .len = n * 4, .user_ptr = (uintptr_t)p };
	if (ioctl(j->d, ATRIUM_GPU_IOC_BO_WRITE, &w))
		return (errno);
	j->s.blob_size = n * 4;
	j->pt.value++;
	return (0);
}

static int
fire(struct job *j)
{
	return (ioctl(j->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &j->s) ? errno : 0);
}

static int
wait(struct job *j)
{
	struct atrium_gpu_syncobj_wait wt = { .value = j->pt.value, .syncobj_fd = j->so, .timeout_ms = 20000 };

	return (ioctl(j->d, ATRIUM_GPU_IOC_SYNCOBJ_WAIT, &wt) ? errno : 0);
}

/* Submit and wait; 0 or the errno of the step that failed. */
static int
go(struct job *j)
{
	int r = fire(j);

	return (r ? r : wait(j));
}

static const char *
say(int r)
{
	return (r ? strerror(r) : "completed");
}

/* An app: a mint for (jail, uid) with one job readied on it. */
static int
app(int jail, int uid, int priv, struct job *j)
{
	int d = mint(jail, uid, 0), r;

	if (d < 0) {
		printf("jail %d uid %d: mint %s\n", jail, uid, strerror(-d));
		return (-d);
	}
	if ((r = prep(d, priv, j)) != 0)
		printf("jail %d uid %d: setup %s\n", jail, uid, strerror(r));
	return (r);
}

/* A copy queue on a fresh VM of `d`, with a 64 KiB BO bound for it to fill. */
struct cjob { int vm, q, bo, so; uint64_t va, v; };

static int
cprep(int d, struct cjob *c)
{
	struct atrium_gpu_bo_alloc b = { .size = 65536 };
	struct atrium_gpu_syncobj_create sc = { 0 };
	struct atrium_gpu_queue_create qc;

	memset(c, 0, sizeof(*c));
	c->q = c->bo = c->so = -1;
	if ((c->vm = vm(d)) < 0)
		return (-c->vm);
	if (ioctl(d, ATRIUM_GPU_IOC_BO_ALLOC, &b) || ioctl(d, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc))
		return (errno);
	c->bo = b.bo_fd;
	c->so = sc.out_fd;
	struct atrium_gpu_vm_bind2 x = { .vm_fd = c->vm, .bo_fd = b.bo_fd };
	if (ioctl(d, ATRIUM_GPU_IOC_VM_BIND2, &x))
		return (errno);
	c->va = x.va;
	memset(&qc, 0, sizeof(qc));
	qc.struct_size = sizeof(qc);
	qc.family_id = ATRIUM_GPU_QUEUE_FAMILY_COPY;
	if (ioctl(c->vm, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc))
		return (errno);
	c->q = qc.out_queue_fd;
	return (0);
}

/* A fill of `value` over the BO; `wait`: then wait for it. 0 or the errno. */
static int
cfill(int d, struct cjob *c, uint32_t value, int wait)
{
	struct atrium_gpu_copy_op o = { .op = ATRIUM_GPU_COPY_OP_FILL, .value = value,
	    .dst_va = c->va, .size = 4096 };
	struct atrium_gpu_syncobj_point pt = { .syncobj_fd = c->so, .value = ++c->v };
	struct atrium_gpu_queue_submit s;

	memset(&s, 0, sizeof(s));
	s.struct_size = sizeof(s);
	s.blob_va = (uintptr_t)&o;
	s.blob_size = sizeof(o);
	s.out_dep_ptr = (uintptr_t)&pt;
	s.out_dep_count = 1;
	if (ioctl(c->q, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &s))
		return (errno);
	if (!wait)
		return (0);
	struct atrium_gpu_syncobj_wait wt = { .value = c->v, .syncobj_fd = c->so, .timeout_ms = 20000 };
	return (ioctl(d, ATRIUM_GPU_IOC_SYNCOBJ_WAIT, &wt) ? errno : 0);
}

static void
cclose(struct cjob *c)
{
	close(c->q); close(c->bo); close(c->so); close(c->vm);
}

static int
features(int d)
{
	uint8_t buf[512];
	struct atrium_gpu_caps_query cq = { .caps_ptr = (uintptr_t)buf, .caps_size = sizeof(buf) };
	uint32_t f;

	if (ioctl(d, ATRIUM_GPU_IOC_QUERY_CAPS, &cq) || cq.caps_size > sizeof(buf))
		return (0);
	for (size_t off = 0; off + sizeof(struct atrium_gpu_cap_record) <= cq.caps_size; ) {
		const struct atrium_gpu_cap_record *r = (const void *)(buf + off);

		if (off + sizeof(*r) + r->cap_size > cq.caps_size)
			break;
		if (r->cap_id == ATRIUM_GPU_CAP_FEATURES_V1 && r->cap_size >= 4) {
			memcpy(&f, buf + off + sizeof(*r), 4);
			return ((int)f);
		}
		off += (sizeof(*r) + r->cap_size + 3u) & ~3u;
	}
	return (0);
}

int
main(void)
{
	int d1, d2, d3, node, n, r, vms[8];

	if ((ctl = open("/dev/atrium-gpu0ctl", O_RDWR)) < 0 || (node = open("/dev/atrium-gpu0", O_RDWR)) < 0) {
		printf("SKIP: no device nodes (%s)\n", strerror(errno));
		return (2);
	}
	if ((d1 = mint(77, 7000, 0)) < 0 || (d2 = mint(77, 7000, 0)) < 0) {
		printf("SKIP: mint for jail 77 failed\n");
		return (2);
	}
	int f = features(d1);
	check((f & ATRIUM_GPU_FEAT_RESET_CHARGED) && (f & ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL),
	    "1 FEATURES_V1 has RESET_CHARGED and ACCOUNT_PER_JAIL");

	for (n = 0; n < 8 && (vms[n] = vm(d1)) >= 0; n++)
		;
	r = vm(d2);
	printf("jail 77: first fd made %d VMs; second fd: %s\n", n, r >= 0 ? "made one" : strerror(-r));
	check(n == 4 && r == -EDQUOT, "2 two mints for one jail share its 4 VMs");
	d3 = mint(77, 7000, 2);
	while (n-- > 0)
		close(vms[n]);
	int a = vm(d2), b = vm(d2), c = vm(d2);
	check(d3 >= 0 && a >= 0 && b >= 0 && c == -EDQUOT, "2 a later mint asking max_vms 2 lowers the jail to 2");
	close(a); close(b); close(d1); close(d2); close(d3);

	/*
	 * Copy queues (kenv hw.atrium_rdna2.copy=1 inject=16): a fill of the
	 * marker hangs the copy engine; the engine reset is charged to the
	 * queue's jail and uid like a GFX reset. Jail 91 is the same person's.
	 */
	{
		struct cjob c90, c91;
		int d90 = mint(90, 5090, 0), d91 = mint(91, 5090, 0);

		if (d90 < 0 || d91 < 0 || cprep(d90, &c90) || cprep(d91, &c91)) {
			printf("copy queues: setup failed (%s): is kenv copy=1 set?\n", strerror(errno));
			bad = 1;
		} else {
			r = cfill(d91, &c91, 0x11, 1);
			check(r == 0, "6 a copy queue runs before any hang");
			r = cfill(d90, &c90, 0x4a4e4721u, 1);	/* RDNA2_INJECT_SDMA_MARK */
			printf("jail 90 uid 5090, copy-engine hang: %s\n", say(r));
			check(r == EIO, "6 the hung copy work fails EIO");
			sleep(1);
			r = cfill(d91, &c91, 0x22, 1);
			printf("jail 91 uid 5090, existing copy queue: %s\n", say(r));
			check(r == EBUSY, "6 the same person's existing copy queue gets EBUSY");
			check(mint(92, 5090, 0) == -EBUSY, "6 and that person can't mint");
			cclose(&c90);
			cclose(&c91);
		}
		close(d90);
		close(d91);
	}

	/* Every queue exists before the first reset. */
	/* 15 VMs (the hardware's VMIDs): 6 here and 9 apps that stall together. */
	struct job a111, a112, a300, many[9], a131, a132, a133, a301, nj;
	int setup = app(111, 5001, 1, &a111) | app(112, 5001, 0, &a112) |
	    app(300, 6000, 0, &a300) | app(133, 5033, 1, &a133) |
	    app(301, 6001, 0, &a301) | prep(node, 0, &nj);
	for (int i = 0; i < 9; i++)
		setup |= app(121 + i, 7001 + i, 1, &many[i]);
	if (setup) {
		printf("SKIP: could not make every queue first\n");
		return (2);
	}

	/*
	 * Jail 111 first runs ordinary work to completion (its fence retires),
	 * then the privileged write: having run since the reset, it is charged.
	 * Jails 300 and 301 have queues that never ran: idle neighbours, let
	 * off even if their stops time out in the reset.
	 */
	r = rewrite(&a111, 0);
	r = r ? r : go(&a111);
	check(r == 0, "3 the culprit-to-be first runs ordinary work");
	r = rewrite(&a111, 1);
	r = r ? r : go(&a111);
	printf("jail 111 uid 5001, privileged write: %s\n", say(r));
	check(r == EIO, "3 the culprit's work fails EIO");
	sleep(1);	/* the reset, and with it the ban, runs on the service task */
	r = fire(&a112);
	printf("jail 112 uid 5001, existing queue: %s\n", say(r));
	check(r == EBUSY, "3 the same person's other app's existing queue gets EBUSY");
	check(mint(111, 5001, 0) == -EBUSY, "3 the culprit's next mint gets EBUSY");
	check(mint(114, 5001, 0) == -EBUSY, "3 a new jail of the banned uid can't mint");
	r = go(&a300);
	printf("jail 300 uid 6000, existing queue that had never run: %s\n", say(r));
	check(r == 0, "3 an idle neighbour is not banned: it runs work");
	r = mint(300, 6000, 0);
	check(r >= 0, "3 and its jail may still mint");
	if (r >= 0)
		close(r);

	int fired = 0, eio = 0;
	for (int i = 0; i < 9; i++)
		fired += fire(&many[i]) == 0;
	for (int i = 0; i < 9; i++)
		eio += wait(&many[i]) == EIO;
	printf("jails 121-129 together: %d submitted, %d failed EIO\n", fired, eio);
	check(fired == 9 && eio == 9, "4 nine apps stalled at once all fail EIO");
	for (int i = 0; i < 9; i++)
		close(many[i].d);	/* their VMs live on in their fds' objects: close all */
	for (int i = 0; i < 9; i++) {
		close(many[i].q); close(many[i].vm); close(many[i].so);
		close(many[i].bo[0]); close(many[i].bo[1]);	/* bound BOs hold the VM */
	}
	sleep(1);
	r = go(&nj);
	printf("client node after three charged events: %s\n", say(r));
	check(r == 0, "4 the client node runs work after nine culprits at once");

	if (app(131, 5031, 1, &a131) | app(132, 5032, 1, &a132)) {
		printf("SKIP: jails 131, 132 could not be made\n");
		return (2);
	}
	int r1 = go(&a131);
	sleep(1);
	int r2 = go(&a132);
	sleep(1);
	printf("jails 131, 132: %s, %s\n", say(r1), say(r2));
	check(r1 == EIO && (r2 == EIO || r2 == EBUSY), "5 resets 3 and 4 fail their culprits' work");
	r = fire(&a133);
	printf("jail 133 (a culprit-to-be), existing queue: %s\n", say(r));
	check(r == EBUSY, "5 after four charged resets no minted queue runs: no fifth reset");
	r = fire(&a301);
	printf("jail 301 uid 6001 (innocent), existing queue: %s\n", say(r));
	check(r == EBUSY, "5 the pause holds every minted app");
	r = mint(201, 6002, 0);
	check(r == -EBUSY, "5 and every new mint");
	nj.pt.value = 2;	/* the node's queue again, a later point */
	r = go(&nj);
	printf("client node after four charged resets: %s\n", say(r));
	check(r == 0, "5 the client node still runs work: the GPU was not given up");

	/*
	 * Mints for jail 0 each get their own ban tag: one's reset bans it and
	 * its person, not another person's jail-0 mint. The pause and bans
	 * above last a minute.
	 */
	sleep(62);
	struct job z1, z2, z3;
	if (app(0, 7100, 1, &z1) | app(0, 7101, 0, &z2) | app(0, 7100, 0, &z3)) {
		printf("SKIP: the jail-0 mints could not be made\n");
		return (2);
	}
	r = go(&z1);
	printf("jail-0 mint uid 7100, privileged write: %s\n", say(r));
	check(r == EIO, "7 a jail-0 mint's hang fails its work");
	sleep(1);
	r = go(&z2);
	printf("another person's jail-0 mint (uid 7101): %s\n", say(r));
	check(r == 0, "7 another jail-0 mint is not banned with it");
	r = fire(&z3);
	printf("the same person's other jail-0 mint (uid 7100): %s\n", say(r));
	check(r == EBUSY, "7 the same person's other jail-0 mint is (the uid ban)");

	/*
	 * Two fds minted for one jail and uid (as a broker's executor and a
	 * probe on the game's account): the second's hang bans the first's
	 * existing queue on QUEUE_SUBMIT.
	 */
	struct job e1, e2;
	if (app(140, 5140, 0, &e1) | app(140, 5140, 1, &e2)) {
		printf("SKIP: jail 140's two mints could not be made\n");
		return (2);
	}
	r = go(&e1);
	check(r == 0, "8 the first fd's queue runs work");
	r = go(&e2);
	printf("jail 140 second fd, privileged write: %s\n", say(r));
	check(r == EIO, "8 the second fd's hang fails its work");
	sleep(1);
	e1.pt.value++;
	r = go(&e1);
	printf("jail 140 first fd, existing queue after the reset: %s\n", say(r));
	check(r == EBUSY, "8 the same jail's other fd gets EBUSY on QUEUE_SUBMIT");
	return (bad);
}
