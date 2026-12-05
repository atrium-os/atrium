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

#ifndef _ATRIUM_KSIG_H_
#define _ATRIUM_KSIG_H_

#ifdef _KERNEL
#include <sys/types.h>
#else
#include <stddef.h>
#include <stdint.h>
#endif

#define ATRIUM_KSIG_MAX_KEYS    8U
#define ATRIUM_KSIG_KEY_ID_MAX  64U
#define ATRIUM_KSIG_PUBKEY_MAX  65U

struct atrium_ksig_boot_key {
	uint8_t  key_id[ATRIUM_KSIG_KEY_ID_MAX];
	uint16_t key_id_len;
	uint8_t  pubkey[ATRIUM_KSIG_PUBKEY_MAX];
	uint16_t pubkey_len;
};

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct atrium_ksig_boot_key) == 134,
    "atrium_ksig_boot_key layout mismatch");
#endif

/*
 * Replace the active pinned boot public-key set.
 * Returns 0 on success or a FreeBSD errno (EINVAL on bad key/count).
 */
int atrium_ksig_set_boot_keys(const struct atrium_ksig_boot_key *keys,
    size_t count);

/*
 * Return the number of currently pinned boot keys.
 */
size_t atrium_ksig_boot_key_count(void);

/*
 * Byte size and alignment of caller-allocated (heap) verification workspace.
 * FreeBSD kmod callers allocate this via malloc(..., M_WAITOK | M_ZERO)
 * to keep verification well below the 16 KiB arm64 kernel stack ceiling.
 */
size_t atrium_ksig_workspace_size(void);
size_t atrium_ksig_workspace_align(void);

/*
 * Verify a signed KLP envelope ("atrium-klp-sig/1") and ELF payload using a
 * caller-supplied heap workspace of at least atrium_ksig_workspace_size() bytes.
 */
int atrium_ksig_verify_klp_ws(const uint8_t *elf, size_t elf_len,
    const uint8_t *sig, size_t sig_len, const char *target_name,
    const uint8_t *target_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch,
    void *ws, size_t ws_len);

/*
 * Verify a signed KLP envelope ("atrium-klp-sig/1") and ELF payload.
 * Matches klp_verify_fn_t in <sys/klp.h>.
 */
int atrium_ksig_verify_klp(const uint8_t *elf, size_t elf_len,
    const uint8_t *sig, size_t sig_len, const char *target_name,
    const uint8_t *target_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch);

/*
 * Verify a signed KMOD envelope ("atrium-klp-sig/1", kind = 2) and .ko payload
 * using a caller-supplied heap workspace of at least
 * atrium_ksig_workspace_size() bytes.
 *
 * Basename rule: `path` is reduced to its final component (after the last '/'),
 * validated as a non-empty token (not "." or ".."), and matched against the
 * envelope's `target_name` with optional ".ko" suffix normalization (e.g.
 * "/boot/modules/hospes_trap.ko" matches "hospes_trap.ko" or "hospes_trap",
 * and "/tmp/fresco" matches "fresco" or "fresco.ko"). Rejects mismatched stems,
 * extra extensions (e.g. "fresco.ko.bak"), trailing '/', empty basenames, or
 * patch_epoch < min_epoch.
 */
int atrium_ksig_verify_kld_ws(const char *path, const uint8_t *ko_bytes,
    size_t ko_len, const uint8_t *sig_bytes, size_t sig_len,
    const uint8_t *ko_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch,
    void *ws, size_t ws_len);

/*
 * Verify a signed KMOD envelope ("atrium-klp-sig/1", kind = 2) and .ko payload.
 * Matches kld_verify_fn_t in <sys/klp.h>.
 */
int atrium_ksig_verify_kld(const char *path, const uint8_t *ko_bytes,
    size_t ko_len, const uint8_t *sig_bytes, size_t sig_len,
    const uint8_t *ko_build_id, size_t build_id_len,
    uint64_t min_epoch, uint64_t *out_epoch);

#endif /* !_ATRIUM_KSIG_H_ */
