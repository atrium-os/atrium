# atrium_gpu_amd_rdna2.ko — the RDNA2 generation module (docs/spec/
# atrium-gpu-amd-rdna2.md): the Ryzen AM5 iGPU, GC 10.3. Its own PCI driver,
# softc and bring-up; it shares only leaf parsers (../rs/) with the RDNA4
# modules (atrium-gpu-amd-design.md §3.3). Loads on its own.
KMOD=	atrium_gpu_amd_rdna2
SRCS=	rdna2_pci.c rdna2_psp.c rdna2_smu.c rdna2_gmc.c rdna2_cp.c rdna2_vm.c rdna2_hq.c
SRCS+=	device_if.h bus_if.h pci_if.h

.PATH:	${.CURDIR}
CFLAGS+= -I${.CURDIR}

# Rust: the IP discovery parser (../rs/discovery.rs, ../rs/ipinfo.rs).
RUST_SRCS=	rdna2_rs.rs

.include <bsd.kmod.mk>
