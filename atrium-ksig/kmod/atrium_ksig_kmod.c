/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * Copyright (c) 2026 The Atrium Project
 * All rights reserved.
 *
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions
 * are met:
 * 1. Redistributions of source code must retain the above copyright
 *    notice, this list of conditions and the following disclaimer.
 * 2. Redistributions in binary form must reproduce the above copyright
 *    notice, this list of conditions and the following disclaimer in the
 *    documentation and/or other materials provided with the distribution.
 *
 * THIS SOFTWARE IS PROVIDED BY THE AUTHOR AND CONTRIBUTORS ``AS IS'' AND
 * ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
 * IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
 * ARE DISCLAIMED.  IN NO EVENT SHALL THE AUTHOR OR CONTRIBUTORS BE LIABLE
 * FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 * DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS
 * OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
 * HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
 * LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
 * OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
 * SUCH DAMAGE.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/kernel.h>
#include <sys/klp.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/module.h>
#include <sys/sx.h>
#include <sys/sysctl.h>
#include <machine/atomic.h>

#include "atrium_ksig.h"

#define KSIG_TUNABLE_MAX	2048U
#define KSIG_SEC1_COMP_BYTES	33U
#define KSIG_SEC1_UNCOMP_BYTES	65U

static MALLOC_DEFINE(M_ATRIUM_KSIG, "atrium_ksig",
    "Atrium KLP ECDSA P-256 signature verifier");

/*
 * Serializes all Rust KEY_STORE access (boot key loads/clears, sysctl reads,
 * and verification calls) under a sleepable sx lock so the Rust SpinMutex is
 * never contended under kernel preemption. Lock order: klp_verifier_sx -> ksig_lock.
 */
static struct sx ksig_lock;
SX_SYSINIT(ksig_lock, &ksig_lock, "atrium_ksig");

#ifdef ATRIUM_KSIG_BUILTIN_KEYS_H
#include "atrium_boot_keys.h"
#else
static const struct atrium_ksig_boot_key *const builtin_boot_keys = NULL;
static const size_t builtin_boot_key_count = 0;
#endif

static volatile uint32_t ksig_registered;
static volatile uint32_t ksig_kld_registered;
static volatile uint32_t ksig_verifies_ok;
static volatile uint32_t ksig_verifies_fail;

SYSCTL_NODE(_kern, OID_AUTO, atrium_ksig, CTLFLAG_RD | CTLFLAG_MPSAFE, 0,
    "Atrium KLP/KLD in-kernel signature verifier");

static int
ksig_sysctl_key_count(SYSCTL_HANDLER_ARGS)
{
	uint32_t count;

	sx_xlock(&ksig_lock);
	count = (uint32_t)atrium_ksig_boot_key_count();
	sx_xunlock(&ksig_lock);

	return (sysctl_handle_32(oidp, &count, 0, req));
}

SYSCTL_PROC(_kern_atrium_ksig, OID_AUTO, key_count,
    CTLTYPE_U32 | CTLFLAG_RD | CTLFLAG_MPSAFE, NULL, 0,
    ksig_sysctl_key_count, "IU", "Number of pinned boot public keys");

static int
ksig_sysctl_u32(SYSCTL_HANDLER_ARGS)
{
	uint32_t val = atomic_load_acq_32((volatile uint32_t *)arg1);

	return (sysctl_handle_32(oidp, &val, 0, req));
}

SYSCTL_PROC(_kern_atrium_ksig, OID_AUTO, registered,
    CTLTYPE_U32 | CTLFLAG_RD | CTLFLAG_MPSAFE,
    __DEVOLATILE(void *, &ksig_registered), 0,
    ksig_sysctl_u32, "IU", "Whether verifier is registered with kern_klp");

SYSCTL_PROC(_kern_atrium_ksig, OID_AUTO, kld_registered,
    CTLTYPE_U32 | CTLFLAG_RD | CTLFLAG_MPSAFE,
    __DEVOLATILE(void *, &ksig_kld_registered), 0,
    ksig_sysctl_u32, "IU", "Whether verifier is registered with kern_linker");

