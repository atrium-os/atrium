# atrium_ksig kernel module Makefile (FreeBSD bsd.kmod.mk).
#
# Links the C KLD glue (atrium_ksig_kmod.c) against the no_std Rust
# staticlib (libatrium_ksig.a) prebuilt on the host for
# aarch64-unknown-none-softfloat or x86_64-unknown-none.

KMOD=		atrium_ksig
SRCS=		atrium_ksig_kmod.c

CFLAGS+=	-I${.CURDIR}/../include

.if ${MACHINE_ARCH} == "aarch64"
CFLAGS+=	-Wframe-larger-than=1024
RUST_TARGET=	aarch64-unknown-none-softfloat
.elif ${MACHINE_ARCH} == "amd64"
CFLAGS+=	-Wframe-larger-than=1024
RUST_TARGET=	x86_64-unknown-none
.endif

ATRIUM_KSIG_RUST_A?=	${.CURDIR}/../target/${RUST_TARGET}/release/libatrium_ksig.a

OBJS+=		atrium_ksig_rust.o
CLEANFILES+=	atrium_ksig_rust.o

.include <bsd.kmod.mk>

# Garbage-collect unreachable libcore objects (e.g. float formatting) before
# bsd.kmod.mk's ld -r / -Bshareable pass so the .ko has zero undefined symbols.
atrium_ksig_rust.o: ${ATRIUM_KSIG_RUST_A}
	${LD} -m ${LD_EMULATION} -r --gc-sections \
	    --undefined=atrium_ksig_set_boot_keys \
	    --undefined=atrium_ksig_boot_key_count \
	    --undefined=atrium_ksig_workspace_size \
	    --undefined=atrium_ksig_workspace_align \
	    --undefined=atrium_ksig_verify_klp_ws \
	    --undefined=atrium_ksig_verify_klp \
	    --undefined=atrium_ksig_verify_kld_ws \
	    --undefined=atrium_ksig_verify_kld \
	    -o ${.TARGET} ${ATRIUM_KSIG_RUST_A}
