# atrium_gpu_amd_rdna2.ko — the RDNA2 generation module (docs/spec/
# atrium-gpu-amd-rdna2.md): the Ryzen AM5 iGPU, GC 10.3. Its own PCI driver,
# softc and bring-up; it shares only leaf parsers (../rs/) with the RDNA4
# modules (atrium-gpu-amd-design.md §3.3). Loads on its own.
KMOD=	atrium_gpu_amd_rdna2
SRCS=	rdna2_pci.c rdna2_psp.c rdna2_smu.c rdna2_gmc.c rdna2_cp.c rdna2_vm.c rdna2_hq.c rdna2_fe.c rdna2_sdma.c rdna2_recover.c rdna2_gfxoff.c rdna2_gq.c rdna2_clean.c rdna2_turn.c rdna2_switch.c
SRCS+=	device_if.h bus_if.h pci_if.h
# RDNA2_SELFTEST=yes (scripts/gpu-kmod-rust.sh): the GL2 self-test
# (rdna2_gl2test.c). Never in a shipped module: it takes two VMIDs and
# 8 MiB, evicts clients' lines and resets a queue under them.
.if defined(RDNA2_SELFTEST) && ${RDNA2_SELFTEST} == "yes"
SRCS+=	rdna2_gl2test.c
CFLAGS+= -DRDNA2_SELFTEST
.endif

.PATH:	${.CURDIR}
CFLAGS+= -I${.CURDIR}

# Rust: the IP discovery parser (../rs/discovery.rs, ../rs/ipinfo.rs) and
# the client front-end (fe/), whose C declarations bindgen makes from
# fe/sys.h.
RUST_SRCS=	rdna2_rs.rs
RUST_BINDGEN_HDR= fe/sys.h
RUST_BINDGEN_ALLOW= atrium_gpu_.*|ATRIUM_GPU_.*|rdna2_rs_ioc|RDNA2_RS_IOC_.*|rdna2_fe_.*|RDNA2_FE_.*

.include <bsd.kmod.mk>

# fe/sys.h's own includes: bindgen runs again when they change.
modsys.rs: ${.CURDIR}/rdna2_fe.h ${.CURDIR}/../atrium_gpu_amd_abi.h ${.CURDIR}/../../include/atrium/gpu_abi_v3.h