SYSCTL_PROC(_kern_atrium_ksig, OID_AUTO, verifies_ok,
    CTLTYPE_U32 | CTLFLAG_RD | CTLFLAG_MPSAFE,
    __DEVOLATILE(void *, &ksig_verifies_ok), 0,
    ksig_sysctl_u32, "IU", "Successful KLP signature verifications");

SYSCTL_PROC(_kern_atrium_ksig, OID_AUTO, verifies_fail,
    CTLTYPE_U32 | CTLFLAG_RD | CTLFLAG_MPSAFE,
    __DEVOLATILE(void *, &ksig_verifies_fail), 0,
    ksig_sysctl_u32, "IU", "Failed KLP signature verifications");

static int
ksig_hex_nibble(char ch)
{
	if (ch >= '0' && ch <= '9')
		return (ch - '0');
	if (ch >= 'a' && ch <= 'f')
		return (10 + (ch - 'a'));
	return (-1);
}

static int
ksig_parse_one_tunable_key(const char *tok, size_t tok_len,
    struct atrium_ksig_boot_key *out)
{
	const char *colon = NULL;
	size_t id_len, pk_hex_len, pk_len, i;

	if (tok_len == 0)
		return (EINVAL);

	for (i = 0; i < tok_len; i++) {
		if (tok[i] == ':') {
			if (colon != NULL)
				return (EINVAL);
			colon = &tok[i];
		}
	}
	if (colon == NULL)
		return (EINVAL);

	id_len = (size_t)(colon - tok);
	pk_hex_len = tok_len - id_len - 1;
	if (id_len == 0 || id_len > ATRIUM_KSIG_KEY_ID_MAX)
		return (EINVAL);
	if (pk_hex_len != KSIG_SEC1_COMP_BYTES * 2 &&
	    pk_hex_len != KSIG_SEC1_UNCOMP_BYTES * 2)
		return (EINVAL);

	memset(out, 0, sizeof(*out));
	for (i = 0; i < id_len; i++) {
		if (ksig_hex_nibble(tok[i]) < 0)
			return (EINVAL);
		out->key_id[i] = (uint8_t)tok[i];
	}
	out->key_id_len = (uint16_t)id_len;

	pk_len = pk_hex_len / 2;
	for (i = 0; i < pk_len; i++) {
		int hi = ksig_hex_nibble(colon[1 + 2 * i]);
		int lo = ksig_hex_nibble(colon[1 + 2 * i + 1]);

		if (hi < 0 || lo < 0)
			return (EINVAL);
		out->pubkey[i] = (uint8_t)((hi << 4) | lo);
	}
	out->pubkey_len = (uint16_t)pk_len;

	return (0);
}

static int
ksig_load_boot_keys(void)
{
	struct atrium_ksig_boot_key *keys;
	char *tunable;
	size_t count = 0;
	int error = 0;

	if (builtin_boot_key_count > ATRIUM_KSIG_MAX_KEYS)
		return (EINVAL);

	keys = malloc(sizeof(*keys) * ATRIUM_KSIG_MAX_KEYS, M_ATRIUM_KSIG,
	    M_WAITOK | M_ZERO);
	tunable = malloc(KSIG_TUNABLE_MAX, M_ATRIUM_KSIG, M_WAITOK | M_ZERO);

	if (builtin_boot_key_count > 0 && builtin_boot_keys != NULL) {
		memcpy(keys, builtin_boot_keys,
		    sizeof(*keys) * builtin_boot_key_count);
		count = builtin_boot_key_count;
	}

	if (TUNABLE_STR_FETCH("kern.klp.boot_keys", tunable, KSIG_TUNABLE_MAX) ||
	    TUNABLE_STR_FETCH("kern.kld.boot_keys", tunable, KSIG_TUNABLE_MAX)) {
		size_t tlen = strnlen(tunable, KSIG_TUNABLE_MAX);
		size_t start = 0;

		if (tlen >= KSIG_TUNABLE_MAX) {
			error = EINVAL;
			goto out;
		}
		if (tlen > 0) {
			for (size_t pos = 0; pos <= tlen; pos++) {
				if (pos == tlen || tunable[pos] == ',') {
					if (count >= ATRIUM_KSIG_MAX_KEYS) {
						error = EINVAL;
						goto out;
					}
					error = ksig_parse_one_tunable_key(
					    &tunable[start], pos - start,
					    &keys[count]);
					if (error != 0)
						goto out;
					count++;
					start = pos + 1;
				}
			}
		}
	}

	sx_xlock(&ksig_lock);
	error = atrium_ksig_set_boot_keys(count > 0 ? keys : NULL, count);
	sx_xunlock(&ksig_lock);

out:
	explicit_bzero(keys, sizeof(*keys) * ATRIUM_KSIG_MAX_KEYS);
	explicit_bzero(tunable, KSIG_TUNABLE_MAX);
	free(tunable, M_ATRIUM_KSIG);
	free(keys, M_ATRIUM_KSIG);
	return (error);
}

