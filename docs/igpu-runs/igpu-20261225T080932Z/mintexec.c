/* mintexec <cmd...>: mint a client (default quota) and run cmd with it in ATRIUM_GPU_DEVICE_FD. */
#include <sys/types.h>
#include <sys/ioctl.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "atrium_gpu_amd_abi.h"
int main(int argc, char **argv) {
	int ctl = open("/dev/atrium-gpu0ctl", O_RDWR);
	struct atrium_gpu_client_open a; memset(&a, 0, sizeof a);
	a.struct_size = sizeof a; a.out_device_fd = -1;
	if (argc < 2 || ctl < 0 || ioctl(ctl, ATRIUM_GPU_IOC_CLIENT_OPEN, &a) != 0) { perror("mint"); return 2; }
	close(ctl);
	char b[16]; snprintf(b, sizeof b, "%d", a.out_device_fd); setenv("ATRIUM_GPU_DEVICE_FD", b, 1);
	execv(argv[1], argv + 1); perror("exec"); return 2;
}
