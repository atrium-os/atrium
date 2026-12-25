/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * si_quota — a minted client is bounded: on the device fd in
 * ATRIUM_GPU_DEVICE_FD (from the broker's CLIENT_OPEN), allocate VMs, queues
 * and 64 MiB BOs until the kernel answers EDQUOT, and check it does before
 * the device itself runs out (15 VMIDs, 32 queue slots, 64 BOs = 4 GiB).
 * Exit 0 when all three stop at EDQUOT; 1 when any does not (no bound, or
 * another error first); 2 when it could not run. Everything is freed on exit.
 */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../atrium_gpu_amd_abi.h"

static int
report(const char *what, int n, int err)
{
	if (err == EDQUOT) {
		printf("PASS: %s: %d, then EDQUOT\n", what, n);
		return (0);
	}
	printf("FAIL: %s: %d, then %s\n", what, n, err ? strerror(err) : "no bound");
	return (1);
}

int
main(void)
{
	const char *e = getenv("ATRIUM_GPU_DEVICE_FD");
	int fd, vm0 = -1, n, err, bad = 0;

	if (e == NULL) {
		printf("SKIP: no ATRIUM_GPU_DEVICE_FD\n");
		return (2);
	}
	fd = atoi(e);
	for (n = 0, err = 0; n < 16; n++) {
		struct atrium_gpu_vm_create v = { 0 };

		if (ioctl(fd, ATRIUM_GPU_IOC_VM_CREATE, &v) != 0) {
			err = errno;
			break;
		}
		if (vm0 < 0)
			vm0 = (int)v.out_fd;
	}
	bad |= report("VMs", n, err);
	if (vm0 < 0)
		return (2);
	for (n = 0, err = 0; n < 33; n++) {
		struct atrium_gpu_queue_create c;

		memset(&c, 0, sizeof(c));
		c.struct_size = sizeof(c);
		c.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
		if (ioctl(vm0, ATRIUM_GPU_IOC_QUEUE_CREATE, &c) != 0) {
			err = errno;
			break;
		}
	}
	bad |= report("queues", n, err);
	for (n = 0, err = 0; n < 65; n++) {
		struct atrium_gpu_bo_alloc a;

		memset(&a, 0, sizeof(a));
		a.size = 64u << 20;
		if (ioctl(fd, ATRIUM_GPU_IOC_BO_ALLOC, &a) != 0) {
			err = errno;
			break;
		}
	}
	bad |= report("64 MiB BOs", n, err);
	return (bad);
}
