/*
 * si_ops.h's COPY and FILL for gfx1036 (RDNA2, the Ryzen 7000/9000 iGPU), in
 * that file's layout, for si_cache on the RDNA2 module: one workgroup of 64
 * threads, dst[i] = src[i] or value, for i in [0, 64). Hand-assembled;
 * the shaders' encodings are llvm-mc's (-mcpu=gfx1036 -show-encoding):
 *
 *	copy:	v_lshlrev_b32 v1, 2, v0
 *		global_load_dword v2, v1, s[0:1]	; src = USER_DATA_0/1
 *		s_waitcnt vmcnt(0)
 *		global_store_dword v1, v2, s[2:3]	; dst = USER_DATA_2/3
 *		s_waitcnt_vscnt null, 0
 *		s_endpgm
 *	fill:	v_lshlrev_b32 v1, 2, v0
 *		v_mov_b32 v2, s4			; value = USER_DATA_4
 *		global_store_dword v1, v2, s[2:3]
 *		s_waitcnt_vscnt null, 0
 *		s_endpgm
 *
 * The IB is si_w42_gfx1036.h's with five user SGPRs; its first
 * SIOPS10_ACQ_DW dwords are the ACQUIRE_MEM (GCR_CNTL 0xc3b1).
 */
#define SIOPS10_IB_DW	49u
#define SIOPS10_ACQ_DW	8u
#define SIOPS10_N	64u
#define SIOPS10_NPATCH	7u
static const uint32_t siops10_copy[8] = {
	0x34020082, 0xdc308000, 0x02000001, 0xbf8c3f70, 0xdc708000, 0x00020201,
	0xbbfd0000, 0xbf810000,
};
static const uint32_t siops10_fill[6] = {
	0x34020082, 0x7e040204, 0xdc708000, 0x00020201, 0xbbfd0000, 0xbf810000,
};
static const uint32_t siops10_ib[49] = {
	/* ACQUIRE_MEM: whole range, GCR_CNTL 0xc3b1 */
	0xc0065802, 0x00000000, 0xffffffff, 0x00ffffff, 0x00000000, 0x00000000,
	0x0000000a, 0x0000c3b1,
	/* PGM_LO/HI (patched) */
	0xc0027602, 0x0000020c, 0x00000000, 0x00000000,
	/* PGM_RSRC1: FLOAT_MODE 0xc0, MEM_ORDERED; RSRC2: 5 user SGPRs */
	0xc0027602, 0x00000212, 0x400c0000, 0x0000000a,
	0xc0017602, 0x00000228, 0x00000000,		/* PGM_RSRC3 */
	0xc0017602, 0x00000215, 0x00000000,		/* RESOURCE_LIMITS */
	0xc0027602, 0x00000216, 0xffffffff, 0xffffffff,	/* SE0, SE1 CUs */
	0xc0017602, 0x00000218, 0x00000000,		/* TMPRING_SIZE */
	/* START_X/Y/Z 0, NUM_THREAD_X/Y/Z 64, 1, 1 */
	0xc0067602, 0x00000204, 0x00000000, 0x00000000, 0x00000000,
	0x00000040, 0x00000001, 0x00000001,
	/* USER_DATA_0..4: src, dst, value (patched) */
	0xc0057602, 0x00000240, 0x00000000, 0x00000000, 0x00000000,
	0x00000000, 0x00000000,
	/* DISPATCH_DIRECT 1, 1, 1; COMPUTE_SHADER_EN, FORCE_START_AT_000,
	 * ORDER_MODE, CS_W32_EN */
	0xc0031502, 0x00000001, 0x00000001, 0x00000001, 0x00008045,
};
/* IB dword `dw` = (uint32_t)(param[which] >> shift); params: 0 code VA,
 * 1 src VA, 2 dst VA, 3 fill value. */
static const struct { uint16_t dw; uint8_t which, shift; }
    siops10_patch[7] = {
	{ 10, 0, 8 },	/* code >> 8 */
	{ 11, 0, 40 },	/* code >> 40 */
	{ 39, 1, 0 },	/* src lo */
	{ 40, 1, 32 },	/* src hi */
	{ 41, 2, 0 },	/* dst lo */
	{ 42, 2, 32 },	/* dst hi */
	{ 43, 3, 0 },	/* value */
};
