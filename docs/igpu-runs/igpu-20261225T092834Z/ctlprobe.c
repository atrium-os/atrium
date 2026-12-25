/* ctlprobe: the control node's mint rule. Opens the node, then (optionally)
 * drops to another uid, and tries QUERY_CAPS, CLIENT_OPEN and GPU_RESET.
 *   ctlprobe <node> [uid-after-open]   prints "caps: features 0x..|errno"
 *   "mint: ok|errno" "reset: errno" */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "atrium_gpu_amd_abi.h"

int main(int argc, char **argv) {
	if (argc < 2) return 2;
	int fd = open(argv[1], O_RDWR);
	if (fd < 0) { printf("open: %s\n", strerror(errno)); return 1; }
	if (argc > 2) {
		uid_t u = (uid_t)atoi(argv[2]);
		if (setuid(u) != 0 || getuid() != u) { printf("setuid failed\n"); return 1; }
		printf("dropped to uid %d\n", (int)getuid());
	}
	uint32_t buf[64];
	struct atrium_gpu_caps_query q = { (uint64_t)(uintptr_t)buf, sizeof buf };
	if (ioctl(fd, ATRIUM_GPU_IOC_QUERY_CAPS, &q) != 0)
		printf("caps: %s\n", strerror(errno));
	else {
		long feat = -1;
		for (size_t o = 0; o + 8 <= q.caps_size && o + 8 <= sizeof buf;) {
			uint32_t id = buf[o / 4], sz = buf[o / 4 + 1];
			if (id == ATRIUM_GPU_CAP_FEATURES_V1 && sz >= 4)
				feat = buf[o / 4 + 2];
			o += 8 + ((sz + 3) & ~3u);
		}
		printf("caps: %zu bytes, features %#lx\n", (size_t)q.caps_size, feat);
	}
	struct atrium_gpu_client_open a;
	memset(&a, 0, sizeof a);
	a.struct_size = sizeof a;
	a.out_device_fd = -1;
	if (ioctl(fd, ATRIUM_GPU_IOC_CLIENT_OPEN, &a) == 0)
		printf("mint: ok fd %d\n", a.out_device_fd);
	else
		printf("mint: %s\n", strerror(errno));
	if (ioctl(fd, ATRIUM_GPU_IOC_GPU_RESET) == 0) printf("reset: ok\n");
	else printf("reset: %s\n", strerror(errno));
	return 0;
}
