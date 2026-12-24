/*
 * tessera-keyload — developer-build loader for /dev/tesserakeys
 * (docs/spec/tessera-encryption.md §4.3). Production keys come from arcad;
 * this exists so a sealed volume can be mounted in a VM before Arca's ops
 * are built. The key file holds the 32 raw key bytes.
 *
 *   tessera-keyload load KEY_FILE KEY_ID_HEX UUID_HEX [HIGH_WATER]
 *   tessera-keyload drop KEY_ID_HEX
 *   tessera-keyload gen  KEY_ID_HEX
 *   tessera-keyload load-group KEY_FILE KEY_ID_HEX UUID_HEX GROUP
 *       (a key group's GK, scope (uuid, group); encryption §5.4)
 *   tessera-keyload group-create DIR KEY_ID_HEX GROUP
 *   tessera-keyload quota-group DIR GROUP
 *   tessera-keyload group-erase DIR GROUP
 *   tessera-keyload group-info DIR
 *   tessera-keyload load-group KEY_FILE KEY_ID_HEX UUID_HEX GROUP restored
 *       (TKEY_LOAD_RESTORED: a group key brought back from a backup disk)
 *   tessera-keyload group-adopt DIR KEY_ID_HEX GROUP KEY_UUID_HEX
 *       (TESSERA_IOC_GROUP_ADOPT on a live volume, backup.md §15.9)
 *   tessera-keyload quota-group-restore DIR GROUP
 *   tessera-keyload restore-root-clear DIR
 *       (backup.md §15.11: DIR an empty root waiting for one restore, and
 *       "Start fresh")
 *       (on a mounted volume: make the group; put DIR's quota domain in it)
 *   tessera-keyload quota-dump DIR
 *   tessera-keyload scrub DIR
 *       (E4.7: retire snapshots, rebuild partly-dead plain packs, zero the
 *       free space and the journal's old records; prints the counts)
 *       (the mount's domains and key groups, to the console)
 *   tessera-keyload format KEY_ID_HEX UUID_HEX DEVICE [JOURNAL_SECTORS]
 *       (the kernel formats DEVICE sealed with the loaded key; the key
 *       never reaches this process)
 *
 * Build: cc -I../core/include -o tessera-keyload tessera-keyload.c
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <limits.h>

#include "tessera/keyring.h"

static int
unhex16(const char *h, uint8_t out[16])
{
	size_t n = 0;

	for (; *h != '\0' && n < 32; h++) {
		if (*h == '-')
			continue;
		int v;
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

static void
usage(void)
{
	fprintf(stderr, "usage: tessera-keyload load KEY_FILE KEY_ID UUID "
	    "[HIGH_WATER [older-ro]]\n       tessera-keyload drop KEY_ID\n"
	    "       tessera-keyload gen KEY_ID\n"
	    "       tessera-keyload load-group KEY_FILE KEY_ID UUID GROUP [restored]\n"
	    "       tessera-keyload group-adopt DIR KEY_ID GROUP KEY_UUID\n"
	    "       tessera-keyload quota-group-restore DIR GROUP\n"
	    "       tessera-keyload restore-root-clear DIR\n"
	    "       tessera-keyload group-create DIR KEY_ID GROUP\n"
	    "       tessera-keyload quota-group DIR GROUP\n"
	    "       tessera-keyload group-erase DIR GROUP\n"
	    "       tessera-keyload group-info DIR\n"
	    "       tessera-keyload quota-dump DIR\n"
	    "       tessera-keyload scrub DIR\n"
	    "       tessera-keyload format KEY_ID UUID DEVICE [JOURNAL_SECTORS]\n");
	exit(2);
}

int
main(int argc, char **argv)
{
	int fd;

	if (argc < 3)
		usage();
	/* The two that act on a mounted volume, not on the keyring. */
	if (strcmp(argv[1], "group-create") == 0 && argc == 5) {
		struct tessera_ioc_group g;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		memset(&g, 0, sizeof g);
		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		if (unhex16(argv[3], g.key_id) != 0)
			usage();
		g.group_id = strtoull(argv[4], NULL, 0);
		if (ioctl(dfd, TESSERA_IOC_GROUP_CREATE, &g) != 0) {
			perror("TESSERA_IOC_GROUP_CREATE");
			return (1);
		}
		printf("group %ju made\n", (uintmax_t)g.group_id);
		return (0);
	}
	if (strcmp(argv[1], "quota-group") == 0 && argc == 4) {
		uint64_t gid = strtoull(argv[3], NULL, 0);
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		if (ioctl(dfd, TESSERA_IOC_QUOTA_GROUP, &gid) != 0) {
			perror("TESSERA_IOC_QUOTA_GROUP");
			return (1);
		}
		printf("in group %ju\n", (uintmax_t)gid);
		return (0);
	}
	if (strcmp(argv[1], "group-adopt") == 0 && argc == 6) {
		struct tessera_ioc_group_adopt g;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		memset(&g, 0, sizeof g);
		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		if (unhex16(argv[3], g.key_id) != 0 ||
		    unhex16(argv[5], g.key_uuid) != 0)
			usage();
		g.group_id = strtoull(argv[4], NULL, 0);
		if (ioctl(dfd, TESSERA_IOC_GROUP_ADOPT, &g) != 0) {
			perror("TESSERA_IOC_GROUP_ADOPT");
			return (1);
		}
		printf("group %ju adopted\n", (uintmax_t)g.group_id);
		return (0);
	}
	if ((strcmp(argv[1], "quota-group-restore") == 0 && argc == 4) ||
	    (strcmp(argv[1], "restore-root-clear") == 0 && argc == 3)) {
		int restore = argc == 4;
		uint64_t arg = restore ? strtoull(argv[3], NULL, 0) : 0;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		if (ioctl(dfd, restore ? TESSERA_IOC_QUOTA_GROUP_RESTORE :
		    TESSERA_IOC_RESTORE_ROOT_CLEAR, &arg) != 0) {
			perror(restore ? "TESSERA_IOC_QUOTA_GROUP_RESTORE" :
			    "TESSERA_IOC_RESTORE_ROOT_CLEAR");
			return (1);
		}
		printf(restore ? "waiting for a restore\n" : "cleared\n");
		return (0);
	}
	if (strcmp(argv[1], "group-erase") == 0 && argc == 4) {
		uint64_t gid = strtoull(argv[3], NULL, 0);
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		/* Crypto-erase (encryption §9): the group's key must be
		 * dropped first. */
		if (ioctl(dfd, TESSERA_IOC_GROUP_ERASE, &gid) != 0) {
			perror("TESSERA_IOC_GROUP_ERASE");
			return (1);
		}
		printf("group %ju erased\n", (uintmax_t)gid);
		return (0);
	}
	if (strcmp(argv[1], "group-info") == 0 && argc == 3) {
		struct tessera_ioc_group_info gi;
		struct stat st, pst;
		char parent[PATH_MAX];
		char *slash;
		int dfd;

		/* A locked group's folder doesn't open (E4.4): ask its
		 * parent, by the folder's inode number. */
		if (lstat(argv[2], &st) != 0 || !S_ISDIR(st.st_mode)) {
			perror(argv[2]);
			return (1);
		}
		snprintf(parent, sizeof(parent), "%s", argv[2]);
		while ((slash = strrchr(parent, '/')) != NULL && slash[1] == '\0' &&
		    slash != parent)
			*slash = '\0';
		slash = strrchr(parent, '/');
		if (slash == NULL)
			snprintf(parent, sizeof(parent), ".");
		else if (slash == parent)
			parent[1] = '\0';
		else
			*slash = '\0';
		dfd = open(parent, O_RDONLY | O_DIRECTORY);
		if (dfd < 0 || fstat(dfd, &pst) != 0) {
			perror(parent);
			return (1);
		}
		memset(&gi, 0, sizeof(gi));
		/* A mount point: its root is the directory itself. */
		if (pst.st_dev == st.st_dev)
			gi.inode = (uint32_t)st.st_ino;
		else {
			close(dfd);
			dfd = open(argv[2], O_RDONLY | O_DIRECTORY);
			if (dfd < 0) {
				perror(argv[2]);
				return (1);
			}
		}
		if (ioctl(dfd, TESSERA_IOC_GROUP_INFO, &gi) != 0) {
			perror("TESSERA_IOC_GROUP_INFO");
			return (1);
		}
		/* One line: domain, root?, group, key id, volume-groups?, state. */
		printf("domain %ju%s group %ju key ", (uintmax_t)gi.domain_id,
		    (gi.flags & TESSERA_GROUP_INFO_ROOT) ? " root" : "",
		    (uintmax_t)gi.group_id);
		for (int i = 0; i < 16; i++)
			printf("%02x", gi.key_id[i]);
		/* Before the state, which stays the last word. */
		if (gi.flags & TESSERA_GROUP_INFO_VOLUME_GROUPS)
			printf(" volume-groups");
		if (gi.flags & TESSERA_GROUP_INFO_RESTORE_ROOT)
			printf(" restore-root");
		printf(" %s\n",
		    (gi.flags & TESSERA_GROUP_INFO_OPEN) ? "open" :
		    (gi.flags & TESSERA_GROUP_INFO_LOCKED) ? "locked" :
		    (gi.flags & TESSERA_GROUP_INFO_BAD) ? "BAD" :
		    (gi.flags & TESSERA_GROUP_INFO_NO_RECORD) ? "no-record" :
		    "plain");
		return (0);
	}
	if (strcmp(argv[1], "scrub") == 0 && argc == 3) {
		struct tessera_ioc_scrub sc;
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		memset(&sc, 0, sizeof sc);
		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		if (ioctl(dfd, TESSERA_IOC_SCRUB, &sc) != 0) {
			perror("TESSERA_IOC_SCRUB");
			return (1);
		}
		printf("snapshots_retired=%ju packs_freed=%ju "
		    "packs_compacted=%ju blobs_dropped=%ju packs_young=%ju "
		    "zeroed_sectors=%ju journal_blocks=%ju\n",
		    (uintmax_t)sc.snapshots_retired,
		    (uintmax_t)sc.packs_freed, (uintmax_t)sc.packs_compacted,
		    (uintmax_t)sc.blobs_dropped, (uintmax_t)sc.packs_young,
		    (uintmax_t)sc.zeroed_sectors, (uintmax_t)sc.journal_blocks);
		return (0);
	}
	if (strcmp(argv[1], "quota-dump") == 0 && argc == 3) {
		int dfd = open(argv[2], O_RDONLY | O_DIRECTORY);

		if (dfd < 0) {
			perror(argv[2]);
			return (1);
		}
		/* TESSERA_IOC_QUOTA_DUMP: the listing goes to the console. */
		if (ioctl(dfd, _IO('T', 4)) != 0) {
			perror("TESSERA_IOC_QUOTA_DUMP");
			return (1);
		}
		return (0);
	}
	fd = open("/dev/" TESSERA_KEYRING_DEV, O_RDWR);
	if (fd < 0) {
		perror("/dev/" TESSERA_KEYRING_DEV);
		return (1);
	}
	int group_load = strcmp(argv[1], "load-group") == 0 &&
	    (argc == 6 || (argc == 7 && strcmp(argv[6], "restored") == 0));
	if (group_load || (strcmp(argv[1], "load") == 0 &&
	    (argc >= 5 && argc <= 7))) {
		struct tkey_load l;
		int kf;
		ssize_t n;

		memset(&l, 0, sizeof l);
		if (unhex16(argv[3], l.key_id) != 0 ||
		    unhex16(argv[4], l.scope_uuid) != 0) {
			fprintf(stderr, "key id and uuid: 32 hex digits\n");
			return (2);
		}
		if (group_load)
			l.scope_group = strtoull(argv[5], NULL, 0);
		else if (argc >= 6)
			l.high_water = strtoull(argv[5], NULL, 0);
		l.owner_uid = (uint32_t)getuid();
		strlcpy(l.owner_label, "dev", sizeof l.owner_label);
		kf = open(argv[2], O_RDONLY);
		if (kf < 0) {
			perror(argv[2]);
			return (1);
		}
		n = read(kf, l.key, sizeof l.key);
		if (n != (ssize_t)sizeof l.key || read(kf, &l.flags, 1) != 0) {
			fprintf(stderr, "%s: must be exactly 32 bytes\n", argv[2]);
			explicit_bzero(&l, sizeof l);
			return (1);
		}
		/* "older-ro": as arcad loads it once the person verified (§8). */
		l.flags = (!group_load && argc == 7 &&
		    strcmp(argv[6], "older-ro") == 0)
		    ? TKEY_LOAD_OLDER_RO : (group_load && argc == 7)
		    ? TKEY_LOAD_RESTORED : 0;
		close(kf);
		int r = ioctl(fd, TKEY_LOAD, &l);
		explicit_bzero(&l, sizeof l);
		if (r != 0) {
			perror("TKEY_LOAD");
			return (1);
		}
		printf("loaded\n");
	} else if (strcmp(argv[1], "drop") == 0 && argc == 3) {
		struct tkey_id d;

		if (unhex16(argv[2], d.key_id) != 0)
			usage();
		if (ioctl(fd, TKEY_DROP, &d) != 0) {
			perror("TKEY_DROP");
			return (1);
		}
		printf("dropped\n");
	} else if (strcmp(argv[1], "format") == 0 && (argc == 5 || argc == 6)) {
		struct tkey_format f;
		int dfd;

		memset(&f, 0, sizeof f);
		if (unhex16(argv[2], f.key_id) != 0 ||
		    unhex16(argv[3], f.uuid) != 0)
			usage();
		if (argc == 6)
			f.journal_sectors = strtoull(argv[5], NULL, 0);
		dfd = open(argv[4], O_RDWR);
		if (dfd < 0) {
			perror(argv[4]);
			return (1);
		}
		f.fd = dfd;
		if (ioctl(fd, TKEY_FORMAT, &f) != 0) {
			perror("TKEY_FORMAT");
			return (1);
		}
		close(dfd);
		printf("formatted\n");
	} else if (strcmp(argv[1], "gen") == 0 && argc == 3) {
		struct tkey_gen g;

		memset(&g, 0, sizeof g);
		if (unhex16(argv[2], g.key_id) != 0)
			usage();
		if (ioctl(fd, TKEY_GEN, &g) != 0) {
			perror("TKEY_GEN");
			return (1);
		}
		printf("%ju\n", (uintmax_t)g.generation);
	} else {
		usage();
	}
	close(fd);
	return (0);
}
