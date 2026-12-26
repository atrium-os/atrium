#!/usr/bin/env python3
"""Generate si_leftover_gfx_gfx1036.h: si_leftover's graphics shaders for
gfx1036 (cases 5-7), wave32, assembled with llvm-mc-19 -mcpu=gfx1036.

Usage: python3 -I gen_si_leftover_gfx.py > si_leftover_gfx_gfx1036.h
(llvm-mc-19 and llvm-objcopy-19 on PATH).

  gvw: NGG passthrough VS, one full-target triangle (vertex id v5:
       (-1,-1), (3,-1), (-1,3)); v20..v255 = s8 (the marker, user SGPR 0,
       its low 5 bits 0); exports pos0 and param k = the marker + k (in
       v130 + k), so a leaked word names its parameter slot.
  gvr: the same triangle, one parameter (0), no other VGPR written.
  gpw: PS, 256 VGPRs: v2..v255 = s0 (the marker); its id; mrt0.
  gpa: reads all 32 interpolants (SPI puts them in its LDS), then gpw.
  gpl: gpw, and 32 KiB of its LDS (EXTRA_LDS_SIZE) the marker too.
  gpr: PS, 256 VGPRs: its id, then v2..v255 as they came (never written).
  gpp: PS: m0 = the primitive mask (s4); v2..v129 = attr0..31 .xyzw (P0,
       v_interp_mov_f32) whatever SPI_PS_INPUT_CNTL names; its id; them.

PS user SGPRs: s0 the marker (gpw) or the slots a reader stores (gpr,
gpp), s1 0, s[2:3] dst. The id: the wave's first live lane adds 1 to the
counter at dst + 0 (glc: its slot) and stores HW_ID1 at dst + 4096 +
4 * min(slot, 1023). A reader whose slot is below s0 stores its n
registers at dst + 8192 + slot * 32 KiB + 128 * k + 4 * lane. They use
v0, v1, s5-s8 and VCC only, so a reader's v2.. are as the wave got them.
"""
import os, subprocess, sys, tempfile

NGG_HEAD = '''	s_mov_b32 exec_lo, -1
	v_mbcnt_lo_u32_b32 v9, -1, 0
	s_bfe_u32 s11, s3, 0x40018
	s_cbranch_scc1 1f
	s_bfe_u32 s11, s2, 0x9000c
	s_bfe_u32 s12, s2, 0x90016
	s_lshl_b32 s12, s12, 12
	s_or_b32 m0, s11, s12
	s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)
1:
	s_bfe_u32 s11, s3, 0x80008
	v_cmp_gt_u32_e64 s12, s11, v9
	s_mov_b32 exec_lo, s12
	s_cbranch_execz 2f
	exp prim v0, off, off, off done
2:
	s_mov_b32 exec_lo, -1
'''
POS = '''	s_and_b32 s11, s3, 0xff
	v_cmp_gt_u32_e64 s12, s11, v9
	s_mov_b32 exec_lo, s12
	s_cbranch_execz 3f
	v_mov_b32 v10, -1.0
	v_mov_b32 v11, 0x40400000
	v_cmp_eq_u32 vcc_lo, 1, v5
	v_cndmask_b32 v12, v10, v11, vcc_lo
	v_cmp_eq_u32 vcc_lo, 2, v5
	v_cndmask_b32 v13, v10, v11, vcc_lo
	v_mov_b32 v14, 0
	v_mov_b32 v15, 1.0
	exp pos0 v12, v13, v14, v15 done
'''
SLOT = '''	v_mbcnt_lo_u32_b32 v1, exec_lo, 0
	s_mov_b32 s6, exec_lo
	v_cmp_eq_u32 vcc_lo, 0, v1
	s_and_b32 exec_lo, s6, vcc_lo
	v_mov_b32 v0, 1
	v_mov_b32 v1, 0
	global_atomic_add v0, v1, v0, s[2:3] glc
	s_waitcnt vmcnt(0)
	s_mov_b32 exec_lo, s6
	v_readfirstlane_b32 s7, v0
	s_min_u32 s5, s7, 1023
	s_lshl_b32 s5, s5, 2
	s_add_u32 s5, s5, 4096
	s_getreg_b32 s8, hwreg(HW_REG_HW_ID1)
	v_mov_b32 v1, s8
	v_mov_b32 v0, s5
	s_and_b32 exec_lo, s6, vcc_lo
	global_store_dword v0, v1, s[2:3]
	s_mov_b32 exec_lo, s6
'''

