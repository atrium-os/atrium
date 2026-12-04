/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * atrium-bootfb — userspace-mappable cdev for firmware boot framebuffers.
 *
 * Probes boot framebuffer metadata in priority order:
 *   1. UEFI GOP (`MODINFOMD_EFI_FB`, arm64 & amd64)
 *   2. BIOS VESA (`MODINFOMD_VBE_FB`, amd64 `vt_vbefb`)
 *   3. FDT `/chosen` `simple-framebuffer` (arm64 FDT `vt_simplefb`)
 *
 * vt(4) already maps and writes to this same memory; we coexist by
 * mapping the same physical region into userspace via this cdev's
 * d_mmap callback with write-combining attributes. Userspace writes
 * (`atrium-splash` or `frescod` in BootFb scanout mode) immediately
 * paint over vt's console text.
 *
 * No exclusive ownership of the device is taken. When a native GPU
 * driver (e.g. atrium-gpu-amd or atrium-virtio-gpu) claims scanout,
 * the firmware framebuffer is no longer scanned out.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/kernel.h>
#include <sys/limits.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/module.h>
#include <sys/mutex.h>
#include <sys/linker.h>
#include <sys/proc.h>
#include <sys/sx.h>
#include <sys/uio.h>

#include <vm/vm.h>
#include <vm/pmap.h>

#include "opt_platform.h"

#include <machine/metadata.h>

#ifdef FDT
#include <dev/ofw/openfirm.h>
#include <dev/ofw/ofw_subr.h>
#endif

#include "atrium_bootfb.h"

#define ATRIUM_BOOTFB_NAME	"atrium-bootfb0"

/* Sanity bounds against malformed firmware tables. */
#define ATRIUM_BOOTFB_MAX_DIM	16384u
#define ATRIUM_BOOTFB_MAX_SIZE	(256ULL * 1024ULL * 1024ULL)

struct atrium_bootfb_raw {
	uint64_t	paddr;
	uint64_t	raw_size;
	uint64_t	stride_bytes;
	uint32_t	width;
	uint32_t	height;
	uint32_t	bpp;
	uint32_t	mask_red;
	uint32_t	mask_green;
	uint32_t	mask_blue;
	uint32_t	mask_reserved;
	uint32_t	source;
};

struct atrium_bootfb_softc {
	struct cdev		*cdev;
	struct atrium_bootfb_info info;
	uint64_t		paddr;	/* fb physical base */
	int			attached;
};

static struct atrium_bootfb_softc atrium_bootfb_sc;

static d_open_t  atrium_bootfb_open;
static d_close_t atrium_bootfb_close;
static d_ioctl_t atrium_bootfb_ioctl;
static d_mmap_t  atrium_bootfb_mmap;

static struct cdevsw atrium_bootfb_cdevsw = {
	.d_version = D_VERSION,
	.d_open    = atrium_bootfb_open,
	.d_close   = atrium_bootfb_close,
	.d_ioctl   = atrium_bootfb_ioctl,
	.d_mmap    = atrium_bootfb_mmap,
	.d_name    = "atrium-bootfb",
};

static int
atrium_bootfb_open(struct cdev *dev, int oflags, int devtype, struct thread *td)
{
	(void)dev; (void)oflags; (void)devtype; (void)td;
	return (0);
}

static int
atrium_bootfb_close(struct cdev *dev, int fflag, int devtype, struct thread *td)
{
	(void)dev; (void)fflag; (void)devtype; (void)td;
	return (0);
}

static int
atrium_bootfb_ioctl(struct cdev *dev, u_long cmd, caddr_t data, int fflag,
                    struct thread *td)
{
	struct atrium_bootfb_softc *sc = &atrium_bootfb_sc;
	(void)dev; (void)fflag; (void)td;

	if (!sc->attached)
		return (ENXIO);

	switch (cmd) {
	case ATRIUM_BOOTFB_IOC_GET_INFO:
		memcpy(data, &sc->info, sizeof(sc->info));
		return (0);
	default:
		return (ENOTTY);
	}
}

/*
 * Map a page of the framebuffer to userspace. Reject negative or
 * out-of-range offsets and executable mappings; use write-combining so
 * sequential CPU blits coalesce on the bus.
 */
