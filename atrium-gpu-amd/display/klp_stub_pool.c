/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * Copyright (c) 2026 The Atrium Project
 *
 * Reserve a 16 KiB executable stub pool (.klp_stub_pool) within +/-128 MiB of
 * atrium_gpu_amd_display.ko .text for arm64 kernel live-patch (KLP) veneers.
 */

#ifdef __aarch64__
extern char klp_stub_pool_start[];
extern char klp_stub_pool_end[];

__asm__(
    ".section .klp_stub_pool, \"ax\", @progbits\n"
    ".balign 4096\n"
    ".globl klp_stub_pool_start\n"
    "klp_stub_pool_start:\n"
    ".zero 16384\n"
    ".globl klp_stub_pool_end\n"
    "klp_stub_pool_end:\n"
    ".previous\n"
);
#else
typedef int klp_stub_pool_unused_t;
#endif
