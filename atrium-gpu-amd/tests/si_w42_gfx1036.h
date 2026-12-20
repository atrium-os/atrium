/*
 * write_42 for gfx1036 (RDNA2, the Ryzen 7000/9000 iGPU): the same job as
 * si_w42.h, in that file's layout, for si_client_test on the RDNA2 module
 * (docs/spec/atrium-gpu-amd-rdna2.md, stage 5c). Hand-assembled; the
 * shader's encodings are llvm-mc's (-mcpu=gfx1036 -show-encoding):
 *
 *	v_lshlrev_b32 v1, 2, v0			; byte offset of lane i
 *	v_mov_b32 v2, 42
 *	global_store_dword v1, v2, s[0:1]	; out = USER_DATA_0/1
 *	s_waitcnt_vscnt null, 0
 *	s_endpgm
 *
 * The IB is the kernel's own stage-4 dispatch (rdna2_cp.c emit_dispatch)
 * after an ACQUIRE_MEM that invalidates GL2, GL1, GLV, GLK, GLM and the
 * instruction cache (gfx_v10_0_emit_mem_sync's GCR_CNTL, 0xc3b1). SET_SH_REG
 * offsets are from 0x2c00: COMPUTE_START_X 0x204, PGM_LO 0x20c, PGM_RSRC1
 * 0x212, RESOURCE_LIMITS 0x215, STATIC_THREAD_MGMT_SE0 0x216, TMPRING_SIZE
 * 0x218, PGM_RSRC3 0x228, USER_DATA_0 0x240.
 */
#define SIW42_GFX1036_IB_DW	46u
static const uint32_t siw42_gfx1036_shader[6] = {
	0x34020082, 0x7e0402aa, 0xdc708000, 0x00000201, 0xbbfd0000, 0xbf810000,
};
static const uint32_t siw42_gfx1036_ib[46] = {
	/* ACQUIRE_MEM: whole range, GCR_CNTL 0xc3b1 */
	0xc0065802, 0x00000000, 0xffffffff, 0x00ffffff, 0x00000000, 0x00000000,
	0x0000000a, 0x0000c3b1,
	/* PGM_LO/HI (patched) */
	0xc0027602, 0x0000020c, 0x00000000, 0x00000000,
	/* PGM_RSRC1: FLOAT_MODE 0xc0, MEM_ORDERED; RSRC2: 2 user SGPRs */
	0xc0027602, 0x00000212, 0x400c0000, 0x00000004,
	0xc0017602, 0x00000228, 0x00000000,		/* PGM_RSRC3 */
	0xc0017602, 0x00000215, 0x00000000,		/* RESOURCE_LIMITS */
	0xc0027602, 0x00000216, 0xffffffff, 0xffffffff,	/* SE0, SE1 CUs */
	0xc0017602, 0x00000218, 0x00000000,		/* TMPRING_SIZE */
	/* START_X/Y/Z 0, NUM_THREAD_X/Y/Z 64, 1, 1 */
	0xc0067602, 0x00000204, 0x00000000, 0x00000000, 0x00000000,
	0x00000040, 0x00000001, 0x00000001,
	/* USER_DATA_0/1: the output (patched) */
	0xc0027602, 0x00000240, 0x00000000, 0x00000000,
	/* DISPATCH_DIRECT 1, 1, 1; COMPUTE_SHADER_EN, FORCE_START_AT_000,
	 * ORDER_MODE, CS_W32_EN */
	0xc0031502, 0x00000001, 0x00000001, 0x00000001, 0x00008045,
};
static const struct { uint16_t dw; uint8_t which, shift; }
    siw42_gfx1036_patch[4] = {
	{ 10, 0, 8 },	/* code >> 8 */
	{ 11, 0, 40 },	/* code >> 40 */
	{ 39, 1, 0 },	/* data lo */
	{ 40, 1, 32 },	/* data hi */
};
