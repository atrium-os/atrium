/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * atrium-bootfb — Atrium pre-GPU framebuffer cdev ABI.
 *
 * Exposes the firmware boot framebuffer (UEFI GOP `MODINFOMD_EFI_FB`,
 * BIOS VESA `MODINFOMD_VBE_FB`, or FDT `simple-framebuffer`) as a
 * userspace-mappable cdev (`/dev/atrium-bootfb0`). Used both by
 * `atrium-splash` during early boot and by `frescod` in safe-mode /
 * zero-GPU-driver operation when `/dev/atrium-display0` is absent.
 *
 * Userspace flow:
 *   fd = open("/dev/atrium-bootfb0", O_RDWR);
 *   ioctl(fd, ATRIUM_BOOTFB_IOC_GET_INFO, &info);
 *   px = mmap(NULL, info.size, PROT_READ|PROT_WRITE, MAP_SHARED, fd, 0);
 *   // write pixels per info.bpp / info.format / RGB masks & shifts;
 *   // visible immediately on scanout, no flush needed.
 */

#ifndef _ATRIUM_BOOTFB_H_
#define _ATRIUM_BOOTFB_H_

#include <sys/ioccom.h>
#include <sys/types.h>
#ifndef _KERNEL
#include <stdint.h>
#endif

/*
 * Pixel format codes derived from firmware bpp and channel masks at
 * attach time. Values 0..2 match v1 ABI; 3..6 extend it for 32bpp
 * XRGB, 24bpp BGR/RGB, and 16bpp RGB565 modes.
 */
#define ATRIUM_BOOTFB_FORMAT_UNKNOWN	0
#define ATRIUM_BOOTFB_FORMAT_BGRA8	1   /* 32bpp B,G,R,A/X in memory order */
#define ATRIUM_BOOTFB_FORMAT_RGBA8	2   /* 32bpp R,G,B,A/X in memory order */
#define ATRIUM_BOOTFB_FORMAT_XRGB8	3   /* 32bpp X/A,R,G,B in memory order */
#define ATRIUM_BOOTFB_FORMAT_BGR24	4   /* 24bpp B,G,R in memory order */
#define ATRIUM_BOOTFB_FORMAT_RGB24	5   /* 24bpp R,G,B in memory order */
#define ATRIUM_BOOTFB_FORMAT_RGB565	6   /* 16bpp R5G6B5 little-endian */

/*
 * Firmware source that supplied the framebuffer geometry.
 */
#define ATRIUM_BOOTFB_SOURCE_UNKNOWN	0
#define ATRIUM_BOOTFB_SOURCE_EFIFB	1   /* UEFI GOP (MODINFOMD_EFI_FB) */
#define ATRIUM_BOOTFB_SOURCE_VBEFB	2   /* BIOS VESA (MODINFOMD_VBE_FB) */
#define ATRIUM_BOOTFB_SOURCE_SIMPLEFB	3   /* FDT /chosen simple-framebuffer */

/*
 * 72-byte ABI-stable descriptor returned by ATRIUM_BOOTFB_IOC_GET_INFO.
 * Extended channel shift/width and source metadata occupy previously
 * zeroed reserved slots so v1 callers (e.g. atrium-splash) remain 100%
 * binary-compatible with the same ioctl number (0x40484140).
 */
struct atrium_bootfb_info {
	uint64_t	size;		/* mmap size in bytes (height * stride) */
	uint32_t	width;		/* pixels */
	uint32_t	height;		/* pixels */
	uint32_t	stride;		/* bytes per row (>= width * bpp / 8) */
	uint32_t	format;		/* ATRIUM_BOOTFB_FORMAT_* */
	uint32_t	mask_red;
	uint32_t	mask_green;
	uint32_t	mask_blue;
	uint32_t	mask_reserved;
	uint32_t	bpp;		/* bits per pixel: 16, 24, or 32 */
	uint32_t	source;		/* ATRIUM_BOOTFB_SOURCE_* */
	uint8_t		shift_red;	/* LSB bit position of red mask */
	uint8_t		shift_green;	/* LSB bit position of green mask */
	uint8_t		shift_blue;	/* LSB bit position of blue mask */
	uint8_t		shift_reserved;	/* LSB bit position of reserved mask */
	uint8_t		bits_red;	/* bit width of red channel */
	uint8_t		bits_green;	/* bit width of green channel */
	uint8_t		bits_blue;	/* bit width of blue channel */
	uint8_t		bits_reserved;	/* bit width of reserved channel */
	uint32_t	reserved[4];
};

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct atrium_bootfb_info) == 72,
    "atrium_bootfb_info must remain 72 bytes for ABI compatibility");
#endif

#define ATRIUM_BOOTFB_IOC_GET_INFO	_IOR('A', 0x40, struct atrium_bootfb_info)

#endif /* _ATRIUM_BOOTFB_H_ */
