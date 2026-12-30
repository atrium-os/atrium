/* trailer (guest): numbered lines straight to COM1 with outb, as the driver's trail does, until killed. For the crash test: the host's last
 * line must be at most one behind the time of the crash. "@t N seconds.micros" */
#include <sys/types.h>
#include <machine/cpufunc.h>
#include <fcntl.h>
#include <stdio.h>
#include <time.h>
int main(void)
{
	struct timespec t; char b[64], *p; unsigned long n = 0;
	if (open("/dev/io", O_RDWR) < 0) { perror("/dev/io"); return 1; }
	for (;; n++) {
		clock_gettime(CLOCK_REALTIME, &t);
		snprintf(b, sizeof(b), "\n@t %lu %ld.%06ld\n", n, (long)t.tv_sec, t.tv_nsec / 1000);
		for (p = b; *p; p++) outb(0x3f8, *p);
	}
}