/*
 * klp_verify_fn_t trampoline registered with kern_klp.c.
 * Heap-allocates the ECC/SHA scratch workspace to stay well within arm64's
 * 16 KiB kernel stack budget.
 */
static int
ksig_verify_wrapper(const uint8_t *elf, size_t elf_len,
    const uint8_t *sig, size_t sig_len, const char *target_name,
    const uint8_t *target_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch)
{
	size_t ws_len = atrium_ksig_workspace_size();
	void *ws;
	int rc;

	if (out_epoch == NULL || ws_len == 0)
		return (EINVAL);

	ws = malloc(ws_len, M_ATRIUM_KSIG, M_WAITOK | M_ZERO);
	sx_xlock(&ksig_lock);
	rc = atrium_ksig_verify_klp_ws(elf, elf_len, sig, sig_len, target_name,
	    target_build_id, build_id_len, min_epoch, out_epoch, ws, ws_len);
	sx_xunlock(&ksig_lock);
	explicit_bzero(ws, ws_len);
	free(ws, M_ATRIUM_KSIG);

	if (rc == 0)
		atomic_add_32(&ksig_verifies_ok, 1);
	else
		atomic_add_32(&ksig_verifies_fail, 1);

	return (rc);
}

/*
 * kld_verify_fn_t trampoline registered with kern_linker.c.
 * Heap-allocates the ECC/SHA scratch workspace to stay well within arm64's
 * 16 KiB kernel stack budget.
 */
static int
ksig_verify_kld_wrapper(const char *path, const uint8_t *ko_bytes,
    size_t ko_len, const uint8_t *sig_bytes, size_t sig_len,
    const uint8_t *ko_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch)
{
	size_t ws_len = atrium_ksig_workspace_size();
	void *ws;
	int rc;

	if (out_epoch == NULL || ws_len == 0)
		return (EINVAL);

	ws = malloc(ws_len, M_ATRIUM_KSIG, M_WAITOK | M_ZERO);
	sx_xlock(&ksig_lock);
	rc = atrium_ksig_verify_kld_ws(path, ko_bytes, ko_len, sig_bytes,
	    sig_len, ko_build_id, build_id_len, min_epoch, out_epoch,
	    ws, ws_len);
	sx_xunlock(&ksig_lock);
	explicit_bzero(ws, ws_len);
	free(ws, M_ATRIUM_KSIG);

	if (rc == 0)
		atomic_add_32(&ksig_verifies_ok, 1);
	else
		atomic_add_32(&ksig_verifies_fail, 1);

	return (rc);
}

