/* Probe for scripts/commit-limit: is memory a program unmaps given back to a jail's
 * swapuse limit? Run inside a jail with swapuse:deny (the jail of commit-limit-vm-check.sh).
 *   0, 3: a 16 MiB mapping made with MAP_NOCORE first, blocks until refused, unmap it: given back
 *   1, 2: 1 MiB blocks until refused (2: touched), unmap the 100 lowest: on 2026-12-27 none came back
 * Build: cc --target=x86_64-unknown-freebsd --sysroot=$SYSROOT -static -O1. Not yet a gate. */
#include <sys/mman.h>
#include <stdio.h>
#include <errno.h>
#include <unistd.h>
#include <stdlib.h>
#include <string.h>
#define M (1u << 20)
static int more(void) { int k = 0; for (; k < 300; k++) if (mmap(0, M, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANON, -1, 0) == MAP_FAILED) break; return k; }
int main(int argc, char **argv) {
    int mode = argc > 1 ? atoi(argv[1]) : 0;
    if (mode == 0 || mode == 3) {
        char *spare = mmap(0, 16 * M, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANON|MAP_NOCORE, -1, 0);
        int n = more();
        if (mode == 3) memset(spare, 0, 4096);
        munmap(spare, 16 * M);
        printf("mode %d, spare mapped MAP_NOCORE: refused after %d MiB; spare unmapped: %d MiB more\n", mode, n, more());
    } else {
        char *b[400]; int n = 0;
        for (;;) { char *p = mmap(0, M, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANON, -1, 0); if (p == MAP_FAILED) break; if (mode == 2) memset(p, 1, M); b[n++] = p; }
        int lo = b[0] < b[1] ? 0 : n - 100;    /* the 100 blocks lowest in memory */
        for (int i = 0; i < 100; i++) munmap(b[lo + i], M);
        int k1 = more();
        printf("mode %d (%s): refused after %d MiB; addresses go %s; 100 lowest blocks unmapped: %d MiB more\n", mode, mode == 2 ? "touched" : "untouched", n, b[0] < b[1] ? "up" : "down", k1);
    }
    return 0;
}
