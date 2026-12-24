/*
 * tessera_keyring.c — the kernel keyring and /dev/tesserakeys
 * (docs/spec/tessera-encryption.md §4.3; ABI in tessera/keyring.h).
 *
 * arcad (or, in developer builds, tessera-keyload) loads a volume key for
 * one scope; a mount of that volume copies it out, derives its keys and
 * wipes the copy. The device is root:wheel 0600 here; devfs rules hand it to
 * _arca. A jailed process is refused whatever the permissions unless its
 * jail has allow.tessera_keys, which jaild gives arcad's jail alone (policy
 * [tessera_keys]): a devfs ruleset that failed to hide the node still does
 * not hand the keyring to another jail.
 */
#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/fcntl.h>
#include <sys/jail.h>
#include <sys/kernel.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/mount.h>
#include <sys/mutex.h>
#include <sys/priv.h>
#include <sys/proc.h>
#include <sys/sysctl.h>
#include <sys/ucred.h>
#include <machine/atomic.h>
#include <crypto/intake.h>

#include "tessera/crypt.h"
#include "tessera/error.h"
#include "tessera/keyring.h"

SYSCTL_DECL(_kern_tessera);

static MALLOC_DEFINE(M_TESSERA_KEYS, "tessera_keys", "Tessera keyring");

struct tkey {
	uint8_t  key_id[16];
	uint8_t  uuid[16];
	uint64_t group;
	uint8_t  key[32];
	uint64_t high_water;
	uint64_t committed;           /* highest generation noted */
	uint32_t flags;               /* TKEY_LOAD_* */
	uint32_t owner_uid;
	char     owner_label[32];
	int      used;
};

static struct tkey *ring;         /* TESSERA_KEYRING_MAX slots */
static u_int        ring_allow;   /* PR_ALLOW bit of allow.tessera_keys */
static struct mtx   ring_mtx;
static struct cdev *ring_dev;
static volatile uint64_t ring_epoch = 1;

struct fde_vol_binding {
	uint8_t  role;
	uint8_t  uuid[16];
	uint8_t  key_id[16];
	uint64_t high_water;
};

struct fde_kernel_state {
	uint8_t  active;
	uint8_t  exported;
	uint8_t  enc_suite;
	uint8_t  nvols;
	uint32_t flags;
	uint8_t  fde_key_id[16];
	uint8_t  fde_mk[32];
	struct fde_vol_binding vols[TESSERA_FDE_KBUF_MAX_VOLS];
	char     mode[16];
};

static struct fde_kernel_state *fde_state;
static int  tessera_fde_active_sysctl = 0;
static char tessera_fde_mode_sysctl[16] = "none";

SYSCTL_INT(_kern_tessera, OID_AUTO, fde_active, CTLFLAG_RD,
    &tessera_fde_active_sysctl, 0,
    "1 if Tessera FDE was unlocked at boot, 0 otherwise");
SYSCTL_STRING(_kern_tessera, OID_AUTO, fde_mode, CTLFLAG_RD,
    tessera_fde_mode_sysctl, sizeof(tessera_fde_mode_sysctl),
    "Tessera FDE boot unlock posture");

static const char *
fde_role_ascii(uint8_t role, size_t *out_len)
{
	switch (role) {
	case TESSERA_FDE_ROLE_ROOT:
		*out_len = 4;
		return ("root");
	case TESSERA_FDE_ROLE_ROOT_A:
		*out_len = 6;
		return ("root-a");
	case TESSERA_FDE_ROLE_ROOT_B:
		*out_len = 6;
		return ("root-b");
	case TESSERA_FDE_ROLE_DATA:
		*out_len = 4;
		return ("data");
	default:
		*out_len = 0;
		return (NULL);
	}
}