static int
atrium_bootfb_mmap(struct cdev *dev, vm_ooffset_t offset, vm_paddr_t *paddr,
                   int nprot, vm_memattr_t *memattr)
{
	struct atrium_bootfb_softc *sc = &atrium_bootfb_sc;
	(void)dev;

	if (!sc->attached)
		return (ENXIO);
	if ((nprot & VM_PROT_EXECUTE) != 0)
		return (EACCES);
	if (offset < 0 || (uint64_t)offset >= sc->info.size)
		return (EINVAL);

	*paddr = (vm_paddr_t)(sc->paddr + (uint64_t)offset);
	*memattr = VM_MEMATTR_WRITE_COMBINING;
	return (0);
}

/*
 * Return the 1-based index of the highest set bit in `v` (0 if `v == 0`).
 */
static uint32_t
highest_bit_u32(uint32_t v)
{
	uint32_t n = 0;

	while (v != 0) {
		n++;
		v >>= 1;
	}
	return (n);
}

/*
 * Extract LSB shift and contiguous bit width from a channel bitmask.
 * Returns 1 if the mask is zero or a single contiguous run of 1-bits,
 * 0 if discontiguous.
 */
static int
mask_to_shift_bits(uint32_t mask, uint8_t *shift, uint8_t *bits)
{
	uint8_t s = 0, b = 0;

	if (mask == 0) {
		*shift = 0;
		*bits = 0;
		return (1);
	}
	while ((mask & 1u) == 0) {
		s++;
		mask >>= 1;
	}
	while ((mask & 1u) != 0) {
		b++;
		mask >>= 1;
	}
	*shift = s;
	*bits = b;
	return (mask == 0);
}

/*
 * Classify well-known 16/24/32 bpp little-endian pixel layouts from
 * their channel bitmasks. Exotic layouts report FORMAT_UNKNOWN while
 * still exposing exact masks, shifts, and bit widths.
 */
static uint32_t
classify_format(uint32_t bpp, uint32_t mr, uint32_t mg, uint32_t mb)
{
	if (bpp == 32) {
		/* BGRA8888 / BGRX8888: memory order [B, G, R, A/X]. */
		if (mb == 0x000000FFu && mg == 0x0000FF00u && mr == 0x00FF0000u)
			return (ATRIUM_BOOTFB_FORMAT_BGRA8);
		/* RGBA8888 / RGBX8888: memory order [R, G, B, A/X]. */
		if (mr == 0x000000FFu && mg == 0x0000FF00u && mb == 0x00FF0000u)
			return (ATRIUM_BOOTFB_FORMAT_RGBA8);
		/* XRGB8888: memory order [X/A, R, G, B]. */
		if (mr == 0x0000FF00u && mg == 0x00FF0000u && mb == 0xFF000000u)
			return (ATRIUM_BOOTFB_FORMAT_XRGB8);
	} else if (bpp == 24) {
		/* BGR24: memory order [B, G, R]. */
		if (mb == 0x000000FFu && mg == 0x0000FF00u && mr == 0x00FF0000u)
			return (ATRIUM_BOOTFB_FORMAT_BGR24);
		/* RGB24: memory order [R, G, B]. */
		if (mr == 0x000000FFu && mg == 0x0000FF00u && mb == 0x00FF0000u)
			return (ATRIUM_BOOTFB_FORMAT_RGB24);
	} else if (bpp == 16) {
		/* RGB565 little-endian: R[15:11], G[10:5], B[4:0]. */
		if (mr == 0x0000F800u && mg == 0x000007E0u && mb == 0x0000001Fu)
			return (ATRIUM_BOOTFB_FORMAT_RGB565);
	}
	return (ATRIUM_BOOTFB_FORMAT_UNKNOWN);
}

static const char *
source_name(uint32_t source)
{
	switch (source) {
	case ATRIUM_BOOTFB_SOURCE_EFIFB:    return ("efifb");
	case ATRIUM_BOOTFB_SOURCE_VBEFB:    return ("vbefb");
	case ATRIUM_BOOTFB_SOURCE_SIMPLEFB: return ("simplefb");
	default:                            return ("unknown");
	}
}

