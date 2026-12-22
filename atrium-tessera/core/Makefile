# tessera-core Makefile (FreeBSD make).
#
# Builds libtessera_core.a (static) and libtessera_core.so.1 (shared).
#   make            build the library
#   make check      build + run the full Phase-1 test suite
#   make bench-sha  run the SHA-256 hardware-dispatch microbench

# Build in-tree (not under /usr/obj). The 9p share that exposes this
# tree to the macOS host is one-way (host → VM), so keeping the .a
# file inside the source tree is what lets the host's cross-compiled
# Rust crates find it via TESSERA_CORE_LIB.
MK_AUTO_OBJ=no

LIB=        tessera_core
SHLIB_MAJOR= 1

SRCS=       error.c hash.c crc.c codec.c cdc.c btree.c \
            manifest.c pack.c journal.c extent.c gc.c volume.c quota.c quota_store.c \
            b3_blake3.c b3_blake3_portable.c b3_shim.c \
            b3_blake3_sse41.c b3_blake3_avx2.c \
            tessera_reader.c crypt.c seal.c sealsend.c
INCS=       include/tessera/tessera.h \
            include/tessera/error.h \
            include/tessera/format.h \
            include/tessera/hash.h \
            include/tessera/crc.h \
            include/tessera/codec.h \
            include/tessera/cdc.h \
            include/tessera/btree.h \
            include/tessera/manifest.h \
            include/tessera/pack.h \
            include/tessera/journal.h \
            include/tessera/extent.h \
            include/tessera/gc.h \
            include/tessera/volume.h \
            include/tessera/quota.h \
            include/tessera/crypt.h \
            include/tessera/seal.h \
            include/tessera/sealsend.h
INCSDIR=    /usr/local/include

WARNS?=     6
CFLAGS+=    -O2 -fno-strict-aliasing
CFLAGS+=    -I${.CURDIR}/include
CFLAGS+=    -I${.CURDIR}/src

# BLAKE3 x86 SIMD (amd64): SSE4.1 + AVX2 backends, picked at runtime from
# CPUID by b3_shim.c. Only these two files get the ISA flags, so nothing else
# in the library can emit AVX2 on a CPU without it. Elsewhere the two files
# compile to nothing (guarded by BLAKE3_USE_X86).
.if ${MACHINE_ARCH} == "amd64"
CFLAGS+=    -DBLAKE3_USE_X86=1
# Upstream's intrinsics code (and the compiler's own intrinsics headers) trip
# WARNS=6's -Wcast-align/-Wcast-qual; the files are vendored verbatim, so
# relax just those two warnings for just these two files.
CFLAGS.b3_blake3_sse41.c+= -msse4.1 -Wno-cast-align -Wno-cast-qual -Wno-system-headers
CFLAGS.b3_blake3_avx2.c+=  -mavx2 -Wno-cast-align -Wno-cast-qual -Wno-system-headers
.endif

# libmd provides SHA-256 in userspace (auto-dispatches HW SHA-2 / SHA-NI).
LIBADD=     md

.PATH: ${.CURDIR}/src

# ── Test suite ──────────────────────────────────────────────────
# Each test is a self-contained binary linking against libtessera_core.a.
TEST_NAMES= \
    test_smoke \
    test_crc \
    test_btree_batch \
    test_btree_batch_reg \
    test_codec \
    test_cdc \
    test_extent \
    test_btree \
    test_btree_guards \
    test_btree_txn \
    test_gc \
    test_manifest \
    test_pack \
    test_journal \
    test_volume \
    test_quota \
    test_quota_store \
    test_b3_simd

TEST_BINS= ${TEST_NAMES:S,^,${.OBJDIR}/,}

# Pattern: ${.OBJDIR}/test_X depends on tests/test_X.c + libtessera_core.a.
.for t in ${TEST_NAMES}
${.OBJDIR}/${t}: lib${LIB}.a ${.CURDIR}/tests/${t}.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/${t}.c \
	    ${.OBJDIR}/libtessera_core.a -lmd
.endfor

# test_crypt also needs a crypto backend: src/crypt_openssl.c over base
# libcrypto (the kernel installs OCF instead; the library carries neither).
TEST_BINS+= ${.OBJDIR}/test_crypt
${.OBJDIR}/test_crypt: lib${LIB}.a ${.CURDIR}/tests/test_crypt.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_crypt.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_seal
${.OBJDIR}/test_seal: lib${LIB}.a ${.CURDIR}/tests/test_seal.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_seal.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_journal_sealed
${.OBJDIR}/test_journal_sealed: lib${LIB}.a ${.CURDIR}/tests/test_journal_sealed.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_journal_sealed.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_volume_sealed
${.OBJDIR}/test_volume_sealed: lib${LIB}.a ${.CURDIR}/tests/test_volume_sealed.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_volume_sealed.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_keygroup
${.OBJDIR}/test_keygroup: lib${LIB}.a ${.CURDIR}/tests/test_keygroup.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_keygroup.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_sealsend
${.OBJDIR}/test_sealsend: lib${LIB}.a ${.CURDIR}/tests/test_sealsend.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_sealsend.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto
TEST_BINS+= ${.OBJDIR}/test_btree_sealed
${.OBJDIR}/test_btree_sealed: lib${LIB}.a ${.CURDIR}/tests/test_btree_sealed.c ${.CURDIR}/src/crypt_openssl.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/test_btree_sealed.c \
	    ${.CURDIR}/src/crypt_openssl.c ${.OBJDIR}/libtessera_core.a -lmd -lcrypto

check: ${TEST_BINS}
	@for t in ${TEST_BINS}; do \
	    printf '\n== %s ==\n' $$(basename $$t) ; \
	    $$t || exit 1 ; \
	done ; \
	echo ; \
	echo "all tests passed"

# ── SHA-256 hardware-dispatch bench ─────────────────────────────
BENCH_SHA_BIN= ${.OBJDIR}/bench_sha256

bench-sha: ${BENCH_SHA_BIN}
	${BENCH_SHA_BIN}

${BENCH_SHA_BIN}: lib${LIB}.a ${.CURDIR}/tests/bench_sha256.c
	${CC} ${CFLAGS} -o ${.TARGET} ${.CURDIR}/tests/bench_sha256.c \
	    ${.OBJDIR}/libtessera_core.a -lmd

# ── Host-native test run (macOS / any non-FreeBSD build host) ───
# `check` above links ${.OBJDIR}/libtessera_core.a, which with MK_AUTO_OBJ=no
# is the CROSS archive kept in-tree for TESSERA_CORE_LIB. On a FreeBSD host
# that is the right thing; on the macOS build host it links host test objects
# against aarch64-FreeBSD code and fails with "symbol(s) not found for
# architecture arm64", which reads like a missing library. hostcheck builds a
# separate host-native archive under build-host/ and never touches the cross
# artifacts.
hostcheck:
	sh ${.CURDIR}/../../scripts/core-host-tests.sh -k

CLEANFILES+= ${TEST_BINS} ${BENCH_SHA_BIN}
CLEANDIRS+= build-host

.include <bsd.lib.mk>