static int
fde_derive_vk(const uint8_t fde_mk[32], uint8_t role, const uint8_t uuid[16],
    uint8_t out_vk[32])
{
	static const uint8_t salt[] = "atrium-fde-vk/v1";
	uint8_t info[6 + 16];
	size_t rlen = 0;
	const char *rstr = fde_role_ascii(role, &rlen);

	if (rstr == NULL || rlen == 0 || rlen > 6)
		return (EINVAL);
	memcpy(info, rstr, rlen);
	memcpy(info + rlen, uuid, 16);
	int r = tessera_hkdf_sha256(salt, sizeof(salt) - 1, fde_mk, 32,
	    info, rlen + 16, out_vk, 32);
	explicit_bzero(info, sizeof(info));
	return (r == TESSERA_OK ? 0 : EIO);
}

static int
fde_derive_arca_bind(const uint8_t fde_mk[32], const uint8_t fde_key_id[16],
    uint8_t out_bind[32])
{
	static const uint8_t salt[] = "atrium-fde-v1";
	uint8_t info[9 + 16];

	memcpy(info, "arca-bind", 9);
	memcpy(info + 9, fde_key_id, 16);
	int r = tessera_hkdf_sha256(salt, sizeof(salt) - 1, fde_mk, 32,
	    info, sizeof(info), out_bind, 32);
	explicit_bzero(info, sizeof(info));
	return (r == TESSERA_OK ? 0 : EIO);
}

static void
fde_compute_mode(uint32_t flags, char out[16])
{
	const char *m = "none";

	if ((flags & TESSERA_FDE_KBUF_RECOVERED) != 0)
		m = "recovery";
	else if ((flags & TESSERA_FDE_KBUF_TPM_UNLOCKED) != 0)
		m = ((flags & TESSERA_FDE_KBUF_TPM_PIN) != 0)
		    ? "tpm-pin" : "tpm-sealed";
	else
		m = "passphrase";
	strlcpy(out, m, 16);
}

uint64_t
tessera_keyring_epoch(void)
{
	return (atomic_load_acq_64(&ring_epoch));
}

static struct tkey *
find_locked(const uint8_t key_id[16])
{
	mtx_assert(&ring_mtx, MA_OWNED);
	for (int i = 0; i < TESSERA_KEYRING_MAX; i++)
		if (ring[i].used && memcmp(ring[i].key_id, key_id, 16) == 0)
			return (&ring[i]);
	return (NULL);
}

static void
drop_slot(struct tkey *k)
{
	explicit_bzero(k, sizeof(*k));
}

static int
ring_load_locked(const uint8_t key_id[16], const uint8_t scope_uuid[16],
    uint64_t scope_group, const uint8_t key[32], uint64_t high_water,
    uint32_t flags, uint32_t owner_uid, const char *owner_label)
{
	struct tkey *k;

	mtx_assert(&ring_mtx, MA_OWNED);
	if (find_locked(key_id) != NULL)
		return (EEXIST);
	k = NULL;
	for (int i = 0; i < TESSERA_KEYRING_MAX; i++)
		if (!ring[i].used) {
			k = &ring[i];
			break;
		}
	if (k == NULL)
		return (ENOSPC);
	memcpy(k->key_id, key_id, 16);
	memcpy(k->uuid, scope_uuid, 16);
	k->group = scope_group;
	memcpy(k->key, key, 32);
	k->high_water = high_water;
	k->flags = flags;
	k->committed = 0;
	k->owner_uid = owner_uid;
	if (owner_label != NULL) {
		memcpy(k->owner_label, owner_label, sizeof(k->owner_label));
		k->owner_label[sizeof(k->owner_label) - 1] = '\0';
	} else {
		memset(k->owner_label, 0, sizeof(k->owner_label));
	}
	k->used = 1;
	atomic_add_rel_64(&ring_epoch, 1);
	return (0);
}

int
tessera_keyring_get(const uint8_t key_id[16], const uint8_t uuid[16],
    uint64_t group, uint8_t vk[32], uint64_t *high_water, uint32_t *flags)
{
	struct tkey *k;
	int error = ENOENT;

	if (ring == NULL)
		return (ENOENT);
	mtx_lock(&ring_mtx);
	k = find_locked(key_id);
	if (k != NULL && memcmp(k->uuid, uuid, 16) == 0 && k->group == group) {
		memcpy(vk, k->key, 32);
		if (high_water != NULL)
			*high_water = k->high_water;
		if (flags != NULL)
			*flags = k->flags;
		error = 0;
	}
	mtx_unlock(&ring_mtx);
	return (error);
}

