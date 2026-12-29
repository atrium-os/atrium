# atrium_gpu_amd.ko — §4.1 GPU module: compute/render driver, owns
# /dev/atrium-gpu0. Attaches to the "atrium_gpu" child the base (pci) module
# creates; reaches the shared softc via device_get_softc(device_get_parent(dev)).
# Depends on the base module.
KMOD=	atrium_gpu_amd
# The display engine is its own module now (../display/) — see the §4.1 split.
SRCS=	module.c firmware.c gmc.c bo.c cp.c irq.c vm.c glue.c pgate.c queue.c clear.c si_client.c
SRCS+=	device_if.h bus_if.h pci_if.h

.if ${MACHINE_ARCH} == "aarch64"
SRCS+=		klp_stub_pool.c
EXPORT_SYMS=	klp_stub_pool_start klp_stub_pool_end
.endif

.PATH:	${.CURDIR}/..
CFLAGS+= -I${.CURDIR}/..

# The front-end (client node ioctls, VM/BO/syncobj fd objects) is Rust
# (../rs/README.md, kernel security review 2026-11-07 D2): amd_frontend.rs is
# the crate root, compiled by freebsd-kpi-rs's kmod.rust.mk (sys/rust in the
# source tree; our patches are kmod-rust-spike/kpi-patches;
# scripts/gpu-kmod-rust.sh sets it up and builds). bindgen turns ../rs/sys.h
# into the crate's C declarations, only these items; the softc is opaque
# (declared in ../rs/sys.rs).
RUST_SRCS=	amd_frontend.rs
RUST_BINDGEN_HDR= ../rs/sys.h
RUST_BINDGEN_ALLOW= atrium_amd_(bo|vm|dma_page|syncobj|client)|atrium_gpu_.*|ATRIUM_GPU_.*|ATRIUM_AMD_(BO_MAX_PAGES|BO_MAX_BIND|NHWQ|BO_VA_BASE|VM_MAX_BO|VM_NUM_PT|SI_MAX_PENDING|CWSR_SAVE_BYTES)|atrium_rs_ioc|ATRIUM_RS_IOC_.*|amd_rs_(cur_ruid|cur_jail_id|quota_limit|queue_limit|gfx_queues|quota_refused|backend|irqs|syncobj_count|syncobj_spin_us|should_yield|grant_count|cdev_softc|state|defer_count|q_.*|doorbell_pa|vm_null_pd|watchdog_arm|ctl_open|power_lease_.*|broker_lease_.*|compositor_lease_.*|is_compositor_jail|monotonic_ns|cwsr_ready)|AMD_RS_(Q|CNT|STOP)_.*|amd_rs_q_count|amd_rs_cnt|amd_rs_stop|amd_rs_(sc_lock|sc_unlock|sc_assert|ticks|hang_ticks_locked|count_locked|q_report_stop)|ATRIUM_AMD_MAX_PENDING|amd_hwq_defer_kick|amd_queue_(program|stop)|ATRIUM_AMD_(GFX|COMPUTE)_(QID|DOORBELL)|ATRIUM_AMD_QUEUE_WAIT_MS|amd_si_(uq_.*|set_reset_budget|ban_until_ns)|amd_rs_(priv_driver|mmap_object|bo_mmap|is_si)|amd_bo_(xfer_user|seal_revoke_writes|migrate|migrate_.*)|amd_vram_free|AMD_VM_(WRITE|EXEC|DCC)

# Build identity for the gpu-isolation attestation gate (gpu-isolation.md,
# "Attestation freshness"): the last commit that touched the driver tree, with
# -dirty when it has uncommitted changes, so an attestation can never vouch for
# a build it did not test, and commits elsewhere in the repo don't make it
# stale. Override with `make ATRIUM_BUILD_ID=...` where there is no git (the
# cloud VM builds from a tarball, so pass the host's value).
ATRIUM_BUILD_ID?= ${:!sh ${.CURDIR}/../build-id.sh!}
CFLAGS+= -DATRIUM_BUILD_ID=\"${ATRIUM_BUILD_ID}\"

.include <bsd.kmod.mk>

modsys.rs: ${.CURDIR}/../rs/sys.h ${.CURDIR}/../atrium_gpu_amd_abi.h ${.CURDIR}/../../include/atrium/gpu_abi_v3.h

.if ${MACHINE_ARCH} == "aarch64"
.if empty(LDFLAGS:M*--build-id*)
LDFLAGS+=	--build-id=sha1
.endif
.if empty(CFLAGS:M-fpatchable-function-entry=*)
CFLAGS+=	-fpatchable-function-entry=2,0
.endif
.if defined(RUST_SRCS) && !empty(RUST_SRCS) && empty(RUSTFLAGS:M-Zpatchable-function-entry=*)
RUSTFLAGS+=	-Zpatchable-function-entry=2,0
.endif
.endif
