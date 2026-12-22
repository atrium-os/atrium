/*
 * tessera-backup: developer-build driver for /dev/tessera_backup and the
 * backup-disk ioctls (docs/spec/backup.md §12), for
 * scripts/backup-vm-check.sh. horreumd is the real caller; this exists so
 * the kernel half can be checked in a VM before it is built.
 *
 *   tessera-backup format KEY_ID_HEX UUID_HEX DEVICE
 *       a backup disk (TKEY_FORMAT_BACKUP) with a placeholder recovery slot:
 *       test disks only, nothing can open it by a recovery key
 *   tessera-backup adopt DIR KEY_ID_HEX GROUP KEY_UUID_HEX
 *   tessera-backup domain DIR                  prints DIR's quota domain id
 *   tessera-backup copy SRC_UUID DOMAIN DST_UUID
 *       prints "generation N blobs N bytes N"
 *   tessera-backup list UUID GROUP DOMAIN      one "generation N" per line
 *   tessera-backup retire UUID GROUP DOMAIN GENERATION
 *   tessera-backup restore UUID GROUP DOMAIN GENERATION DIR [unlimited]
 *       DOMAIN: the origin domain's id, as copy was given it
 *       DIR is opened and limited to CAP_FSTAT (not with "unlimited"),
 *       and a dup of it kept: after the restore, opening or stat'ing a
 *       restored name through the dup must be refused; prints
 *       "inodes N dup refused"
 *
 * A refusal prints "errno N (NAME)" on stderr and exits 1.
 *
 * Build: cc -I../core/include -o tessera-backup tessera-backup.c
 */
#include <sys/types.h>
#include <sys/capsicum.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "tessera/format.h"
#include "tessera/keyring.h"
#include "tessera/backup.h"

static int
unhex16(const char *h, uint8_t out[16])
{
	size_t n = 0;

	for (; *h != '\0' && n < 32; h++) {
		int v;
		if (*h == '-')
			continue;
		if (*h >= '0' && *h <= '9') v = *h - '0';
		else if (*h >= 'a' && *h <= 'f') v = *h - 'a' + 10;
		else if (*h >= 'A' && *h <= 'F') v = *h - 'A' + 10;
		else return (-1);
		if (n % 2 == 0) out[n / 2] = (uint8_t)(v << 4);
		else out[n / 2] |= (uint8_t)v;
		n++;
	}
	return (n == 32 && *h == '\0' ? 0 : -1);
}

static uint64_t
num(const char *s)
{
	char *end;
	unsigned long long v;

	errno = 0;
	v = strtoull(s, &end, 0);
	if (errno != 0 || *s == '\0' || *end != '\0') {
		fprintf(stderr, "not a number: %s\n", s);
		exit(2);
	}
	return ((uint64_t)v);
}

static int
refused(const char *what)
{
	int e = errno;

	fprintf(stderr, "%s: errno %d (%s)\n", what, e, strerror(e));
	return (1);
}

static void
usage(void)
{
	fprintf(stderr,
	    "usage: tessera-backup format KEY_ID UUID DEVICE\n"
	    "       tessera-backup adopt DIR KEY_ID GROUP KEY_UUID\n"
	    "       tessera-backup domain DIR\n"
	    "       tessera-backup copy SRC_UUID DOMAIN DST_UUID\n"
	    "       tessera-backup list UUID GROUP DOMAIN\n"
	    "       tessera-backup retire UUID GROUP DOMAIN GENERATION\n"
	    "       tessera-backup restore UUID GROUP DOMAIN GENERATION DIR "
	    "[unlimited]\n");
	exit(2);
}

static int
session(void)
{
	int fd = open("/dev/" TESSERA_BACKUP_DEV, O_RDWR);

	if (fd < 0) {
		refused("/dev/" TESSERA_BACKUP_DEV);
		exit(1);
	}
	return (fd);
}

