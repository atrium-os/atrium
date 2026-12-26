/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_export — the RDNA2 module's BO exports (docs/spec/atrium-gpu-bo-export.md):
 * share fds (BO_EXPORT_SHARE / BO_IMPORT_SHARE) and map fds (BO_EXPORT_MAP).
 * On the device fd in ATRIUM_GPU_DEVICE_FD (a minted client), else on
 * /dev/atrium-gpu0. Checks:
 *
 *   - a BO allocated without ATRIUM_GPU_BO_EXPORTABLE exports nothing;
 *   - a map fd maps read and write, sees the BO's bytes both ways, refuses
 *     PROT_EXEC and every ioctl;
 *   - a share fd maps read-only, refuses PROT_WRITE and every ioctl;
 *   - its import is read-only: BOQ_IMPORTED, a writable VM_BIND and
 *     BO_WRITE are refused (a read-only bind works), its mmap is read-only,
 *     and it exports nothing;
 *   - a mapping outlives every fd of the BO and still holds its bytes;
 *   - with SI_EXPORT_LIFETIME=1 (root, the control node, the last check of a
 *     boot: it unloads the module): on a minted client whose account holds
 *     three BOs' bytes, a mapping left after every fd is closed keeps its
 *     BO's charge (a third BO gets EDQUOT) and munmap returns it (three
 *     fit); a second such mapping makes kldunload fail with EBUSY, and after
 *     its munmap kldunload succeeds.
 *
 * Exit 0 when every check passes, 1 when one fails, 2 when it could not run.
 */
#include <sys/types.h>
#include <sys/param.h>
#include <sys/linker.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/jail.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "../atrium_gpu_amd_abi.h"

#define BO_BYTES (64 * 1024)

static int bad, checks;

static void
check(int ok, const char *what)
{
	checks++;
	if (ok)
		printf("ok: %s\n", what);
	else {
		printf("FAIL: %s\n", what);
		bad++;
	}
}

/* The errno of an ioctl that must fail; 0 when it succeeded. */
static int
fails(int fd, unsigned long cmd, void *arg)
{
	return (ioctl(fd, cmd, arg) == 0 ? 0 : errno);
}

static int
bo_alloc(int dev, uint32_t flags)
{
	struct atrium_gpu_bo_alloc a = { .size = BO_BYTES, .flags = flags };

	if (ioctl(dev, ATRIUM_GPU_IOC_BO_ALLOC, &a) != 0)
		return (-1);
	return ((int)a.bo_fd);
}

static int
export_share(int bo, int *err)
{
	struct atrium_gpu_bo_export_share a = { .struct_size = sizeof(a) };

	*err = fails(bo, ATRIUM_GPU_IOC_BO_EXPORT_SHARE, &a);
	return (*err == 0 ? a.out_share_fd : -1);
}

static int
export_map(int bo, int *err)
{
	struct atrium_gpu_bo_export_map a = { .struct_size = sizeof(a) };

	*err = fails(bo, ATRIUM_GPU_IOC_BO_EXPORT_MAP, &a);
	return (*err == 0 ? a.out_map_fd : -1);
}

/* 1 when mmap with `prot` works on `fd` (and unmaps it), else 0. */
static int
maps(int fd, int prot)
{
	void *p = mmap(NULL, BO_BYTES, prot, MAP_SHARED, fd, 0);

	if (p == MAP_FAILED)
		return (0);
	munmap(p, BO_BYTES);
	return (1);
}

/*
 * In a child put in a fresh jail of its own, mmap `fd`: 0 when it maps,
 * else the errno (-1 when the child could not make the jail).
 */
static int
in_jail_maps(int fd)
{
	struct jail j;
	pid_t pid;
	int st;

	pid = fork();
	if (pid == 0) {
		void *m;

		memset(&j, 0, sizeof(j));
		j.version = JAIL_API_VERSION;
		j.path = "/";
		j.hostname = "si-export";
		j.jailname = NULL;
		if (jail(&j) < 0)
			_exit(255);
		m = mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED, fd, 0);
		_exit(m == MAP_FAILED ? errno : 0);
	}
	if (pid < 0 || waitpid(pid, &st, 0) != pid || !WIFEXITED(st))
		return (-1);
	return (WEXITSTATUS(st) == 255 ? -1 : WEXITSTATUS(st));
}

/* A minted client on jail `jail`, its bytes capped at `bytes`. */
static int
mint(int ctl, int jail, uint64_t bytes)
{
	struct atrium_gpu_client_open c;

	memset(&c, 0, sizeof(c));
	c.struct_size = sizeof(c);
	c.jail_id = jail;
	c.quota.system_bytes = bytes;
	if (ioctl(ctl, ATRIUM_GPU_IOC_CLIENT_OPEN, &c) != 0)
		return (-1);
	return (c.out_device_fd);
}

