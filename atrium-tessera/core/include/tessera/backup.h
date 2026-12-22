/*
 * Backup copies (backup.md §12): the ioctls of /dev/tessera_backup, for
 * horreumd. The device is visible only in horreumd's jail (a devfs rule)
 * and answers only a jail with allow.tessera_backup, or unjailed root.
 * A session is one open of the device; it ends when the descriptor closes.
 */
#ifndef TESSERA_BACKUP_H
#define TESSERA_BACKUP_H

#ifndef _KERNEL
#include <stdint.h>
#endif
#include <sys/ioccom.h>

#define TESSERA_BACKUP_DEV       "tessera_backup"
#define TESSERA_BACKUP_SESSIONS  4u      /* opens at once */

/* Copy one persona's domain from a live volume to a backup disk that has
 * adopted its group (TESSERA_IOC_GROUP_ADOPT): one commit of the source (its
 * records copied out under the gate, its packs kept from GC) copied in the
 * kernel, sealed, against the disk's newest version
 * (backup.md §12.9). The first call starts the copy and answers EAGAIN;
 * later calls with the same arguments wait up to a second and answer
 * EAGAIN while it runs (out fields are written only with 0). 0: the version
 * is recorded (generation, blobs and bytes copied). EPERM: the domain has no
 * key group, or the disk hasn't adopted it from this volume; EACCES: the
 * group's key isn't loaded on either; EINVAL: the source is a backup disk,
 * the target isn't one, or the disk keeps the group's domain with another
 * salt; EALREADY: the snapshot is no newer than the disk's newest version;
 * EBUSY: other arguments while a copy runs on this open, or no free slot;
 * ETIMEDOUT: the session's hour; E2BIG: past kern.tessera.backup_max_nodes,
 * or the domain's records past kern.tessera.backup_max_bytes;
 * ENXIO: a volume is being unmounted. Closing the descriptor cancels it. */
struct tessera_bk_copy {
	uint8_t  src_uuid[16];
	uint64_t domain;
	uint8_t  dst_uuid[16];
	uint64_t generation;          /* out */
	uint64_t blobs;               /* out: sent so far */
	uint64_t bytes;               /* out: sealed bytes sent so far */
};
#define TESSERA_BK_COPY     _IOWR('B', 1, struct tessera_bk_copy)

/* The versions of one domain of a group on a backup disk (the domain by
 * its id on the origin volume, as BK_COPY named it), newest first, and the
 * disk's size and free space in bytes (for horreumd's retention). */
struct tessera_bk_version {
	uint64_t generation;
	uint64_t time_ns;
	uint8_t  set[32];             /* the version's INODE_SET id */
};
struct tessera_bk_list {
	uint8_t  vol_uuid[16];
	uint64_t group;
	uint64_t domain;
	uint32_t cap;                 /* entries `out` holds, at most 4096 */
	uint32_t n;                   /* out */
	struct tessera_bk_version *out;
	uint64_t vol_bytes;           /* out */
	uint64_t vol_free;            /* out */
};
#define TESSERA_BK_LIST     _IOWR('B', 2, struct tessera_bk_list)

/* Drop a version (its GC root). Only while the group's key is loaded
 * (B1-L1); never the newest complete one. */
struct tessera_bk_retire {
	uint8_t  vol_uuid[16];
	uint64_t group;
	uint64_t domain;
	uint64_t generation;
};
#define TESSERA_BK_RETIRE   _IOW('B', 3, struct tessera_bk_retire)

/* Restore a version into an empty directory the person chose (backup.md
 * §12.5). The first call takes dir_fd, which must carry only CAP_FSTAT (a
 * kept copy can't look up or open what is restored), and closes it in the caller's table; it
 * starts the restore and answers EAGAIN, and later calls with the same
 * vol_uuid, group and generation wait up to a second and answer EAGAIN
 * while it runs, as BK_COPY. 0: the folder holds the version (inodes:
 * records written). ENOTCAPABLE: the descriptor has other rights; ENOTDIR:
 * not a live directory; EINVAL: the folder's volume is a backup disk or
 * read-only, or the source isn't a backup disk, or the domain's salt or
 * dedup policy isn't the version's; EPERM: the folder isn't in a domain of
 * the group (or is the domain's root), isn't owned by the domain root's
 * uid, or the group's key uuid differs; EACCES: the group's key isn't
 * loaded; ENOENT: no such version, or the folder went; ENOTEMPTY; EDQUOT;
 * ENOSPC: no inode numbers left; and BK_COPY's ETIMEDOUT, E2BIG, ENXIO,
 * EBUSY. Owners come from the domain root's record; nothing is named
 * until the one commit at the end, so a failure leaves the folder empty. */
struct tessera_bk_restore {
	uint8_t  vol_uuid[16];
	uint64_t group;
	uint64_t domain;
	uint64_t generation;
	int32_t  dir_fd;
	uint32_t pad;
	uint64_t inodes;              /* out (with 0): records written */
};
#define TESSERA_BK_RESTORE  _IOWR('B', 4, struct tessera_bk_restore)

#endif