int
tessera_keyring_restored(const uint8_t key_id[16], const uint8_t uuid[16],
    uint64_t group, int take)
{
	struct tkey *k;
	int error = EPERM;

	if (ring == NULL)
		return (EPERM);
	mtx_lock(&ring_mtx);
	k = find_locked(key_id);
	if (k != NULL && memcmp(k->uuid, uuid, 16) == 0 && k->group == group &&
	    (k->flags & TKEY_LOAD_RESTORED) != 0) {
		if (take)
			k->flags &= ~TKEY_LOAD_RESTORED;
		error = 0;
	}
	mtx_unlock(&ring_mtx);
	return (error);
}

void
tessera_keyring_note_gen(const uint8_t key_id[16], uint64_t gen)
{
	struct tkey *k;

	if (ring == NULL)
		return;
	mtx_lock(&ring_mtx);
	k = find_locked(key_id);
	if (k != NULL && gen > k->committed)
		k->committed = gen;
	mtx_unlock(&ring_mtx);
}

static int
ring_ioctl(struct cdev *dev, u_long cmd, caddr_t data, int fflag,
    struct thread *td)
{
	struct tkey *k;
	int error = 0;

	(void)dev;
	if (jailed(td->td_ucred) &&
	    (ring_allow == 0 || !prison_allow(td->td_ucred, ring_allow)))
		return (EPERM);
	switch (cmd) {
	case TKEY_LOAD: {
		struct tkey_load *l = (struct tkey_load *)data;

		if ((fflag & FWRITE) == 0) {
			error = EBADF;
		} else if ((l->flags & ~(TKEY_LOAD_OLDER_RO |
		    TKEY_LOAD_RESTORED)) != 0 ||
		    ((l->flags & TKEY_LOAD_RESTORED) != 0 &&
		    (l->scope_group == 0 ||
		    (l->flags & TKEY_LOAD_OLDER_RO) != 0))) {
			error = EINVAL;
		} else {
			mtx_lock(&ring_mtx);
			error = ring_load_locked(l->key_id, l->scope_uuid,
			    l->scope_group, l->key, l->high_water, l->flags,
			    l->owner_uid, l->owner_label);
			mtx_unlock(&ring_mtx);
			if (error == 0 && l->scope_group != 0)
				tessera_fs_group_loaded(l->scope_uuid,
				    l->scope_group);
		}
		/* the ioctl buffer is a kernel copy: don't leave the key in it */
		explicit_bzero(l->key, sizeof(l->key));
		break;
	}
	case TKEY_DROP: {
		struct tkey_id *d = (struct tkey_id *)data;
		uint8_t uuid[16];
		uint64_t group = 0;

		if ((fflag & FWRITE) == 0)
			return (EBADF);
		mtx_lock(&ring_mtx);
		k = find_locked(d->key_id);
		if (k != NULL) {
			memcpy(uuid, k->uuid, 16);
			group = k->group;
		}
		mtx_unlock(&ring_mtx);
		if (k == NULL) {
			error = ENOENT;
			break;
		}
		/* A key group's key (encryption §5.4, E4.4): its mounts write
		 * back and forget the group's plaintext while the key is still
		 * here, then wipe their keys once it is gone. */
		if (group != 0)
			tessera_fs_group_closing(uuid, group, 1);
		mtx_lock(&ring_mtx);
		k = find_locked(d->key_id);
		if (k != NULL) {
			drop_slot(k);
			atomic_add_rel_64(&ring_epoch, 1);
		} else
			error = ENOENT;
		mtx_unlock(&ring_mtx);
		if (group != 0)
			tessera_fs_group_closing(uuid, group, 0);
		break;
	}
	case TKEY_GEN: {
		struct tkey_gen *g = (struct tkey_gen *)data;

		mtx_lock(&ring_mtx);
		k = find_locked(g->key_id);
		if (k != NULL)
			g->generation = k->committed;
		else
			error = ENOENT;
		mtx_unlock(&ring_mtx);
		break;
	}
	case TKEY_FORMAT:
		/* dispensatord, unjailed root; never a jail, arcad's included. */
		if ((fflag & FWRITE) == 0)
			return (EBADF);
		if (jailed(td->td_ucred))
			return (EPERM);
		error = tessera_format_dev(td, (struct tkey_format *)data);
		break;
	case TKEY_FDE_GET_ARCA_BIND: {
		struct tkey_fde_bind *b = (struct tkey_fde_bind *)data;
		uint8_t mk[32], kid[16];
		uint32_t flags = 0;
		int act = 0;

		if (jailed(td->td_ucred)) {
			if (ring_allow == 0 ||
			    !prison_allow(td->td_ucred, ring_allow))
				return (EPERM);
		} else if (priv_check(td, PRIV_VFS_MOUNT) != 0) {
			return (EPERM);
		}
		mtx_lock(&ring_mtx);
		if (fde_state != NULL && fde_state->active) {
			act = 1;
			memcpy(mk, fde_state->fde_mk, 32);
			memcpy(kid, fde_state->fde_key_id, 16);
			flags = fde_state->flags;
		}
		mtx_unlock(&ring_mtx);
		if (!act) {
			explicit_bzero(mk, sizeof(mk));
			error = ENOENT;
			break;
		}
		memset(b, 0, sizeof(*b));
		memcpy(b->fde_key_id, kid, 16);
		b->flags = flags;
		error = fde_derive_arca_bind(mk, kid, b->k_arca_bind);
		explicit_bzero(mk, sizeof(mk));
		if (error != 0)
			explicit_bzero(b, sizeof(*b));
		break;
	}
	case TKEY_FDE_EXPORT_ONCE: {
		struct tkey_fde_export *ex = (struct tkey_fde_export *)data;

		if ((fflag & FWRITE) == 0)
			return (EBADF);
		if (jailed(td->td_ucred)) {
			if (ring_allow == 0 ||
			    !prison_allow(td->td_ucred, ring_allow))
				return (EPERM);
		} else if (priv_check(td, PRIV_VFS_MOUNT) != 0) {
			return (EPERM);
		}
		memset(ex, 0, sizeof(*ex));
		mtx_lock(&ring_mtx);
		if (fde_state == NULL || !fde_state->active) {
			error = ENOENT;
		} else if (fde_state->exported) {
			error = EALREADY;
		} else {
			memcpy(ex->fde_key_id, fde_state->fde_key_id, 16);
			memcpy(ex->fde_mk, fde_state->fde_mk, 32);
			ex->flags = fde_state->flags;
			ex->enc_suite = fde_state->enc_suite;
			fde_state->exported = 1;
		}
		mtx_unlock(&ring_mtx);
		break;
	}
	case TKEY_FORMAT_FDE_SLOT: {
		struct tkey_fde_format_slot *fs =
		    (struct tkey_fde_format_slot *)data;
		uint8_t mk[32], vk[32];
		uint32_t suite;
		int act = 0;

		if ((fflag & FWRITE) == 0)
			return (EBADF);
		if (jailed(td->td_ucred))
			return (EPERM);
		if (priv_check(td, PRIV_VFS_MOUNT) != 0)
			return (EPERM);
		if (fs->role < TESSERA_FDE_ROLE_ROOT ||
		    fs->role > TESSERA_FDE_ROLE_DATA)
			return (EINVAL);
		{
			uint8_t uz = 0, kz = 0;
			for (int i = 0; i < 16; i++) {
				uz |= fs->uuid[i];
				kz |= fs->key_id[i];
			}
			if (uz == 0 || kz == 0)
				return (EINVAL);
		}
		mtx_lock(&ring_mtx);
		if (fde_state != NULL && fde_state->active) {
			act = 1;
			memcpy(mk, fde_state->fde_mk, 32);
			suite = fs->suite != 0 ? fs->suite :
			    fde_state->enc_suite;
		}
		mtx_unlock(&ring_mtx);
		if (!act) {
			explicit_bzero(mk, sizeof(mk));
			error = ENOENT;
			break;
		}
		if (suite != TESSERA_SUITE_XAES_256_GCM &&
		    suite != TESSERA_SUITE_XCHACHA20_POLY1305) {
			explicit_bzero(mk, sizeof(mk));
			error = EINVAL;
			break;
		}
		error = fde_derive_vk(mk, fs->role, fs->uuid, vk);
		explicit_bzero(mk, sizeof(mk));
		if (error != 0) {
			explicit_bzero(vk, sizeof(vk));
			break;
		}
		mtx_lock(&ring_mtx);
		error = ring_load_locked(fs->key_id, fs->uuid, 0, vk,
		    fs->high_water, 0, 0, "fde-slot");
		mtx_unlock(&ring_mtx);
		explicit_bzero(vk, sizeof(vk));
		if (error != 0)
			break;

		struct tkey_format *tf = malloc(sizeof(*tf), M_TESSERA_KEYS,
		    M_WAITOK | M_ZERO);
		memcpy(tf->key_id, fs->key_id, 16);
		memcpy(tf->uuid, fs->uuid, 16);
		tf->total_sectors = fs->total_sectors;
		tf->journal_sectors = fs->journal_sectors;
		tf->fd = fs->fd;
		tf->suite = suite;
		tf->hash_alg = fs->hash_alg;
		tf->flags = 0;
		error = tessera_format_dev(td, tf);
		explicit_bzero(tf, sizeof(*tf));
		free(tf, M_TESSERA_KEYS);

		if (error == 0) {
			mtx_lock(&ring_mtx);
			if (fde_state != NULL && fde_state->active) {
				int idx = -1;
				for (int i = 0; i < fde_state->nvols; i++) {
					if (fde_state->vols[i].role == fs->role) {
						idx = i;
						break;
					}
				}
				if (idx < 0 && fde_state->nvols <
				    TESSERA_FDE_KBUF_MAX_VOLS)
					idx = fde_state->nvols++;
				if (idx >= 0) {
					fde_state->vols[idx].role = fs->role;
					memcpy(fde_state->vols[idx].uuid,
					    fs->uuid, 16);
					memcpy(fde_state->vols[idx].key_id,
					    fs->key_id, 16);
					fde_state->vols[idx].high_water =
					    fs->high_water;
				}
			}
			mtx_unlock(&ring_mtx);
		} else {
			mtx_lock(&ring_mtx);
			struct tkey *dk = find_locked(fs->key_id);
			if (dk != NULL) {
				drop_slot(dk);
				atomic_add_rel_64(&ring_epoch, 1);
			}
			mtx_unlock(&ring_mtx);
		}
		break;
	}
	case TKEY_FDE_STATUS: {
		struct tkey_fde_status *st = (struct tkey_fde_status *)data;

		memset(st, 0, sizeof(*st));
		mtx_lock(&ring_mtx);
		if (fde_state != NULL && fde_state->active) {
			st->active = 1;
			st->enc_suite = fde_state->enc_suite;
			st->nvols = fde_state->nvols;
			st->exported = fde_state->exported;
			st->flags = fde_state->flags;
			memcpy(st->fde_key_id, fde_state->fde_key_id, 16);
			strlcpy(st->mode, fde_state->mode, sizeof(st->mode));
		} else {
			strlcpy(st->mode, "none", sizeof(st->mode));
		}
		mtx_unlock(&ring_mtx);
		break;
	}
	default:
		error = ENOTTY;
	}
	return (error);
}

