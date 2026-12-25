/* limprobe: what one minted client may hold. Mints from the control node
 * (as root) and counts how many VMs, queues, BO bytes and syncobjs it gets
 * before EDQUOT, with the default quota and with an asked one; then checks a
 * freed BO is refunded and the client node itself is not charged. */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include "atrium_gpu_amd_abi.h"

static int mint(int ctl, uint64_t bytes, uint32_t queues, uint32_t vms, uint32_t objs) {
	struct atrium_gpu_client_open a; memset(&a, 0, sizeof a);
	a.struct_size = sizeof a; a.out_device_fd = -1;
	a.quota.system_bytes = bytes; a.quota.max_queues = queues; a.quota.max_vms = vms; a.quota.max_syncobjs = objs;
	if (ioctl(ctl, ATRIUM_GPU_IOC_CLIENT_OPEN, &a) != 0) { printf("mint: %s\n", strerror(errno)); return -1; }
	return a.out_device_fd;
}
static int vm(int dev) { struct atrium_gpu_vm_create v = {0}; return ioctl(dev, ATRIUM_GPU_IOC_VM_CREATE, &v) ? -errno : (int)v.out_fd; }
static int bo(int dev, uint64_t sz) { struct atrium_gpu_bo_alloc b = {0}; b.size = sz; return ioctl(dev, ATRIUM_GPU_IOC_BO_ALLOC, &b) ? -errno : (int)b.bo_fd; }
static int so(int dev) { struct atrium_gpu_syncobj_create s = {0}; return ioctl(dev, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &s) ? -errno : (int)s.out_fd; }
static int q(int vmfd) { struct atrium_gpu_queue_create c; memset(&c, 0, sizeof c); c.struct_size = sizeof c; c.family_id = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE; c.out_queue_fd = -1; return ioctl(vmfd, ATRIUM_GPU_IOC_QUEUE_CREATE, &c) ? -errno : c.out_queue_fd; }
static const char *why(int r) { return r == -EDQUOT ? "EDQUOT" : strerror(-r); }

int main(int argc, char **argv) {
	int ctl = open("/dev/atrium-gpu0ctl", O_RDWR), node = open("/dev/atrium-gpu0", O_RDWR);
	if (ctl < 0 || node < 0) { printf("open failed\n"); return 1; }
	int fds[64], n, r;

	int d = mint(ctl, 0, 0, 0, 0);
	if (d < 0) return 1;
	for (n = 0; n < 16 && (r = vm(d)) >= 0; n++) fds[n] = r;
	printf("default: vms %d then %s\n", n, why(r));
	int v = fds[0];
	for (n = 0; n < 32 && (r = q(v)) >= 0; n++) ;
	printf("default: queues %d then %s\n", n, why(r));
	for (n = 0; n < 8 && (r = bo(d, 256u << 20)) >= 0; n++) fds[n] = r;
	printf("default: 256MiB BOs %d then %s\n", n, why(r));
	close(fds[0]);
	r = bo(d, 256u << 20);
	printf("default: after freeing one, a BO %s\n", r >= 0 ? "ok" : why(r));
	close(d);   /* objects keep their charges; a new mint has a fresh account */

	d = mint(ctl, 8u << 20, 2, 1, 6);
	if (d < 0) return 1;
	v = vm(d); r = vm(d);
	printf("asked: vm %s, second vm %s\n", v >= 0 ? "ok" : why(v), r >= 0 ? "ok" : why(r));
	for (n = 0; n < 8 && (r = q(v)) >= 0; n++) ;
	printf("asked: queues %d then %s\n", n, why(r));
	for (n = 0; n < 8 && (r = bo(d, 4u << 20)) >= 0; n++) ;
	printf("asked: 4MiB BOs %d then %s\n", n, why(r));
	for (n = 0; n < 8 && (r = so(d)) >= 0; n++) ;
	printf("asked: syncobjs %d then %s (objects cap 6: vm + 2 queues + 2 BOs)\n", n, why(r));

	for (n = 0; n < 8 && (r = vm(node)) >= 0; n++) ;
	printf("client node: vms %d (not charged; VMIDs run out first) then %s\n", n, why(r));
	r = mint(ctl, 0, 33, 0, 0);
	printf("asking 33 queues: %s\n", r >= 0 ? "MINTED" : "refused");
	return 0;
}