static int
ksig_require_sig_active(const char *sysctl_name)
{
	char namebuf[32];
	uint32_t u32_val = 0;
	int int_val = 0;
	size_t sz;
	int error;

	strlcpy(namebuf, sysctl_name, sizeof(namebuf));
	if (strcmp(sysctl_name, "kern.klp.require_sig") == 0) {
		sz = sizeof(u32_val);
		error = kernel_sysctlbyname(curthread, namebuf, &u32_val, &sz,
		    NULL, 0, NULL, 0);
		if (error == ENOENT)
			return (0);
		if (error != 0)
			return (1);
		return (u32_val != 0 ? 1 : 0);
	}

	sz = sizeof(int_val);
	error = kernel_sysctlbyname(curthread, namebuf, &int_val, &sz,
	    NULL, 0, NULL, 0);
	if (error == ENOENT)
		return (0);
	if (error != 0)
		return (1);
	return (int_val != 0 ? 1 : 0);
}

static int
atrium_ksig_modevent(module_t mod __unused, int type, void *data __unused)
{
	size_t count;
	int error = 0;

	switch (type) {
	case MOD_LOAD:
		error = ksig_load_boot_keys();
		if (error != 0) {
			sx_xlock(&ksig_lock);
			atrium_ksig_set_boot_keys(NULL, 0);
			sx_xunlock(&ksig_lock);
			printf("atrium_ksig: failed to load boot keys (%d)\n",
			    error);
			return (error);
		}
		error = klp_register_verifier(ksig_verify_wrapper);
		if (error != 0) {
			sx_xlock(&ksig_lock);
			atrium_ksig_set_boot_keys(NULL, 0);
			sx_xunlock(&ksig_lock);
			printf("atrium_ksig: klp_register_verifier failed (%d)\n",
			    error);
			return (error);
		}
		error = kld_register_verifier(ksig_verify_kld_wrapper);
		if (error != 0) {
			(void)klp_unregister_verifier(ksig_verify_wrapper);
			sx_xlock(&ksig_lock);
			atrium_ksig_set_boot_keys(NULL, 0);
			sx_xunlock(&ksig_lock);
			printf("atrium_ksig: kld_register_verifier failed (%d)\n",
			    error);
			return (error);
		}
		atomic_store_rel_32(&ksig_registered, 1);
		atomic_store_rel_32(&ksig_kld_registered, 1);
		sx_xlock(&ksig_lock);
		count = atrium_ksig_boot_key_count();
		sx_xunlock(&ksig_lock);
		printf("atrium_ksig: registered KLP+KLD verifiers (%zu pinned key(s))\n",
		    count);
		break;

	case MOD_UNLOAD:
		if (ksig_require_sig_active("kern.kld.require_sig") ||
		    ksig_require_sig_active("kern.klp.require_sig"))
			return (EBUSY);
		if (atomic_load_acq_32(&ksig_kld_registered) != 0) {
			error = kld_unregister_verifier(ksig_verify_kld_wrapper);
			if (error != 0)
				return (error);
			atomic_store_rel_32(&ksig_kld_registered, 0);
		}
		if (atomic_load_acq_32(&ksig_registered) != 0) {
			error = klp_unregister_verifier(ksig_verify_wrapper);
			if (error != 0) {
				if (kld_register_verifier(
				    ksig_verify_kld_wrapper) == 0)
					atomic_store_rel_32(
					    &ksig_kld_registered, 1);
				return (error);
			}
			atomic_store_rel_32(&ksig_registered, 0);
		}
		sx_xlock(&ksig_lock);
		atrium_ksig_set_boot_keys(NULL, 0);
		sx_xunlock(&ksig_lock);
		printf("atrium_ksig: unregistered KLP+KLD verifiers\n");
		break;

	case MOD_QUIESCE:
	case MOD_SHUTDOWN:
		break;

	default:
		error = EOPNOTSUPP;
		break;
	}

	return (error);
}

static moduledata_t atrium_ksig_mod = {
	"atrium_ksig",
	atrium_ksig_modevent,
	NULL
};

DECLARE_MODULE(atrium_ksig, atrium_ksig_mod, SI_SUB_KLD, SI_ORDER_ANY);
MODULE_VERSION(atrium_ksig, 1);