static struct cdevsw ring_cdevsw = {
	.d_version = D_VERSION,
	.d_ioctl   = ring_ioctl,
	.d_name    = TESSERA_KEYRING_DEV,
};

static void
tessera_keyring_fde_ingest(void)
{
	struct keybuf *kb;
	uint8_t vk[32];

	kb = get_keybuf();
	if (kb == NULL || kb->kb_nents == 0 || kb->kb_nents > 64)
		return;

	for (unsigned int i = 0; i < kb->kb_nents; i++) {
		struct keybuf_ent *ent = &kb->kb_ents[i];
		struct tessera_fde_keybuf fk;
		size_t rlen = 0;

		if (ent->ke_type != KEYBUF_TYPE_TESSERA_FDE)
			continue;

		memcpy(&fk, ent->ke_data, sizeof(fk));
		/* Immediately wipe boot metadata copy regardless of outcome. */
		explicit_bzero(ent->ke_data, sizeof(ent->ke_data));
		ent->ke_type = KEYBUF_TYPE_NONE;

		if (memcmp(fk.magic, TESSERA_FDE_KBUF_MAGIC, 8) == 0 &&
		    (fk.flags & TESSERA_FDE_KBUF_ROOT_REQUIRED) != 0)
			atrium_fde_root_required = 1;

		if (memcmp(fk.magic, TESSERA_FDE_KBUF_MAGIC, 8) != 0 ||
		    fk.version != TESSERA_FDE_KBUF_VERSION ||
		    fk.nvols == 0 || fk.nvols > TESSERA_FDE_KBUF_MAX_VOLS ||
		    (fk.enc_suite != TESSERA_SUITE_XAES_256_GCM &&
		     fk.enc_suite != TESSERA_SUITE_XCHACHA20_POLY1305)) {
			printf("tessera_fs: invalid TESSFDE1 keybuf ignored\n");
			explicit_bzero(&fk, sizeof(fk));
			continue;
		}

		mtx_lock(&ring_mtx);
		if (fde_state != NULL && !fde_state->active) {
			fde_state->active = 1;
			fde_state->exported = 0;
			fde_state->enc_suite = fk.enc_suite;
			fde_state->nvols = fk.nvols;
			fde_state->flags = fk.flags;
			memcpy(fde_state->fde_key_id, fk.fde_key_id, 16);
			memcpy(fde_state->fde_mk, fk.fde_mk, 32);
			fde_compute_mode(fk.flags, fde_state->mode);
			for (uint8_t v = 0; v < fk.nvols; v++) {
				fde_state->vols[v].role = fk.vols[v].role;
				memcpy(fde_state->vols[v].uuid,
				    fk.vols[v].uuid, 16);
				memcpy(fde_state->vols[v].key_id,
				    fk.vols[v].key_id, 16);
				fde_state->vols[v].high_water =
				    fk.vols[v].high_water;
				if (fde_role_ascii(fk.vols[v].role, &rlen) !=
				    NULL &&
				    fde_derive_vk(fk.fde_mk, fk.vols[v].role,
				    fk.vols[v].uuid, vk) == 0) {
					(void)ring_load_locked(
					    fk.vols[v].key_id, fk.vols[v].uuid,
					    0, vk, fk.vols[v].high_water, 0,
					    0, "fde-boot");
					explicit_bzero(vk, sizeof(vk));
				}
			}
		}
		mtx_unlock(&ring_mtx);

		if ((fk.flags & TESSERA_FDE_KBUF_ROOT_REQUIRED) != 0)
			atrium_fde_root_required = 1;
		tessera_fde_active_sysctl = 1;
		fde_compute_mode(fk.flags, tessera_fde_mode_sysctl);
		printf("tessera_fs: FDE boot keybuf ingested (mode=%s, "
		    "vols=%u, suite=%u)\n", tessera_fde_mode_sysctl,
		    (unsigned)fk.nvols, (unsigned)fk.enc_suite);
		explicit_bzero(&fk, sizeof(fk));
	}
}

