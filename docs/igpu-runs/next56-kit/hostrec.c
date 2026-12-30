/* hostrec OUT: what the host was doing, on disk before the next sample (O_DSYNC). A thread pinned to each CPU counts every 50 ms; every
 * 200 ms one line names the CPUs whose thread has not run for 300 ms, so the first CPU to stop is on record. SIGTERM ends it. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
static _Atomic long seen[256];
static volatile sig_atomic_t quit;
static void stop(int s) { (void)s; quit = 1; }
static long ms(clockid_t c) { struct timespec t; clock_gettime(c, &t); return t.tv_sec * 1000L + t.tv_nsec / 1000000; }
static void *beat(void *a)
{
	long c = (long)a; cpu_set_t s; CPU_ZERO(&s); CPU_SET(c, &s);
	pthread_setaffinity_np(pthread_self(), sizeof(s), &s);
	while (!quit) { seen[c] = ms(CLOCK_MONOTONIC); usleep(50000); }
	return NULL;
}
int main(int ac, char **av)
{
	int n = sysconf(_SC_NPROCESSORS_ONLN), fd, k; long c, m; char b[2048]; pthread_t t;
	if (ac < 2 || n > 256 || (fd = open(av[1], O_WRONLY | O_CREAT | O_APPEND | O_DSYNC, 0644)) < 0) { perror("hostrec"); return 1; }
	signal(SIGTERM, stop); signal(SIGINT, stop);
	for (c = 0; c < n; c++) { seen[c] = ms(CLOCK_MONOTONIC); if (pthread_create(&t, NULL, beat, (void *)c)) return 1; }
	while (!quit) {
		usleep(200000); m = ms(CLOCK_MONOTONIC); long r = ms(CLOCK_REALTIME);
		k = snprintf(b, sizeof(b), "%ld.%03ld", r / 1000, r % 1000);
		for (c = 0; c < n; c++) if (m - seen[c] > 300) k += snprintf(b + k, sizeof(b) - k, " cpu%ld:%ldms", c, m - seen[c]);
		b[k++] = '\n'; if (write(fd, b, k) != k) return 1;
	}
	return 0;
}
