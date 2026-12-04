/*
 * atrium_gpu_runner — run one Atrium RDNA4 oracle job on FreeBSD through
 * /dev/atrium-gpu0 (atrium_gpu_amd_abi.h).
 *
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Build (cross static for FreeBSD amd64):
 *   clang --target=x86_64-unknown-freebsd16.0 --sysroot=$SYSROOT -fuse-ld=lld \
 *     -static -O2 -Wall -Wextra -Werror -I../../atrium-gpu-amd \
 *     -o atrium-gpu-runner atrium_gpu_runner.c
 *
 * Run (in guest with atrium_gpu_amd attached):
 *   ./atrium-gpu-runner <job-dir> [/dev/atrium-gpu0]
 */
#include "atrium_gpu_amd_abi.h"

#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#define MAX_BOS 32

struct bo {
	char		name[64];
	uint64_t	va;
	uint64_t	size;
	uint64_t	mapped_size;
	char		init[256];
	int		readback;
	int		fd;
};

static struct bo bos[MAX_BOS];
static int nbos;
static int dev_fd = -1, vm_fd = -1, q_fd = -1, so_fd = -1;
static FILE *result;

static void
cleanup_fds(void)
{
	if (so_fd >= 0) { close(so_fd); so_fd = -1; }
	if (q_fd >= 0) { close(q_fd); q_fd = -1; }
	for (int i = nbos - 1; i >= 0; i--) {
		if (bos[i].fd >= 0) {
			close(bos[i].fd);
			bos[i].fd = -1;
		}
	}
	if (vm_fd >= 0) { close(vm_fd); vm_fd = -1; }
	if (dev_fd >= 0) { close(dev_fd); dev_fd = -1; }
}

static void __attribute__((noreturn))
die(const char *what)
{
	int err = errno;
	fprintf(stderr, "atrium_gpu_runner: %s: %s\n", what, strerror(err));
	if (result) {
		fprintf(result, "status=error\nerror=%s: %s\n", what, strerror(err));
		fclose(result);
	}
	cleanup_fds();
	exit(1);
}

static int
xioctl(int fd, unsigned long req, void *arg)
{
	int r;
	do {
		r = ioctl(fd, req, arg);
	} while (r == -1 && errno == EINTR);
	return r;
}

static struct bo *
find_bo(const char *name)
{
	for (int i = 0; i < nbos; i++) {
		if (strcmp(bos[i].name, name) == 0)
			return &bos[i];
	}
	return NULL;
}

static uint64_t
now_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static int
wait_syncobj(int so, uint64_t value, uint64_t timeout_ms)
{
	struct kevent kev;
	struct timespec ts;
	int kq, n, err;

	ts.tv_sec = (time_t)(timeout_ms / 1000);
	ts.tv_nsec = (long)((timeout_ms % 1000) * 1000000ull);
	kq = kqueue();
	if (kq < 0)
		return errno;
	EV_SET(&kev, (uintptr_t)so, EVFILT_READ, EV_ADD, 0, (intptr_t)value, NULL);
	n = kevent(kq, &kev, 1, &kev, 1, &ts);
	if (n < 0)
		err = errno;
	else if (n == 0)
		err = ETIMEDOUT;
	else if (kev.flags & EV_ERROR)
		err = (int)kev.data;
	else if (kev.flags & EV_EOF)
		err = kev.fflags != 0 ? (int)kev.fflags : EIO;
	else
		err = 0;
	close(kq);
	return err;
}