/*
 * An exportable BO's mapping, with every fd closed. A map fd made on a mint
 * for another jail maps nothing here, so the mapping is the BO fd's own; the
 * map fd is made and closed to show it keeps no charge of its own.
 */
static uint8_t *
orphan_mapping(int dev)
{
	int bo, map, err;
	uint8_t *p;

	bo = bo_alloc(dev, ATRIUM_GPU_BO_EXPORTABLE);
	if (bo < 0)
		return (NULL);
	map = export_map(bo, &err);
	p = map >= 0 ? mmap(NULL, BO_BYTES, PROT_READ | PROT_WRITE,
	    MAP_SHARED, bo, 0) : MAP_FAILED;
	if (map >= 0)
		close(map);
	close(bo);
	if (p == MAP_FAILED)
		return (NULL);
	memset(p, 0x77, BO_BYTES);
	return (p);
}

/* How many of `n` BOs fit on a fresh mint of the account (all freed after). */
static int
fits(int ctl, int jail, int n)
{
	int dev, fds[8], i, got = 0;

	dev = mint(ctl, jail, 3 * BO_BYTES);
	if (dev < 0)
		return (-1);
	for (i = 0; i < n && i < 8; i++) {
		fds[i] = bo_alloc(dev, 0);
		if (fds[i] < 0)
			break;
		got++;
	}
	while (i-- > 0)
		close(fds[i]);
	close(dev);
	return (got);
}

static void
lifetime(void)
{
	const int jail = 4242;
	int ctl, dev, fid, n;
	uint8_t *p;

	ctl = open("/dev/atrium-gpu0ctl", O_RDWR);
	if (ctl < 0) {
		printf("FAIL: lifetime: no control node: %s\n", strerror(errno));
		bad++;
		return;
	}
	check(fits(ctl, jail, 3) == 3, "lifetime: the account holds three BOs");

	/* 0. A map fd maps only in the jail its BO is accounted to. */
	dev = mint(ctl, jail, 3 * BO_BYTES);
	{
		int bo = dev >= 0 ? bo_alloc(dev, ATRIUM_GPU_BO_EXPORTABLE) : -1;
		int err, map = bo >= 0 ? export_map(bo, &err) : -1;
		void *m = map >= 0 ? mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED,
		    map, 0) : MAP_FAILED;

		check(map >= 0 && m == MAP_FAILED && errno == EPERM,
		    "lifetime: a map fd of jail 4242's BO maps nothing outside that jail (EPERM)");
		if (m != MAP_FAILED)
			munmap(m, BO_BYTES);
		if (map >= 0)
			close(map);
		if (bo >= 0)
			close(bo);
	}
	if (dev >= 0)
		close(dev);
	dev = mint(ctl, 0, 3 * BO_BYTES);
	{
		int bo = dev >= 0 ? bo_alloc(dev, ATRIUM_GPU_BO_EXPORTABLE) : -1;
		int err, map = bo >= 0 ? export_map(bo, &err) : -1;
		void *m = map >= 0 ? mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED,
		    map, 0) : MAP_FAILED;

		check(m != MAP_FAILED,
		    "lifetime: a map fd of a jail-less mint maps outside every jail");
		if (m != MAP_FAILED)
			munmap(m, BO_BYTES);
		if (map >= 0)
			close(map);
		if (bo >= 0)
			close(bo);
	}
	if (dev >= 0)
		close(dev);

	/* 1. The charge stays with the mapping, and munmap returns it. */
	dev = mint(ctl, jail, 3 * BO_BYTES);
	p = dev >= 0 ? orphan_mapping(dev) : NULL;
	if (dev >= 0)
		close(dev);
	check(p != NULL, "lifetime: a mapping with every fd closed");
	if (p == NULL) {
		close(ctl);
		return;
	}
	n = fits(ctl, jail, 3);
	check(n == 2, "lifetime: the mapping keeps its BO's charge (a third BO gets EDQUOT)");
	printf("  fits with the mapping: %d of 3\n", n);
	check(p[0] == 0x77 && p[BO_BYTES - 1] == 0x77,
	    "lifetime: the mapping still holds its bytes");
	munmap(p, BO_BYTES);
	n = fits(ctl, jail, 3);
	check(n == 3, "lifetime: munmap returns the charge (three BOs fit again)");
	printf("  fits after munmap: %d of 3\n", n);

	/* 2. The module stays while a mapping does. */
	dev = mint(ctl, jail, 3 * BO_BYTES);
	p = dev >= 0 ? orphan_mapping(dev) : NULL;
	if (dev >= 0)
		close(dev);
	close(ctl);
	check(p != NULL, "lifetime: a second mapping with every fd closed");
	if (p == NULL)
		return;
	fid = kldfind("atrium_gpu_amd_rdna2.ko");
	check(fid >= 0 && kldunload(fid) != 0 && errno == EBUSY,
	    "lifetime: kldunload gets EBUSY while the mapping lives");
	check(p[100] == 0x77, "lifetime: the mapping reads its bytes after the refused unload");
	munmap(p, BO_BYTES);
	check(fid >= 0 && kldunload(fid) == 0,
	    "lifetime: kldunload succeeds after munmap");
}