int
main(int argc, char **argv)
{
	if (argc < 3)
		usage();
	if (strcmp(argv[1], "format") == 0 && argc == 5) {
		struct tkey_format f;
		int kfd, dfd;

		memset(&f, 0, sizeof(f));
		if (unhex16(argv[2], f.key_id) != 0 ||
		    unhex16(argv[3], f.uuid) != 0)
			usage();
		f.flags = TKEY_FORMAT_RECOVERY | TKEY_FORMAT_BACKUP;
		f.recovery_slot[0] = TESSERA_KEY_SLOT_RECOVERY;
		f.recovery_slot[1] = 1;
		if ((dfd = open(argv[4], O_RDWR)) < 0)
			return (refused(argv[4]));
		f.fd = dfd;
		if ((kfd = open("/dev/" TESSERA_KEYRING_DEV, O_RDWR)) < 0)
			return (refused("/dev/" TESSERA_KEYRING_DEV));
		if (ioctl(kfd, TKEY_FORMAT, &f) != 0)
			return (refused("TKEY_FORMAT"));
		printf("formatted backup disk\n");
		return (0);
	}
	if (strcmp(argv[1], "adopt") == 0 && argc == 6) {
		struct tessera_ioc_group_adopt a;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0)
			return (refused(argv[2]));
		memset(&a, 0, sizeof(a));
		if (unhex16(argv[3], a.key_id) != 0 ||
		    unhex16(argv[5], a.key_uuid) != 0)
			usage();
		a.group_id = num(argv[4]);
		if (ioctl(dfd, TESSERA_IOC_GROUP_ADOPT, &a) != 0)
			return (refused("TESSERA_IOC_GROUP_ADOPT"));
		printf("adopted\n");
		return (0);
	}
	if (strcmp(argv[1], "domain") == 0 && argc == 3) {
		struct tessera_ioc_group_info gi;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0)
			return (refused(argv[2]));
		memset(&gi, 0, sizeof(gi));
		if (ioctl(dfd, TESSERA_IOC_GROUP_INFO, &gi) != 0)
			return (refused("TESSERA_IOC_GROUP_INFO"));
		printf("%ju\n", (uintmax_t)gi.domain_id);
		return (0);
	}
	if (strcmp(argv[1], "copy") == 0 && argc == 5) {
		struct tessera_bk_copy c;
		int fd = session(), r;

		memset(&c, 0, sizeof(c));
		if (unhex16(argv[2], c.src_uuid) != 0 ||
		    unhex16(argv[4], c.dst_uuid) != 0)
			usage();
		c.domain = num(argv[3]);
		/* The worker answers EAGAIN while it runs; a call waits up to
		 * a second, so this ends within the session's hour. */
		while ((r = ioctl(fd, TESSERA_BK_COPY, &c)) != 0 &&
		    errno == EAGAIN)
			;
		if (r != 0)
			return (refused("TESSERA_BK_COPY"));
		printf("generation %ju blobs %ju bytes %ju\n",
		    (uintmax_t)c.generation, (uintmax_t)c.blobs,
		    (uintmax_t)c.bytes);
		return (0);
	}
	if (strcmp(argv[1], "list") == 0 && argc == 5) {
		struct tessera_bk_version v[64];
		struct tessera_bk_list l;
		int fd = session();

		memset(&l, 0, sizeof(l));
		if (unhex16(argv[2], l.vol_uuid) != 0)
			usage();
		l.group = num(argv[3]);
		l.domain = num(argv[4]);
		l.cap = 64;
		l.out = v;
		if (ioctl(fd, TESSERA_BK_LIST, &l) != 0)
			return (refused("TESSERA_BK_LIST"));
		for (uint32_t i = 0; i < l.n && i < l.cap; i++)
			printf("generation %ju\n", (uintmax_t)v[i].generation);
		return (0);
	}
	if (strcmp(argv[1], "retire") == 0 && argc == 6) {
		struct tessera_bk_retire t;
		int fd = session();

		memset(&t, 0, sizeof(t));
		if (unhex16(argv[2], t.vol_uuid) != 0)
			usage();
		t.group = num(argv[3]);
		t.domain = num(argv[4]);
		t.generation = num(argv[5]);
		if (ioctl(fd, TESSERA_BK_RETIRE, &t) != 0)
			return (refused("TESSERA_BK_RETIRE"));
		printf("retired\n");
		return (0);
	}
	if (strcmp(argv[1], "restore") == 0 && (argc == 7 || argc == 8)) {
		struct tessera_bk_restore b;
		cap_rights_t rights;
		int fd, dfd, dup_fd, r, e;

		if (argc == 8 && strcmp(argv[7], "unlimited") != 0)
			usage();
		memset(&b, 0, sizeof(b));
		if (unhex16(argv[2], b.vol_uuid) != 0)
			usage();
		b.group = num(argv[3]);
		b.domain = num(argv[4]);
		b.generation = num(argv[5]);
		if ((dfd = open(argv[6], O_RDONLY | O_DIRECTORY)) < 0)
			return (refused(argv[6]));
		if (argc == 7 && cap_rights_limit(dfd,
		    cap_rights_init(&rights, CAP_FSTAT)) != 0)
			return (refused("cap_rights_limit"));
		b.dir_fd = dfd;
		if ((dup_fd = dup(dfd)) < 0)
			return (refused("dup"));
		fd = session();
		while ((r = ioctl(fd, TESSERA_BK_RESTORE, &b)) != 0 &&
		    errno == EAGAIN)
			;
		if (r != 0)
			return (refused("TESSERA_BK_RESTORE"));
		/* The kernel took the descriptor. */
		if (fcntl(dfd, F_GETFD) != -1 || errno != EBADF) {
			fprintf(stderr, "the directory's descriptor is still "
			    "open\n");
			return (1);
		}
		/* A dup made before the call keeps only CAP_FSTAT: it can
		 * neither open nor stat a restored name. */
		{
			struct stat st;
			int o = openat(dup_fd, "docs/b.txt", O_RDONLY);
			int oe = errno;
			int f = fstatat(dup_fd, "docs/b.txt", &st, 0);
			int fe = errno;

			e = 0;
			if (o >= 0 || f == 0)
				e = -1;
			else if (oe != ENOTCAPABLE)
				e = oe;
			else if (fe != ENOTCAPABLE)
				e = fe;
			r = e;
		}
		if (argc == 7 && r == -1) {
			fprintf(stderr, "a restored name was reached through "
			    "the dup\n");
			return (1);
		}
		printf("inodes %ju dup %s\n", (uintmax_t)b.inodes,
		    r == -1 ? "allowed" : r == 0 ? "refused" : strerror(r));
		return (0);
	}
	usage();
	return (2);
}
