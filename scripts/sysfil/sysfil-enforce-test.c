/*
 * sysfil-enforce-test: positive and negative enforcement checks for promoted
 * [sysfil_class_modes] profiles in FreeBSD 16 jails (docs/spec/jail-sysfil.md).
 *
 * usage: sysfil-enforce-test <class>
 *   where <class> is one of:
 *     app, calendar-store, develop, device, fenestrad, fuse-server,
 *     networked, renderer, share-server, terminal, usb-driver
 */
#include <sys/types.h>
#include <sys/eventfd.h>
#include <sys/filio.h>
#include <sys/ioctl.h>
#include <sys/ktrace.h>
#include <sys/mman.h>
#include <sys/procdesc.h>
#include <sys/ptrace.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>

#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <unistd.h>

#define IOC_DIOCGSECTORSIZE   0x40046480UL
#define IOC_DIOCGMEDIASIZE    0x40086481UL
#define IOC_FIOSSHMLPGCNF     0x80306664UL
#define IOC_HIDIOCGRAWINFO    0x40085520UL
#define IOC_HIDIOCGRAWNAME128 0x40805521UL
#define IOC_USB_GET_DEVINFO   0x41705570UL
#define IOC_SIOCGIFAFLAG_IN6  0xc1206949UL
#define IOC_USB_FS_START      0x800155c0UL
#define IOC_USB_SET_PWR       0x80045580UL
#define OPT_IPV6_MSFILTER     74

static int fails = 0;

static void
check_ok(const char *name, int cond)
{
	if (cond) {
		printf("  ok %s\n", name);
	} else {
		printf("  FAIL %s (errno=%d: %s)\n", name, errno, strerror(errno));
		fails++;
	}
}

static void
check_errno(const char *name, int rc, int want_errno)
{
	if (rc < 0 && errno == want_errno) {
		printf("  ok %s (errno=%d)\n", name, errno);
	} else {
		printf("  FAIL %s (rc=%d errno=%d: %s, expected errno=%d)\n",
		    name, rc, errno, strerror(errno), want_errno);
		fails++;
	}
}

static void
check_not_eperm(const char *name, int rc)
{
	if (rc == 0 || errno != EPERM) {
		printf("  ok %s (passed sysfil, rc=%d errno=%d)\n", name, rc, rc < 0 ? errno : 0);
	} else {
		printf("  FAIL %s (blocked by sysfil EPERM)\n", name);
		fails++;
	}
}

static void
check_not_enosys(const char *name, int rc)
{
	if (rc == 0 || errno != ENOSYS) {
		printf("  ok %s (passed sysfil, rc=%d errno=%d)\n", name, rc, rc < 0 ? errno : 0);
	} else {
		printf("  FAIL %s (blocked by sysfil ENOSYS)\n", name);
		fails++;
	}
}

static void
test_pdfork_ok(const char *name)
{
	int fdp = -1;
	pid_t pid;

	errno = 0;
	pid = pdfork(&fdp, 0);
	if (pid < 0) {
		printf("  FAIL %s (pdfork failed errno=%d: %s)\n", name, errno, strerror(errno));
		fails++;
		return;
	}
	if (pid == 0)
		_exit(0);
	if (fdp >= 0)
		close(fdp);
	printf("  ok %s\n", name);
}

static void
test_fork_ok(const char *name, int do_ptrace)
{
	pid_t pid;
	int st = 0;

	errno = 0;
	pid = fork();
	if (pid < 0) {
		printf("  FAIL %s (fork failed errno=%d: %s)\n", name, errno, strerror(errno));
		fails++;
		return;
	}
	if (pid == 0) {
		if (do_ptrace) {
			if (ptrace(PT_TRACE_ME, 0, NULL, 0) != 0)
				_exit(91);
		}
		_exit(0);
	}
	if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
		printf("  FAIL %s (waitpid st=%d exit=%d)\n", name, st, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
		fails++;
	} else {
		printf("  ok %s\n", name);
	}
}