/*
 * Validate firmware-supplied geometry against zero dimensions, unsupported
 * bpp, overlapping/discontiguous masks, stride/size integer overflow, and
 * physical address wraparound before populating `sc`.
 */
static int
validate_and_fill(const struct atrium_bootfb_raw *raw,
                  struct atrium_bootfb_softc *sc)
{
	uint64_t bytes_per_px, min_stride, required_size;
	uint32_t bpp_mask, mr, mg, mb, mres;
	uint8_t sr, br, sg, bg, sb, bb, sres, bres;

	if (raw->paddr == 0 || (raw->paddr & (uint64_t)PAGE_MASK) != 0) {
		printf("atrium-bootfb: %s invalid/unaligned physical address 0x%jx, refusing\n",
		    source_name(raw->source), (uintmax_t)raw->paddr);
		return (EINVAL);
	}
	if (raw->width == 0 || raw->height == 0 ||
	    raw->width > ATRIUM_BOOTFB_MAX_DIM ||
	    raw->height > ATRIUM_BOOTFB_MAX_DIM) {
		printf("atrium-bootfb: %s invalid dimensions %ux%u, refusing\n",
		    source_name(raw->source), raw->width, raw->height);
		return (EINVAL);
	}
	if (raw->bpp != 16 && raw->bpp != 24 && raw->bpp != 32) {
		printf("atrium-bootfb: %s unsupported bpp %u, refusing\n",
		    source_name(raw->source), raw->bpp);
		return (EINVAL);
	}

	bytes_per_px = (uint64_t)(raw->bpp / 8u);
	min_stride = (uint64_t)raw->width * bytes_per_px;
	if (raw->stride_bytes < min_stride || raw->stride_bytes > UINT32_MAX) {
		printf("atrium-bootfb: %s invalid stride %ju (min %ju), refusing\n",
		    source_name(raw->source), (uintmax_t)raw->stride_bytes,
		    (uintmax_t)min_stride);
		return (EINVAL);
	}
	if (raw->stride_bytes > ATRIUM_BOOTFB_MAX_SIZE / (uint64_t)raw->height) {
		printf("atrium-bootfb: %s framebuffer size exceeds %ju bytes, refusing\n",
		    source_name(raw->source), (uintmax_t)ATRIUM_BOOTFB_MAX_SIZE);
		return (EINVAL);
	}
	required_size = (uint64_t)raw->height * raw->stride_bytes;
	if (required_size == 0 || raw->raw_size < required_size) {
		printf("atrium-bootfb: %s raw size %ju smaller than required %ju, refusing\n",
		    source_name(raw->source), (uintmax_t)raw->raw_size,
		    (uintmax_t)required_size);
		return (EINVAL);
	}
	if (raw->paddr > UINT64_MAX - required_size) {
		printf("atrium-bootfb: %s physical address overflow, refusing\n",
		    source_name(raw->source));
		return (EINVAL);
	}

	bpp_mask = (raw->bpp == 32) ? 0xFFFFFFFFu : ((1u << raw->bpp) - 1u);
	mr = raw->mask_red;
	mg = raw->mask_green;
	mb = raw->mask_blue;
	if (mr == 0 || mg == 0 || mb == 0 ||
	    ((mr | mg | mb) & ~bpp_mask) != 0 ||
	    (mr & mg) != 0 || (mr & mb) != 0 || (mg & mb) != 0) {
		printf("atrium-bootfb: %s malformed RGB masks R=%08x G=%08x B=%08x for %ubpp\n",
		    source_name(raw->source), mr, mg, mb, raw->bpp);
		return (EINVAL);
	}
	if (!mask_to_shift_bits(mr, &sr, &br) ||
	    !mask_to_shift_bits(mg, &sg, &bg) ||
	    !mask_to_shift_bits(mb, &sb, &bb)) {
		printf("atrium-bootfb: %s discontiguous RGB masks R=%08x G=%08x B=%08x\n",
		    source_name(raw->source), mr, mg, mb);
		return (EINVAL);
	}
	mres = (raw->mask_reserved & bpp_mask) & ~(mr | mg | mb);
	if (!mask_to_shift_bits(mres, &sres, &bres)) {
		sres = 0;
		bres = 0;
	}