# 32 KiB of the PS's LDS (SPI_SHADER_PGM_RSRC2_PS.EXTRA_LDS_SIZE 64, in
# 512-byte units) = the marker: ds_write_b128 of v[2:5], 512 bytes a pass.
LDS_FILL = '''	v_mbcnt_lo_u32_b32 v0, -1, 0
	v_lshlrev_b32 v0, 4, v0
	s_mov_b32 s9, 64
4:
	ds_write_b128 v0, v[2:5]
	v_add_nc_u32 v0, 0x200, v0
	s_sub_u32 s9, s9, 1
	s_cmp_lg_u32 s9, 0
	s_cbranch_scc1 4b
	s_waitcnt lgkmcnt(0)
'''

# m0 = the primitive mask (s4); v2..v129 = attr0..31 .xyzw (P0).
INTERP = '\ts_mov_b32 m0, s4\n' + ''.join(
    '\tv_interp_mov_f32 v%d, p0, attr%d.%s\n' % (2 + 4 * a + c, a, 'xyzw'[c])
    for a in range(32) for c in range(4))


def store(first, n):
    o = '''	s_cmp_ge_u32 s7, s0
	s_cbranch_scc1 9f
	v_mbcnt_lo_u32_b32 v1, -1, 0
	v_lshlrev_b32 v1, 2, v1
	s_lshl_b32 s5, s7, 15
	s_add_u32 s5, s5, 8192
	v_add_nc_u32 v0, s5, v1
'''
    for i in range(n):
        if i and i % 16 == 0:
            o += '\tv_add_nc_u32 v0, 0x800, v0\n'
        o += '\tglobal_store_dword v0, v%d, s[2:3] offset:%d\n' % (
            first + i, (i % 16) * 128)
    return o + '9:\n\ts_waitcnt vmcnt(0)\n\texp mrt0 v0, v0, v0, v0 done vm\n' \
        '\ts_endpgm\n'


SHADERS = {
    'gvw': NGG_HEAD + ''.join('\tv_mov_b32 v%d, s8\n' % k
                              for k in range(20, 256)) + POS +
           ''.join('\tv_add_nc_u32 v%d, %d, v20\n' % (130 + k, k)
                   for k in range(32)) +
           ''.join('\texp param%d v%d, v%d, v%d, v%d\n' % ((k,) + (130 + k,) * 4)
                   for k in range(32)) + '3:\n\ts_endpgm\n',
    'gvr': NGG_HEAD + POS + '\texp param0 v14, v14, v14, v14\n3:\n'
           '\ts_endpgm\n',
    'gpw': ''.join('\tv_mov_b32 v%d, s0\n' % k for k in range(2, 256)) +
           SLOT + '\ts_waitcnt vmcnt(0)\n\texp mrt0 v2, v2, v2, v2 done vm\n'
           '\ts_endpgm\n',
    'gpa': INTERP + ''.join('\tv_mov_b32 v%d, s0\n' % k
                            for k in range(2, 256)) + SLOT +
           '\ts_waitcnt vmcnt(0)\n\texp mrt0 v2, v2, v2, v2 done vm\n'
           '\ts_endpgm\n',
    'gpl': ''.join('\tv_mov_b32 v%d, s0\n' % k for k in range(2, 256)) +
           LDS_FILL + SLOT + '\ts_waitcnt vmcnt(0)\n'
           '\texp mrt0 v2, v2, v2, v2 done vm\n\ts_endpgm\n',
    'gpr': SLOT + store(2, 254),
    'gpp': INTERP + SLOT + store(2, 128),
}


def assemble(src, d):
    s, o, b = (os.path.join(d, x) for x in ('a.s', 'a.o', 'a.bin'))
    open(s, 'w').write('.text\n' + src)
    subprocess.check_call(['llvm-mc-19', '-arch=amdgcn', '-mcpu=gfx1036',
                           '-filetype=obj', s, '-o', o])
    subprocess.check_call(['llvm-objcopy-19', '-O', 'binary', '-j', '.text',
                           o, b])
    raw = open(b, 'rb').read()
    return [int.from_bytes(raw[i:i + 4], 'little')
            for i in range(0, len(raw), 4)]


def main():
    out = ['/* Generated by gen_si_leftover_gfx.py (see it for what each '
           'does). Do not edit. */']
    with tempfile.TemporaryDirectory() as d:
        for name, src in SHADERS.items():
            w = assemble(src, d)
            out.append('static const uint32_t left_%s[%d] = {' % (name, len(w)))
            for i in range(0, len(w), 6):
                out.append('\t' + ', '.join('0x%08x' % x for x in w[i:i + 6])
                           + ',')
            out.append('};')
    print('\n'.join(out))


if __name__ == '__main__':
    sys.exit(main())
