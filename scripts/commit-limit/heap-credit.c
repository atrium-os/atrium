/* Is heap memory a program frees given back to a jail's swapuse limit?
 * grow: malloc 150 x 1 MiB and touch; free all; wait; then ask the kernel directly for
 * 150 MiB (mmap), which fits under 256 MiB only if the freed heap was credited. */
#include <sys/mman.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>
#define M (1u << 20)
int main(int argc, char **argv) {
    int wait = argc > 1 ? atoi(argv[1]) : 15;
    static char *b[150]; int n = 0;
    for (; n < 150; n++) { b[n] = malloc(M); if (!b[n]) break; memset(b[n], 1, M); }
    printf("grew to %d MiB\n", n); fflush(stdout); sleep(3);
    for (int i = 0; i < n; i++) free(b[i]);
    printf("freed all\n"); fflush(stdout); sleep(wait);
    char *p = mmap(0, 150 * M, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANON, -1, 0);
    printf("150 MiB from the kernel after the free: %s\n", p == MAP_FAILED ? "refused" : "ok");
    if (p != MAP_FAILED) munmap(p, 150 * M);
    int k = 0; for (; k < 150; k++) { b[k] = malloc(M); if (!b[k]) break; memset(b[k], 1, M); }
    printf("grew again through malloc to %d MiB\n", k); fflush(stdout); sleep(3);
    return 0;
}