	sc->paddr = raw->paddr;
	sc->info.size = required_size;
	sc->info.width = raw->width;
	sc->info.height = raw->height;
	sc->info.stride = (uint32_t)raw->stride_bytes;
	sc->info.format = classify_format(raw->bpp, mr, mg, mb);
	sc->info.mask_red = mr;
	sc->info.mask_green = mg;
	sc->info.mask_blue = mb;
	sc->info.mask_reserved = mres;
	sc->info.bpp = raw->bpp;
	sc->info.source = raw->source;
	sc->info.shift_red = sr;
	sc->info.shift_green = sg;
	sc->info.shift_blue = sb;
	sc->info.shift_reserved = sres;
	sc->info.bits_red = br;
	sc->info.bits_green = bg;
	sc->info.bits_blue = bb;
	sc->info.bits_reserved = bres;
	return (0);
}

#ifdef MODINFOMD_EFI_FB
static int
probe_efifb(struct atrium_bootfb_raw *raw)
{
	struct efi_fb *efb;
	uint32_t all_masks, depth, bpp;

	if (preload_kmdp == NULL)
		return (ENXIO);
	efb = (struct efi_fb *)preload_search_info(preload_kmdp,
	    MODINFO_METADATA | MODINFOMD_EFI_FB);
	if (efb == NULL)
		return (ENXIO);

	all_masks = efb->fb_mask_red | efb->fb_mask_green |
	    efb->fb_mask_blue | efb->fb_mask_reserved;
	depth = highest_bit_u32(all_masks);
	if (depth == 0)
		return (EINVAL);
	bpp = (depth + 7u) & ~7u;
	if (bpp != 16 && bpp != 24 && bpp != 32)
		return (EINVAL);

	bzero(raw, sizeof(*raw));
	raw->source = ATRIUM_BOOTFB_SOURCE_EFIFB;
	raw->paddr = efb->fb_addr;
	raw->raw_size = efb->fb_size;
	raw->width = efb->fb_width;
	raw->height = efb->fb_height;
	/* efi_fb->fb_stride is in pixels (matches vt_efifb). */
	raw->stride_bytes = (uint64_t)efb->fb_stride * (uint64_t)(bpp / 8u);
	raw->bpp = bpp;
	raw->mask_red = efb->fb_mask_red;
	raw->mask_green = efb->fb_mask_green;
	raw->mask_blue = efb->fb_mask_blue;
	raw->mask_reserved = efb->fb_mask_reserved;
	return (0);
}
#endif /* MODINFOMD_EFI_FB */

#ifdef MODINFOMD_VBE_FB
static int
probe_vbefb(struct atrium_bootfb_raw *raw)
{
	struct vbe_fb *vfb;
	uint32_t bpp;

	if (preload_kmdp == NULL)
		return (ENXIO);
	vfb = (struct vbe_fb *)preload_search_info(preload_kmdp,
	    MODINFO_METADATA | MODINFOMD_VBE_FB);
	if (vfb == NULL)
		return (ENXIO);

	if (vfb->fb_bpp == 0 || vfb->fb_bpp > 32)
		return (EINVAL);
	bpp = (vfb->fb_bpp + 7u) & ~7u;
	if (bpp != 16 && bpp != 24 && bpp != 32)
		return (EINVAL);

	bzero(raw, sizeof(*raw));
	raw->source = ATRIUM_BOOTFB_SOURCE_VBEFB;
	raw->paddr = vfb->fb_addr;
	raw->raw_size = vfb->fb_size;
	raw->width = vfb->fb_width;
	raw->height = vfb->fb_height;
	/* vbe_fb->fb_stride is in pixels (matches vt_vbefb / libi386 vbe.c). */
	raw->stride_bytes = (uint64_t)vfb->fb_stride * (uint64_t)(bpp / 8u);
	raw->bpp = bpp;
	raw->mask_red = vfb->fb_mask_red;
	raw->mask_green = vfb->fb_mask_green;
	raw->mask_blue = vfb->fb_mask_blue;
	raw->mask_reserved = vfb->fb_mask_reserved;
	return (0);
}
#endif /* MODINFOMD_VBE_FB */