int
main(void)
{
	const char *e = getenv("ATRIUM_GPU_DEVICE_FD");
	struct atrium_gpu_bo_query q;
	struct atrium_gpu_vm_create vc = { 0 };
	struct atrium_gpu_vm_bind2 vb;
	struct atrium_gpu_bo_xfer x;
	struct atrium_gpu_bo_import_share imp;
	uint32_t word = 0x5eed0001u, got = 0;
	uint8_t *bom, *mapm, *shm, *keep;
	int dev, plain, bo, map, share, ib, err, i;

	dev = e != NULL ? atoi(e) : open("/dev/atrium-gpu0", O_RDWR);
	if (dev < 0) {
		printf("SKIP: no device fd\n");
		return (2);
	}

	/* 1. Not exportable: nothing leaves it. */
	plain = bo_alloc(dev, 0);
	if (plain < 0) {
		printf("SKIP: BO_ALLOC failed: %s\n", strerror(errno));
		return (2);
	}
	check(export_share(plain, &err) < 0 && err == EPERM,
	    "a BO without EXPORTABLE refuses BO_EXPORT_SHARE (EPERM)");
	check(export_map(plain, &err) < 0 && err == EPERM,
	    "a BO without EXPORTABLE refuses BO_EXPORT_MAP (EPERM)");
	close(plain);

	/* 2. A map fd. */
	bo = bo_alloc(dev, ATRIUM_GPU_BO_EXPORTABLE);
	if (bo < 0) {
		printf("FAIL: BO_ALLOC EXPORTABLE: %s\n", strerror(errno));
		return (1);
	}
	bom = mmap(NULL, BO_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, bo, 0);
	if (bom == MAP_FAILED) {
		printf("SKIP: mmap of the BO fd: %s\n", strerror(errno));
		return (2);
	}
	for (i = 0; i < BO_BYTES && bom[i] == 0; i++)
		;
	check(i == BO_BYTES, "an exportable BO starts zeroed");
	for (i = 0; i < BO_BYTES; i++)
		bom[i] = (uint8_t)(i * 7 + 1);
	map = export_map(bo, &err);
	check(map >= 0, "BO_EXPORT_MAP on an exportable BO");
	mapm = map >= 0 ? mmap(NULL, BO_BYTES, PROT_READ | PROT_WRITE,
	    MAP_SHARED, map, 0) : MAP_FAILED;
	check(mapm != MAP_FAILED, "a map fd maps read and write");
	if (mapm != MAP_FAILED) {
		check(memcmp(mapm, bom, BO_BYTES) == 0,
		    "a map fd's mapping sees the BO's bytes");
		mapm[100] = 0xa5;
		check(bom[100] == 0xa5, "a write through the map fd reaches the BO");
		munmap(mapm, BO_BYTES);
	}
	check(!maps(map, PROT_READ | PROT_EXEC), "a map fd refuses PROT_EXEC");
	check(in_jail_maps(bo) == EPERM,
	    "a BO fd passed into another jail maps nothing there (EPERM)");
	check(maps(bo, PROT_READ), "and still maps in the jail that made it");
	memset(&q, 0, sizeof(q));
	q.struct_size = sizeof(q);
	check(fails(map, ATRIUM_GPU_IOC_BO_QUERY, &q) != 0,
	    "a map fd refuses BO_QUERY");
	check(export_share(map, &err) < 0, "a map fd refuses BO_EXPORT_SHARE");
	check(export_map(map, &err) < 0, "a map fd refuses BO_EXPORT_MAP");

	/* 3. A share fd and its import. */
	share = export_share(bo, &err);
	check(share >= 0, "BO_EXPORT_SHARE on an exportable BO");
	shm = share >= 0 ? mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED, share, 0) :
	    MAP_FAILED;
	check(shm != MAP_FAILED && memcmp(shm, bom, BO_BYTES) == 0,
	    "a share fd maps read-only and sees the BO's bytes");
	if (shm != MAP_FAILED)
		munmap(shm, BO_BYTES);
	check(!maps(share, PROT_READ | PROT_WRITE), "a share fd refuses PROT_WRITE");
	check(fails(share, ATRIUM_GPU_IOC_BO_QUERY, &q) != 0,
	    "a share fd refuses BO_QUERY");
	check(export_map(share, &err) < 0, "a share fd refuses BO_EXPORT_MAP");

	memset(&imp, 0, sizeof(imp));
	imp.struct_size = sizeof(imp);
	imp.share_fd = share;
	err = fails(dev, ATRIUM_GPU_IOC_BO_IMPORT_SHARE, &imp);
	check(err == 0, "BO_IMPORT_SHARE");
	ib = err == 0 ? imp.out_bo_fd : -1;
	memset(&q, 0, sizeof(q));
	q.struct_size = sizeof(q);
	check(ib >= 0 && ioctl(ib, ATRIUM_GPU_IOC_BO_QUERY, &q) == 0 &&
	    (q.out_flags & ATRIUM_GPU_BOQ_IMPORTED) != 0 && q.out_size == BO_BYTES,
	    "the import says BOQ_IMPORTED and the BO's size");
	if (ioctl(dev, ATRIUM_GPU_IOC_VM_CREATE, &vc) != 0) {
		printf("FAIL: VM_CREATE: %s\n", strerror(errno));
		bad++;
	} else {
		memset(&vb, 0, sizeof(vb));
		vb.vm_fd = vc.out_fd;
		vb.bo_fd = (uint32_t)ib;
		check(fails(dev, ATRIUM_GPU_IOC_VM_BIND2, &vb) == EACCES,
		    "the import refuses a writable VM_BIND2 (EACCES)");
		memset(&vb, 0, sizeof(vb));
		vb.vm_fd = vc.out_fd;
		vb.bo_fd = (uint32_t)ib;
		vb.flags = ATRIUM_GPU_BIND_READONLY;
		check(fails(dev, ATRIUM_GPU_IOC_VM_BIND2, &vb) == 0,
		    "the import binds read-only");
		close((int)vc.out_fd);
	}
	memset(&x, 0, sizeof(x));
	x.len = sizeof(word);
	x.user_ptr = (uint64_t)(uintptr_t)&word;
	x.bo_fd = (uint32_t)ib;
	check(fails(dev, ATRIUM_GPU_IOC_BO_WRITE, &x) == EACCES,
	    "the import refuses BO_WRITE (EACCES)");
	x.user_ptr = (uint64_t)(uintptr_t)&got;
	check(fails(dev, ATRIUM_GPU_IOC_BO_READ, &x) == 0 &&
	    got == (uint32_t)(bom[0] | bom[1] << 8 | bom[2] << 16 |
	    (uint32_t)bom[3] << 24), "the import reads the BO's bytes");
	check(!maps(ib, PROT_READ | PROT_WRITE), "the import refuses PROT_WRITE");
	check(maps(ib, PROT_READ), "the import maps read-only");
	check(export_share(ib, &err) < 0 && err == EPERM,
	    "the import refuses BO_EXPORT_SHARE (EPERM)");
	check(export_map(ib, &err) < 0 && err == EPERM,
	    "the import refuses BO_EXPORT_MAP (EPERM)");

	/* 4. A mapping outlives every fd. */
	keep = mmap(NULL, BO_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, map, 0);
	check(keep != MAP_FAILED, "a second map-fd mapping");
	munmap(bom, BO_BYTES);
	close(ib);
	close(share);
	close(bo);
	errno = 0;
	shm = mmap(NULL, BO_BYTES, PROT_READ, MAP_SHARED, map, 0);
	check(shm == MAP_FAILED && errno == ENXIO,
	    "a map fd maps nothing once its BO's fd is closed (ENXIO)");
	if (shm != MAP_FAILED)
		munmap(shm, BO_BYTES);
	close(map);
	if (keep != MAP_FAILED) {
		check(keep[100] == 0xa5 && keep[5] == (uint8_t)(5 * 7 + 1),
		    "the mapping holds the BO's bytes after every fd is closed");
		keep[7] = 0x3c;
		check(keep[7] == 0x3c, "and stays writable");
		munmap(keep, BO_BYTES);
	}

	e = getenv("SI_EXPORT_LIFETIME");
	if (e != NULL && strcmp(e, "1") == 0)
		lifetime();

	if (bad == 0)
		printf("PASS: %d checks\n", checks);
	else
		printf("FAIL: %d of %d checks\n", bad, checks);
	return (bad == 0 ? 0 : 1);
}