int
tessera_keyring_fde_active(void)
{
	int act = 0;

	if (fde_state == NULL)
		return (0);
	mtx_lock(&ring_mtx);
	act = fde_state->active ? 1 : 0;
	mtx_unlock(&ring_mtx);
	return (act);
}

int
tessera_keyring_fde_check_mount(int is_rootfs, const char *fspath,
    int is_sealed, const uint8_t uuid[16])
{
	int err = 0;

	if (fde_state == NULL)
		return (0);
	mtx_lock(&ring_mtx);
	if (!fde_state->active) {
		mtx_unlock(&ring_mtx);
		return (0);
	}
	if (is_rootfs &&
	    (fde_state->flags & TESSERA_FDE_KBUF_ROOT_REQUIRED) != 0) {
		if (!is_sealed) {
			printf("tessera_fs: FDE root required; refusing "
			    "unsealed rootfs\n");
			err = EACCES;
		} else {
			int matched = 0;
			for (uint8_t i = 0; i < fde_state->nvols; i++) {
				uint8_t r = fde_state->vols[i].role;
				if ((r == TESSERA_FDE_ROLE_ROOT ||
				     r == TESSERA_FDE_ROLE_ROOT_A ||
				     r == TESSERA_FDE_ROLE_ROOT_B) &&
				    memcmp(fde_state->vols[i].uuid, uuid, 16) ==
				    0) {
					matched = 1;
					break;
				}
			}
			if (!matched) {
				printf("tessera_fs: FDE root UUID mismatch; "
				    "refusing root mount\n");
				err = EACCES;
			}
		}
	} else if (!is_rootfs && fspath != NULL &&
	    strcmp(fspath, "/var") == 0) {
		int has_data = 0, matched = 0;
		for (uint8_t i = 0; i < fde_state->nvols; i++) {
			if (fde_state->vols[i].role == TESSERA_FDE_ROLE_DATA) {
				has_data = 1;
				if (is_sealed &&
				    memcmp(fde_state->vols[i].uuid, uuid, 16) ==
				    0)
					matched = 1;
				break;
			}
		}
		if (has_data && !matched) {
			printf("tessera_fs: FDE /var must be sealed with "
			    "bound data UUID; refusing mount\n");
			err = EACCES;
		}
	}
	mtx_unlock(&ring_mtx);
	return (err);
}

