/*
 * Atrium Display ABI 3.2 — /dev/atrium-display<N>. Normative header.
 *
 * Extends Display ABI 3.1 (include/atrium/display_abi_v2.h, 'D' 64..72) with:
 *  - Linear FP16 HDR (`RGBA16F`) and YUV (`NV12`, `P010`) plane formats
 *  - AMD GFX10/GFX12 tiled and inline-DCC layout modifiers
 *  - Multi-plane discovery (`PLANES`, 'D', 73) and atomic multi-plane commit
 *    (`COMMIT_PLANES`, 'D', 74) with sealed `SHARE_FD` direct scanout bypass
 *
 * Spec: docs/spec/atrium-gpu-abi-v3.md §5.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */
#ifndef _ATRIUM_DISPLAY_ABI_V3_H_
#define _ATRIUM_DISPLAY_ABI_V3_H_

#include "display_abi_v2.h"

#undef ATRIUM_DISPLAY_ABI_MAJOR
#undef ATRIUM_DISPLAY_ABI_MINOR
#define ATRIUM_DISPLAY_ABI_MAJOR		3u
#define ATRIUM_DISPLAY_ABI_MINOR		2u

/* Additional Display 3.2 pixel formats (3.1: XRGB8888 = 0, XRGB2101010 = 1). */
#define ATRIUM_DISPLAY_FORMAT_RGBA16F		2u	/* 64 bpp linear FP16 HDR */
#define ATRIUM_DISPLAY_FORMAT_NV12		3u	/* 8-bit 4:2:0 semi-planar Y+UV */
#define ATRIUM_DISPLAY_FORMAT_P010		4u	/* 10-bit-in-16-bit 4:2:0 Y+UV */

/* Layout modifiers (3.1: LINEAR = 0). */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX10_64K_R_X	1ull	/* RDNA2 SW_64KB_R_X */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX12_64K_R_X	2ull	/* RDNA4 tiled colour */
#define ATRIUM_DISPLAY_MODIFIER_AMD_GFX12_DCC		3ull	/* RDNA4 tiled + inline DCC */

/* Additional Display 3.2 referee faults (3.1 uses 0..11). */
#define ATRIUM_DISPLAY_FAULT_BAD_MODIFIER		12u
#define ATRIUM_DISPLAY_FAULT_BAD_PLANE			13u
#define ATRIUM_DISPLAY_FAULT_BAD_CROP			14u
#define ATRIUM_DISPLAY_FAULT_UNSEALED_SHARE		15u	/* SHARE_FD requires BO_SEAL */

#define ATRIUM_DISPLAY_MAX_PLANES_PER_OUTPUT		4u

#define ATRIUM_DISPLAY_PLANE_PRIMARY			0u
#define ATRIUM_DISPLAY_PLANE_OVERLAY			1u
#define ATRIUM_DISPLAY_PLANE_CURSOR			2u

#define ATRIUM_DISPLAY_PLANE_DISABLE			0x1u	/* turn plane off (fd = -1) */
#define ATRIUM_DISPLAY_PLANE_SHARE_FD			0x2u	/* fd is sealed GPU share_fd */
#define ATRIUM_DISPLAY_PLANE_PREMULTIPLIED		0x4u	/* premultiplied alpha blend */

#define ATRIUM_DISPLAY_PLANE_CAP_SHARE_FD		0x1u

#define ATRIUM_DISPLAY_CS_BT601_LIMITED			0u
#define ATRIUM_DISPLAY_CS_BT709_LIMITED			1u
#define ATRIUM_DISPLAY_CS_BT2020_LIMITED		2u
#define ATRIUM_DISPLAY_CS_BT709_FULL			3u
#define ATRIUM_DISPLAY_CS_BT2020_FULL			4u

struct atrium_display_plane_info {			/* 40 bytes, 0 implicit padding */
	uint32_t	plane_id;
	uint32_t	output;
	uint32_t	kind;				/* ATRIUM_DISPLAY_PLANE_* */
	uint32_t	format_mask;			/* bit n = FORMAT_n supported */
	uint64_t	modifier_mask;			/* bit n = MODIFIER_n supported */
	uint32_t	max_width;
	uint32_t	max_height;
	uint32_t	flags;				/* ATRIUM_DISPLAY_PLANE_CAP_* */
	uint32_t	_pad;
};

struct atrium_display_planes {				/* 32 bytes; 'D', 73 */
	uint32_t	struct_size;
	uint32_t	flags;				/* must be 0 */
	uint32_t	output;
	uint32_t	capacity;			/* <= 4 */
	uint32_t	out_count;
	uint32_t	_pad;
	uint64_t	out_planes_ptr;			/* atrium_display_plane_info[] */
};

struct atrium_display_plane_commit {			/* 104 bytes, 0 implicit padding */
	uint32_t	plane_id;
	uint32_t	flags;				/* ATRIUM_DISPLAY_PLANE_* */
	uint32_t	format;				/* ATRIUM_DISPLAY_FORMAT_* */
	uint32_t	color_space;			/* ATRIUM_DISPLAY_CS_* */
	int32_t		fd;				/* bo_fd, sealed share_fd, or -1 */
	uint32_t	pitch;
	uint32_t	chroma_pitch;
	uint32_t	alpha_u16;			/* 0..=65535 */
	uint64_t	luma_offset;
	uint64_t	chroma_offset;
	uint64_t	modifier;
	uint32_t	src_x_fp16;
	uint32_t	src_y_fp16;
	uint32_t	src_w_fp16;
	uint32_t	src_h_fp16;
	int32_t		dst_x;
	int32_t		dst_y;
	uint32_t	dst_w;
	uint32_t	dst_h;
	int32_t		in_fence_fd;			/* per-plane syncobj_fd or -1 */
	uint32_t	_pad;				/* must be 0 */
	uint64_t	in_fence_value;
};

struct atrium_display_commit_planes {			/* 48 bytes; 'D', 74 */
	uint32_t	struct_size;
	uint32_t	flags;				/* COMMIT_ASYNC | COMMIT_TEST_ONLY */
	uint32_t	output;
	uint32_t	plane_count;			/* 1..=4 */
	uint64_t	planes_ptr;			/* atrium_display_plane_commit[] */
	int32_t		out_fence_fd;
	uint32_t	out_failed_plane;		/* index or ATRIUM_DISPLAY_MULTI_NONE */
	uint64_t	out_fence_value;
	uint32_t	out_fault;			/* ATRIUM_DISPLAY_FAULT_* */
	uint32_t	_pad;				/* must be 0 */
};

#define ATRIUM_DISPLAY_IOC_PLANES		_IOWR('D', 73, struct atrium_display_planes)
#define ATRIUM_DISPLAY_IOC_COMMIT_PLANES	_IOWR('D', 74, struct atrium_display_commit_planes)

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(struct atrium_display_plane_info) == 40, "plane_info size");
_Static_assert(sizeof(struct atrium_display_planes) == 32, "display_planes size");
_Static_assert(sizeof(struct atrium_display_plane_commit) == 104, "plane_commit size");
_Static_assert(sizeof(struct atrium_display_commit_planes) == 48, "commit_planes size");
#endif

#endif /* _ATRIUM_DISPLAY_ABI_V3_H_ */