int
main(int argc, char **argv)
{
	const char *cls;
	int pfd[2] = { -1, -1 };
	int usock = -1;
	int isock = -1;
	int i6sock = -1;
	int n = 0;
	socklen_t slen = sizeof(n);
	char buf[256];
	uint64_t u64 = 0;
	int one = 1;

	if (argc != 2) {
		fprintf(stderr, "usage: sysfil-enforce-test <class>\n");
		return (2);
	}
	cls = argv[1];
	memset(buf, 0, sizeof(buf));

	/* Baseline positive operations allowed in all classes. */
	check_ok("base: pipe()", pipe(pfd) == 0);
	errno = 0;
	check_ok("base: ioctl(FIONREAD)", ioctl(pfd[0], FIONREAD, &n) == 0);
	usock = socket(AF_UNIX, SOCK_STREAM, 0);
	check_ok("base: socket(AF_UNIX)", usock >= 0);

	/* Common negative controls forbidden in EVERY shipped class. */
	errno = 0;
	check_errno("deny: syscall(SYS_kqueuex)", (int)syscall(SYS_kqueuex, 0), ENOSYS);
	errno = 0;
	check_errno("deny: ioctl(FIOSSHMLPGCNF)", ioctl(pfd[0], IOC_FIOSSHMLPGCNF, buf), EPERM);
	errno = 0;
	check_errno("deny: setsockopt(SO_ACCEPTFILTER)",
	    setsockopt(usock, SOL_SOCKET, SO_ACCEPTFILTER, buf, sizeof(buf)), EPERM);
	errno = 0;
	check_errno("deny: setsockopt(SO_REUSEPORT_LB)",
	    setsockopt(usock, SOL_SOCKET, SO_REUSEPORT_LB, &one, sizeof(one)), EPERM);
	errno = 0;
	check_errno("deny: socket(AF_ROUTE)", socket(AF_ROUTE, SOCK_RAW, 0), EAFNOSUPPORT);

	if (strcmp(cls, "app") == 0 || strcmp(cls, "renderer") == 0) {
		int shmfd;
		errno = 0;
		shmfd = shm_open(SHM_ANON, O_RDWR | O_CREAT, 0600);
		check_ok("allow: shm_open(SHM_ANON)", shmfd >= 0);
		if (shmfd >= 0)
			close(shmfd);
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: mlockall()", mlockall(MCL_CURRENT), ENOSYS);
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(TIOCSCTTY)", ioctl(pfd[0], TIOCSCTTY, 0), EPERM);
		errno = 0;
		check_errno("deny: getsockopt(SO_ACCEPTCONN)",
		    getsockopt(usock, SOL_SOCKET, SO_ACCEPTCONN, &n, &slen), EPERM);
		errno = 0;
		check_errno("deny: socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0), EAFNOSUPPORT);
	} else if (strcmp(cls, "device") == 0) {
		errno = 0;
		check_not_eperm("allow: ioctl(HIDIOCGRAWINFO)", ioctl(pfd[0], IOC_HIDIOCGRAWINFO, buf));
		errno = 0;
		check_not_eperm("allow: ioctl(HIDIOCGRAWNAME_128)", ioctl(pfd[0], IOC_HIDIOCGRAWNAME128, buf));
		errno = 0;
		check_not_eperm("allow: ioctl(USB_GET_DEVICEINFO)", ioctl(pfd[0], IOC_USB_GET_DEVINFO, buf));
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(USB_FS_START)", ioctl(pfd[0], IOC_USB_FS_START, &n), EPERM);
		errno = 0;
		check_errno("deny: ioctl(DIOCGMEDIASIZE)", ioctl(pfd[0], IOC_DIOCGMEDIASIZE, &u64), EPERM);
		errno = 0;
		check_errno("deny: socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0), EAFNOSUPPORT);
	} else if (strcmp(cls, "networked") == 0) {
		int nlsock = -1;
		test_pdfork_ok("allow: pdfork()");
		errno = 0;
		isock = socket(AF_INET, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET)", isock >= 0);
		if (isock >= 0) {
			errno = 0;
			check_ok("allow: setsockopt(TCP_NODELAY)",
			    setsockopt(isock, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one)) == 0);
			errno = 0;
			check_ok("allow: setsockopt(IP_TOS)",
			    setsockopt(isock, IPPROTO_IP, IP_TOS, &one, sizeof(one)) == 0);
		}
		errno = 0;
		i6sock = socket(AF_INET6, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET6)", i6sock >= 0);
		errno = 0;
		nlsock = socket(AF_NETLINK, SOCK_RAW, 0);
		check_ok("allow: socket(AF_NETLINK)", nlsock >= 0);
		if (nlsock >= 0)
			close(nlsock);
		errno = 0;
		check_not_eperm("allow: ioctl(SIOCGIFAFLAG_IN6)",
		    ioctl(i6sock >= 0 ? i6sock : usock, IOC_SIOCGIFAFLAG_IN6, buf));
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(TIOCSCTTY)", ioctl(pfd[0], TIOCSCTTY, 0), EPERM);
		errno = 0;
		check_errno("deny: ioctl(DIOCGMEDIASIZE)", ioctl(pfd[0], IOC_DIOCGMEDIASIZE, &u64), EPERM);
		errno = 0;
		check_errno("deny: setsockopt(IPV6_MSFILTER)",
		    setsockopt(i6sock >= 0 ? i6sock : usock, IPPROTO_IPV6, OPT_IPV6_MSFILTER, buf, 16), EPERM);
	} else if (strcmp(cls, "share-server") == 0) {
		test_fork_ok("allow: fork()+waitpid()", 0);
		errno = 0;
		check_not_enosys("allow: mlockall()", mlockall(MCL_CURRENT));
		errno = 0;
		isock = socket(AF_INET, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET)", isock >= 0);
		if (isock >= 0) {
			errno = 0;
			check_ok("allow: setsockopt(TCP_NODELAY)",
			    setsockopt(isock, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one)) == 0);
			errno = 0;
			check_errno("deny: setsockopt(IP_TTL)",
			    setsockopt(isock, IPPROTO_IP, IP_TTL, &one, sizeof(one)), EPERM);
		}
		errno = 0;
		i6sock = socket(AF_INET6, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET6)", i6sock >= 0);
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(DIOCGMEDIASIZE)", ioctl(pfd[0], IOC_DIOCGMEDIASIZE, &u64), EPERM);
		errno = 0;
		check_errno("deny: ioctl(TIOCSCTTY)", ioctl(pfd[0], TIOCSCTTY, 0), EPERM);
		errno = 0;
		check_errno("deny: setsockopt(IPV6_MSFILTER)",
		    setsockopt(i6sock >= 0 ? i6sock : usock, IPPROTO_IPV6, OPT_IPV6_MSFILTER, buf, 16), EPERM);
	} else if (strcmp(cls, "calendar-store") == 0 || strcmp(cls, "fenestrad") == 0) {
		errno = 0;
		check_ok("allow: getsockopt(SO_ACCEPTCONN)",
		    getsockopt(usock, SOL_SOCKET, SO_ACCEPTCONN, &n, &slen) == 0);
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(TIOCSCTTY)", ioctl(pfd[0], TIOCSCTTY, 0), EPERM);
		errno = 0;
		check_errno("deny: socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0), EAFNOSUPPORT);
	} else if (strcmp(cls, "usb-driver") == 0) {
		int efd;
		errno = 0;
		efd = eventfd(0, 0);
		check_ok("allow: eventfd(__specialfd)", efd >= 0);
		if (efd >= 0)
			close(efd);
		errno = 0;
		check_ok("allow: getsockopt(SO_ACCEPTCONN)",
		    getsockopt(usock, SOL_SOCKET, SO_ACCEPTCONN, &n, &slen) == 0);
		errno = 0;
		check_not_eperm("allow: ioctl(USB_FS_START)", ioctl(pfd[0], IOC_USB_FS_START, &n));
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: ioctl(USB_SET_POWER_MODE)", ioctl(pfd[0], IOC_USB_SET_PWR, &n), EPERM);
		errno = 0;
		check_errno("deny: ioctl(DIOCGMEDIASIZE)", ioctl(pfd[0], IOC_DIOCGMEDIASIZE, &u64), EPERM);
		errno = 0;
		check_errno("deny: socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0), EAFNOSUPPORT);
	} else if (strcmp(cls, "fuse-server") == 0) {
		errno = 0;
		check_not_eperm("allow: ioctl(DIOCGSECTORSIZE)", ioctl(pfd[0], IOC_DIOCGSECTORSIZE, &n));
		errno = 0;
		check_not_eperm("allow: ioctl(DIOCGMEDIASIZE)", ioctl(pfd[0], IOC_DIOCGMEDIASIZE, &u64));
		errno = 0;
		check_errno("deny: fork()", (int)fork(), ENOSYS);
		errno = 0;
		check_errno("deny: getsockopt(SO_ACCEPTCONN)",
		    getsockopt(usock, SOL_SOCKET, SO_ACCEPTCONN, &n, &slen), EPERM);
		errno = 0;
		check_errno("deny: ioctl(USB_FS_START)", ioctl(pfd[0], IOC_USB_FS_START, &n), EPERM);
		errno = 0;
		check_errno("deny: socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0), EAFNOSUPPORT);
	} else if (strcmp(cls, "terminal") == 0) {
		test_fork_ok("allow: fork()+waitpid()", 0);
		errno = 0;
		isock = socket(AF_INET, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET)", isock >= 0);
		if (isock >= 0) {
			errno = 0;
			check_ok("allow: setsockopt(TCP_NODELAY)",
			    setsockopt(isock, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one)) == 0);
		}
		errno = 0;
		check_not_eperm("allow: ioctl(TIOCSCTTY)", ioctl(pfd[0], TIOCSCTTY, 0));
		errno = 0;
		check_errno("deny: ptrace(PT_TRACE_ME)", ptrace(PT_TRACE_ME, 0, NULL, 0), ENOSYS);
		errno = 0;
		check_errno("deny: ktrace()", ktrace("/nonexistent", 0, 0, 0), ENOSYS);
		errno = 0;
		i6sock = socket(AF_INET6, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET6)", i6sock >= 0);
		errno = 0;
		check_errno("deny: setsockopt(IPV6_MSFILTER)",
		    setsockopt(i6sock >= 0 ? i6sock : usock, IPPROTO_IPV6, OPT_IPV6_MSFILTER, buf, 16), EPERM);
		errno = 0;
		check_errno("deny: ioctl(USB_SET_POWER_MODE)", ioctl(pfd[0], IOC_USB_SET_PWR, &n), EPERM);
	} else if (strcmp(cls, "develop") == 0) {
		int ptm;
		test_fork_ok("allow: fork()+ptrace(PT_TRACE_ME)+waitpid()", 1);
		errno = 0;
		isock = socket(AF_INET, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET)", isock >= 0);
		if (isock >= 0) {
			errno = 0;
			check_ok("allow: setsockopt(TCP_NODELAY)",
			    setsockopt(isock, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one)) == 0);
		}
		errno = 0;
		ptm = posix_openpt(O_RDWR);
		check_ok("allow: posix_openpt(O_RDWR)", ptm >= 0);
		if (ptm >= 0)
			close(ptm);
		errno = 0;
		i6sock = socket(AF_INET6, SOCK_STREAM, 0);
		check_ok("allow: socket(AF_INET6)", i6sock >= 0);
		errno = 0;
		check_errno("deny: kqueuex()", (int)syscall(SYS_kqueuex, 0), ENOSYS);
		errno = 0;
		check_errno("deny: setsockopt(IPV6_MSFILTER)",
		    setsockopt(i6sock >= 0 ? i6sock : usock, IPPROTO_IPV6, OPT_IPV6_MSFILTER, buf, 16), EPERM);
		errno = 0;
		check_errno("deny: ioctl(USB_SET_POWER_MODE)", ioctl(pfd[0], IOC_USB_SET_PWR, &n), EPERM);
	} else {
		fprintf(stderr, "unknown class: %s\n", cls);
		return (2);
	}

	if (i6sock >= 0)
		close(i6sock);
	if (isock >= 0)
		close(isock);
	if (usock >= 0)
		close(usock);
	if (pfd[0] >= 0)
		close(pfd[0]);
	if (pfd[1] >= 0)
		close(pfd[1]);
	return (fails ? 1 : 0);
}