int
tessera_keyring_init(void)
{
	struct make_dev_args a;
	int error;

	ring = malloc(sizeof(*ring) * TESSERA_KEYRING_MAX, M_TESSERA_KEYS,
	    M_WAITOK | M_ZERO);
	fde_state = malloc(sizeof(*fde_state), M_TESSERA_KEYS,
	    M_WAITOK | M_ZERO);
	strlcpy(fde_state->mode, "none", sizeof(fde_state->mode));
	/* The jail parameter stays registered after unload (the kernel has no
	 * way to remove one); a reload finds the same bit. */
	ring_allow = prison_add_allow(NULL, "tessera_keys", NULL,
	    "Allow the Tessera keyring (/dev/tesserakeys) in the jail");
	mtx_init(&ring_mtx, "tessera_keys", NULL, MTX_DEF);
	tessera_keyring_fde_ingest();
	make_dev_args_init(&a);
	a.mda_flags = MAKEDEV_WAITOK | MAKEDEV_CHECKNAME;
	a.mda_devsw = &ring_cdevsw;
	a.mda_uid = UID_ROOT;
	a.mda_gid = GID_WHEEL;
	a.mda_mode = 0600;
	error = make_dev_s(&a, &ring_dev, TESSERA_KEYRING_DEV);
	if (error != 0) {
		printf("tessera_fs: /dev/%s: %d\n", TESSERA_KEYRING_DEV, error);
		ring_dev = NULL;
	}
	return (error);
}

void
tessera_keyring_fini(void)
{
	if (ring_dev != NULL) {
		destroy_dev(ring_dev);    /* waits out running ioctls */
		ring_dev = NULL;
	}
	if (ring == NULL)
		return;
	mtx_lock(&ring_mtx);
	explicit_bzero(ring, sizeof(*ring) * TESSERA_KEYRING_MAX);
	if (fde_state != NULL)
		explicit_bzero(fde_state, sizeof(*fde_state));
	mtx_unlock(&ring_mtx);
	mtx_destroy(&ring_mtx);
	free(ring, M_TESSERA_KEYS);
	ring = NULL;
	if (fde_state != NULL) {
		free(fde_state, M_TESSERA_KEYS);
		fde_state = NULL;
	}
	tessera_fde_active_sysctl = 0;
	strlcpy(tessera_fde_mode_sysctl, "none",
	    sizeof(tessera_fde_mode_sysctl));
}