#ifdef FDT
static int
probe_simplefb(struct atrium_bootfb_raw *raw)
{
	phandle_t chosen, node;
	char compat[256];
	char fmt[32];
	ssize_t len, flen, off;
	size_t slen;
	pcell_t width, height, stride;
	bus_addr_t paddr;
	bus_size_t size;
	int found = 0;

	chosen = OF_finddevice("/chosen");
	if (chosen == (phandle_t)-1 || chosen == 0)
		return (ENXIO);

	for (node = OF_child(chosen); node != 0; node = OF_peer(node)) {
		bzero(compat, sizeof(compat));
		len = OF_getprop(node, "compatible", compat, sizeof(compat) - 1);
		if (len <= 0)
			continue;
		/* OF_getprop returns the unclamped property length; bound to buffer. */
		if ((size_t)len > sizeof(compat) - 1)
			len = (ssize_t)(sizeof(compat) - 1);
		for (off = 0; off < len; ) {
			slen = strnlen(compat + off, (size_t)(len - off));
			if (slen == sizeof("simple-framebuffer") - 1 &&
			    strcmp(compat + off, "simple-framebuffer") == 0) {
				found = 1;
				break;
			}
			off += (ssize_t)slen + 1;
		}
		if (found)
			break;
	}
	if (!found)
		return (ENXIO);

	bzero(fmt, sizeof(fmt));
	flen = OF_getprop(node, "format", fmt, sizeof(fmt) - 1);
	if (OF_getencprop(node, "width", &width, sizeof(width)) != sizeof(width) ||
	    OF_getencprop(node, "height", &height, sizeof(height)) != sizeof(height) ||
	    OF_getencprop(node, "stride", &stride, sizeof(stride)) != sizeof(stride) ||
	    flen <= 0 || (size_t)flen >= sizeof(fmt))
		return (EINVAL);

	paddr = 0;
	size = 0;
	if (ofw_reg_to_paddr(node, 0, &paddr, &size, NULL) != 0)
		return (ENXIO);

	bzero(raw, sizeof(*raw));
	raw->source = ATRIUM_BOOTFB_SOURCE_SIMPLEFB;
	raw->paddr = (uint64_t)paddr;
	raw->raw_size = (uint64_t)size;
	raw->width = width;
	raw->height = height;
	/* FDT simple-framebuffer `stride` property is already in bytes. */
	raw->stride_bytes = (uint64_t)stride;

	if (strcmp(fmt, "a8r8g8b8") == 0 || strcmp(fmt, "x8r8g8b8") == 0) {
		raw->bpp = 32;
		raw->mask_red = 0x00FF0000u;
		raw->mask_green = 0x0000FF00u;
		raw->mask_blue = 0x000000FFu;
		raw->mask_reserved = 0xFF000000u;
	} else if (strcmp(fmt, "a8b8g8r8") == 0 || strcmp(fmt, "x8b8g8r8") == 0) {
		raw->bpp = 32;
		raw->mask_red = 0x000000FFu;
		raw->mask_green = 0x0000FF00u;
		raw->mask_blue = 0x00FF0000u;
		raw->mask_reserved = 0xFF000000u;
	} else if (strcmp(fmt, "r8g8b8") == 0) {
		raw->bpp = 24;
		raw->mask_red = 0x00FF0000u;
		raw->mask_green = 0x0000FF00u;
		raw->mask_blue = 0x000000FFu;
		raw->mask_reserved = 0;
	} else if (strcmp(fmt, "b8g8r8") == 0) {
		raw->bpp = 24;
		raw->mask_red = 0x000000FFu;
		raw->mask_green = 0x0000FF00u;
		raw->mask_blue = 0x00FF0000u;
		raw->mask_reserved = 0;
	} else if (strcmp(fmt, "r5g6b5") == 0) {
		raw->bpp = 16;
		raw->mask_red = 0x0000F800u;
		raw->mask_green = 0x000007E0u;
		raw->mask_blue = 0x0000001Fu;
		raw->mask_reserved = 0;
	} else if (strcmp(fmt, "x2r10g10b10") == 0 ||
	           strcmp(fmt, "a2r10g10b10") == 0) {
		raw->bpp = 32;
		raw->mask_red = 0x3FF00000u;
		raw->mask_green = 0x000FFC00u;
		raw->mask_blue = 0x000003FFu;
		raw->mask_reserved = 0xC0000000u;
	} else {
		printf("atrium-bootfb: simplefb unsupported format '%s'\n", fmt);
		return (EINVAL);
	}
	return (0);
}
#endif /* FDT */

