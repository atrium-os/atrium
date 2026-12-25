/* Bring-up stand-in for the Khronos loader: libvulkan.so.1 that hands
 * every lookup straight to atrium-vk-icd (one driver, no layers). Not
 * shipped; the phase 0 runs use the real loader. */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
typedef void (*PFN)(void);
typedef PFN (*GIPA)(void *, const char *);
typedef int (*NEG)(uint32_t *);
static GIPA gipa;
static void init(void) {
	if (gipa) return;
	void *h = dlopen("libatrium_vk_icd.so", RTLD_NOW | RTLD_LOCAL);
	if (!h) { fprintf(stderr, "vkshim: %s\n", dlerror()); return; }
	NEG neg = (NEG)dlsym(h, "vk_icdNegotiateLoaderICDInterfaceVersion");
	uint32_t v = 5;
	if (neg) neg(&v);
	gipa = (GIPA)dlsym(h, "vk_icdGetInstanceProcAddr");
}
PFN vkGetInstanceProcAddr(void *instance, const char *name) {
	init();
	return gipa ? gipa(instance, name) : 0;
}