int
main(int argc, char **argv)
{
	char path[4096], line[512], ibname[64] = "";
	uint64_t ib_off = 0, ib_dw = 0, timeout_ms = 5000;
	uint32_t family = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
	const char *dev = argc > 2 ? argv[2] : "/dev/atrium-gpu0";

	for (int i = 0; i < MAX_BOS; i++)
		bos[i].fd = -1;

	if (argc < 2) {
		fprintf(stderr, "usage: %s <job-dir> [device]\n", argv[0]);
		return 2;
	}
	if (snprintf(path, sizeof(path), "%s/result.txt", argv[1]) >= (int)sizeof(path)) {
		errno = ENAMETOOLONG;
		die("result.txt path");
	}
	if (!(result = fopen(path, "w")))
		die("result.txt");

	if (snprintf(path, sizeof(path), "%s/job.txt", argv[1]) >= (int)sizeof(path)) {
		errno = ENAMETOOLONG;
		die("job.txt path");
	}
	FILE *job = fopen(path, "r");
	if (!job)
		die("job.txt");

	while (fgets(line, sizeof(line), job)) {
		char a[64], b[256];
		uint64_t x = 0, y = 0;
		int rb = 0;

		if (line[0] == '#' || line[0] == '\n')
			continue;
		if (strchr(line, '\n') == NULL && !feof(job)) {
			errno = EINVAL;
			die("job.txt line too long");
		}
		if (sscanf(line, "bo %63s %" SCNx64 " %" SCNu64 " %255s %d", a, &x, &y, b, &rb) == 5) {
			if (nbos >= MAX_BOS) {
				errno = E2BIG;
				die("too many bos");
			}
			if (y == 0) {
				errno = EINVAL;
				die("zero-size bo");
			}
			struct bo *o = &bos[nbos++];
			snprintf(o->name, sizeof(o->name), "%s", a);
			o->va = x;
			o->size = y;
			o->mapped_size = (y + 4095ull) & ~4095ull;
			o->readback = rb ? 1 : 0;
			snprintf(o->init, sizeof(o->init), "%s", b);
		} else if (sscanf(line, "ib %63s %" SCNu64 " %" SCNu64, a, &x, &y) == 3) {
			if (y == 0) {
				errno = EINVAL;
				die("zero-length ib");
			}
			snprintf(ibname, sizeof(ibname), "%s", a);
			ib_off = x;
			ib_dw = y;
		} else if (sscanf(line, "ip %63s", a) == 1) {
			if (strcmp(a, "compute") == 0)
				family = ATRIUM_GPU_QUEUE_FAMILY_COMPUTE;
			else if (strcmp(a, "gfx") == 0)
				family = ATRIUM_GPU_QUEUE_FAMILY_GFX;
			else {
				errno = EINVAL;
				die("unsupported ip");
			}
		} else if (sscanf(line, "timeout_ms %" SCNu64, &x) == 1) {
			timeout_ms = x ? x : 5000;
		} else {
			errno = EINVAL;
			die("unsupported directive");
		}
	}
	fclose(job);

	if (ibname[0] == '\0' || ib_dw == 0) {
		errno = EINVAL;
		die("missing ib directive");
	}
	if (ib_dw > (UINT64_MAX / 4)) {
		errno = EOVERFLOW;
		die("ib size overflow");
	}

	dev_fd = open(dev, O_RDWR | O_CLOEXEC);
	if (dev_fd < 0)
		die(dev);

	struct atrium_gpu_vm_create vmc = { 0 };
	if (xioctl(dev_fd, ATRIUM_GPU_IOC_VM_CREATE, &vmc) != 0)
		die("VM_CREATE");
	vm_fd = (int)vmc.out_fd;

	for (int i = 0; i < nbos; i++) {
		struct bo *o = &bos[i];
		struct atrium_gpu_bo_alloc alloc = {
			.size = o->mapped_size,
			.flags = 0,
		};
		if (xioctl(dev_fd, ATRIUM_GPU_IOC_BO_ALLOC, &alloc) != 0)
			die("BO_ALLOC");
		o->fd = (int)alloc.bo_fd;

		uint8_t *buf = calloc(1, (size_t)o->mapped_size);
		if (!buf)
			die("calloc init");
		if (strcmp(o->init, "-") != 0) {
			if (snprintf(path, sizeof(path), "%s/%s", argv[1], o->init) >= (int)sizeof(path)) {
				free(buf);
				errno = ENAMETOOLONG;
				die("init path");
			}
			FILE *f = fopen(path, "rb");
			if (!f) {
				free(buf);
				die(path);
			}
			size_t nread = fread(buf, 1, (size_t)o->size, f);
			if (ferror(f)) {
				free(buf);
				fclose(f);
				die("fread init");
			}
			fclose(f);
			(void)nread;
		}
		struct atrium_gpu_bo_xfer wx = {
			.offset = 0,
			.len = o->mapped_size,
			.user_ptr = (uint64_t)(uintptr_t)buf,
			.bo_fd = (uint32_t)o->fd,
		};
		int wrc = xioctl(dev_fd, ATRIUM_GPU_IOC_BO_WRITE, &wx);
		free(buf);
		if (wrc != 0)
			die("BO_WRITE");

		struct atrium_gpu_vm_bind2 bind = {
			.va = o->va,
			.vm_fd = (uint32_t)vm_fd,
			.bo_fd = (uint32_t)o->fd,
			.flags = strcmp(o->name, ibname) == 0
			    ? (ATRIUM_GPU_BIND_READONLY | ATRIUM_GPU_BIND_EXEC)
			    : 0,
		};
		if (xioctl(dev_fd, ATRIUM_GPU_IOC_VM_BIND2, &bind) != 0)
			die("VM_BIND2");
		if (o->va != 0 && bind.va != o->va) {
			errno = EFAULT;
			die("VM_BIND2 returned wrong VA");
		}
		o->va = bind.va;
	}

	struct bo *ibo = find_bo(ibname);
	if (!ibo) {
		errno = ENOENT;
		die("ib bo missing");
	}
	if (ib_off > ibo->mapped_size || (ib_dw * 4) > (ibo->mapped_size - ib_off)) {
		errno = EINVAL;
		die("ib out of bounds");
	}

	struct atrium_gpu_queue_create qc = {
		.struct_size = sizeof(qc),
		.family_id = family,
		.priority = 0,
		.flags = 0,
	};
	if (xioctl(vm_fd, ATRIUM_GPU_IOC_QUEUE_CREATE, &qc) != 0)
		die("QUEUE_CREATE");
	q_fd = qc.out_queue_fd;

	struct atrium_gpu_syncobj_create sc = { 0 };
	if (xioctl(dev_fd, ATRIUM_GPU_IOC_SYNCOBJ_CREATE, &sc) != 0)
		die("SYNCOBJ_CREATE");
	so_fd = (int)sc.out_fd;

	struct atrium_gpu_syncobj_point out_pt = {
		.syncobj_fd = so_fd,
		.value = 1,
	};
	struct atrium_gpu_queue_submit qs = {
		.struct_size = sizeof(qs),
		.flags = 0,
		.blob_va = ibo->va + ib_off,
		.blob_size = ib_dw * 4,
		.out_dep_ptr = (uint64_t)(uintptr_t)&out_pt,
		.out_dep_count = 1,
	};

	uint64_t t0 = now_ns();
	if (xioctl(q_fd, ATRIUM_GPU_IOC_QUEUE_SUBMIT, &qs) != 0)
		die("QUEUE_SUBMIT");
	int werr = wait_syncobj(so_fd, 1, timeout_ms);
	uint64_t t1 = now_ns();

	if (werr != 0) {
		fprintf(result,
		    "status=error\nwait_errno=%d\nerror=%s\nelapsed_ns=%" PRIu64 "\nseqno=%" PRIu64 "\ndevice=%s\n",
		    werr, strerror(werr), t1 - t0, qs.out_seqno, dev);
		fclose(result);
		cleanup_fds();
		return 3;
	}

	for (int i = 0; i < nbos; i++) {
		if (!bos[i].readback)
			continue;
		uint8_t *buf = malloc((size_t)bos[i].mapped_size);
		if (!buf)
			die("malloc readback");
		struct atrium_gpu_bo_xfer rx = {
			.offset = 0,
			.len = bos[i].mapped_size,
			.user_ptr = (uint64_t)(uintptr_t)buf,
			.bo_fd = (uint32_t)bos[i].fd,
		};
		if (xioctl(dev_fd, ATRIUM_GPU_IOC_BO_READ, &rx) != 0) {
			free(buf);
			die("BO_READ");
		}
		if (snprintf(path, sizeof(path), "%s/%s.out", argv[1], bos[i].name) >= (int)sizeof(path)) {
			free(buf);
			errno = ENAMETOOLONG;
			die("readback path");
		}
		FILE *f = fopen(path, "wb");
		if (!f) {
			free(buf);
			die(path);
		}
		size_t nw = fwrite(buf, 1, (size_t)bos[i].size, f);
		free(buf);
		if (nw != (size_t)bos[i].size || fclose(f) != 0)
			die("write .out");
	}

	fprintf(result, "status=ok\nelapsed_ns=%" PRIu64 "\nseqno=%" PRIu64 "\ndevice=%s\n",
	    t1 - t0, qs.out_seqno, dev);
	fclose(result);
	cleanup_fds();
	return 0;
}