static int
atrium_bootfb_attach(void)
{
	struct atrium_bootfb_softc *sc = &atrium_bootfb_sc;
	struct atrium_bootfb_raw raw;
	struct make_dev_args args;
	int err, have_fb = 0;

	bzero(sc, sizeof(*sc));

#ifdef MODINFOMD_EFI_FB
	if (!have_fb && probe_efifb(&raw) == 0 &&
	    validate_and_fill(&raw, sc) == 0)
		have_fb = 1;
#endif
#ifdef MODINFOMD_VBE_FB
	if (!have_fb && probe_vbefb(&raw) == 0 &&
	    validate_and_fill(&raw, sc) == 0)
		have_fb = 1;
#endif
#ifdef FDT
	if (!have_fb && probe_simplefb(&raw) == 0 &&
	    validate_and_fill(&raw, sc) == 0)
		have_fb = 1;
#endif

	if (!have_fb) {
		printf("atrium-bootfb: no supported boot framebuffer found "
		       "(EFI GOP, VBE, or FDT simple-framebuffer)\n");
		return (ENXIO);
	}

	sc->attached = 1;
	make_dev_args_init(&args);
	args.mda_devsw = &atrium_bootfb_cdevsw;
	args.mda_uid   = UID_ROOT;
	args.mda_gid   = GID_OPERATOR;
	args.mda_mode  = 0660;
	err = make_dev_s(&args, &sc->cdev, ATRIUM_BOOTFB_NAME);
	if (err != 0) {
		sc->attached = 0;
		printf("atrium-bootfb: make_dev_s failed: %d\n", err);
		return (err);
	}
	printf("atrium-bootfb: %s %ux%u %ubpp stride=%u format=%u "
	       "(R=%08x@%u/%u G=%08x@%u/%u B=%08x@%u/%u A=%08x@%u/%u) "
	       "at phys 0x%016jx, %ju bytes\n",
	    source_name(sc->info.source),
	    sc->info.width, sc->info.height, sc->info.bpp,
	    sc->info.stride, sc->info.format,
	    sc->info.mask_red, sc->info.shift_red, sc->info.bits_red,
	    sc->info.mask_green, sc->info.shift_green, sc->info.bits_green,
	    sc->info.mask_blue, sc->info.shift_blue, sc->info.bits_blue,
	    sc->info.mask_reserved, sc->info.shift_reserved, sc->info.bits_reserved,
	    (uintmax_t)sc->paddr, (uintmax_t)sc->info.size);
	return (0);
}

static int
atrium_bootfb_detach(void)
{
	struct atrium_bootfb_softc *sc = &atrium_bootfb_sc;

	if (sc->cdev != NULL) {
		destroy_dev(sc->cdev);
		sc->cdev = NULL;
	}
	sc->attached = 0;
	return (0);
}

static int
atrium_bootfb_modevent(module_t mod, int what, void *arg)
{
	(void)mod; (void)arg;
	switch (what) {
	case MOD_LOAD:    return (atrium_bootfb_attach());
	case MOD_UNLOAD:  return (atrium_bootfb_detach());
	case MOD_QUIESCE: return (0);
	default:          return (EOPNOTSUPP);
	}
}

static moduledata_t atrium_bootfb_mod = {
	"atrium_bootfb",
	atrium_bootfb_modevent,
	NULL
};

DECLARE_MODULE(atrium_bootfb, atrium_bootfb_mod, SI_SUB_DRIVERS, SI_ORDER_ANY);
MODULE_VERSION(atrium_bootfb, 1);
