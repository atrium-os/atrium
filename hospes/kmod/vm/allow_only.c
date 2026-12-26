/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * allow_only.c -- test of hospes_trap's allow-only mode (HOSPES_TRAP_ALLOW_ONLY).
 *
 * Registers the text of every loaded object except this program as the only
 * callers allowed (the kernel adds its signal trampoline); then makes system calls
 * from its own text (must raise SIGSYS and not run) and through libc (must
 * run), in the parent and in a forked child. Prints PASS/FAIL lines and
 * "allow_only: N failed".
 */
#include <sys/param.h>
#include <sys/wait.h>

#include <link.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>
#include <unistd.h>

/* SYS_systrap in our kernel's syscalls.master. */
#define	SYS_SYSTRAP	608
#define	OP_ADD		1
#define	OP_ALLOW_ONLY	4
#define	OP_ALLOW_ADD	5

static int trap_nr;
static volatile sig_atomic_t trapped;
static int failed;

static void
check(int good, const char *what)
{
	printf("%s %s\n", good ? "PASS" : "FAIL", what);
	if (!good)
		failed++;
}

/* A system call instruction in this program's own text. */
static long
raw_getpid(void)
{
	long r;

	__asm__ volatile("syscall" : "=a"(r) : "a"(20L) : "rcx", "r11", "memory");
	return (r);
}

static void
on_sigsys(int sig, siginfo_t *si, void *ucv)
{
	ucontext_t *uc = ucv;

	(void)sig;
	(void)si;
	trapped++;
	uc->uc_mcontext.mc_rax = -78;	/* what the caller sees: not run */
}

/*
 * A child tries getpid through `int $0x80` or `sysenter`. What must hold: the
 * call has no effect, i.e. the child's pid does not come back. Which way it
 * was stopped is printed, so a kernel change shows: SIGSYS is the hook; any
 * other signal is the fault a 64-bit process gets for an entry this kernel
 * does not have (no COMPAT_FREEBSD32); "returned" means the instruction ran
 * and the kernel answered something other than the pid.
 */
static int
other_entry(int sysenter)
{
	const char *name = sysenter ? "sysenter" : "int $0x80";
	int status;
	long r = 0;
	pid_t pid;

	fflush(stdout);
	pid = fork();
	if (pid == 0) {
		long me = getpid();

		signal(SIGSYS, SIG_DFL);
		if (sysenter)
			__asm__ volatile("sysenter" : "=a"(r) : "a"(20L) : "rcx", "rdx", "r11", "memory");
		else
			__asm__ volatile("int $0x80" : "=a"(r) : "a"(20L) : "rcx", "r11", "memory");
		_exit(r == me ? 1 : 2);
	}
	if (pid < 0 || waitpid(pid, &status, 0) != pid)
		return (0);
	if (WIFSIGNALED(status)) {
		printf("note %s: stopped by signal %d (%s)\n", name, WTERMSIG(status),
		    WTERMSIG(status) == SIGSYS ? "SIGSYS, the hook" : "a fault, not the hook");
		return (1);
	}
	if (WIFEXITED(status) && WEXITSTATUS(status) == 2) {
		printf("note %s: returned without the pid\n", name);
		return (1);
	}
	printf("note %s: the call ran (status %#x)\n", name, status);
	return (0);
}

static int
add_object(struct dl_phdr_info *info, size_t size, void *arg)
{
	int *n = arg;

	(void)size;
	if (info->dlpi_name == NULL || info->dlpi_name[0] == '\0' ||
	    strstr(info->dlpi_name, "allow_only") != NULL)
		return (0);	/* this program: not allowed */
	for (int i = 0; i < info->dlpi_phnum; i++) {
		const Elf_Phdr *ph = &info->dlpi_phdr[i];

		if (ph->p_type != PT_LOAD || (ph->p_flags & PF_X) == 0)
			continue;
		if (syscall(trap_nr, OP_ALLOW_ADD, info->dlpi_addr + ph->p_vaddr,
		    ph->p_memsz) != 0)
			return (1);
		(*n)++;
	}
	return (0);
}

int
main(void)
{
	struct sigaction sa = { .sa_sigaction = on_sigsys, .sa_flags = SA_SIGINFO };
	int n = 0, status;
	pid_t pid;

	setvbuf(stdout, NULL, _IONBF, 0);
	trap_nr = SYS_SYSTRAP;
	if (syscall(trap_nr, 3 /* count */, 0, 0) != 0) {
		printf("FAIL no systrap(2) (kernel without it, or hospes_trap.ko not loaded)\nallow_only: 1 failed\n");
		return (1);
	}
	sigaction(SIGSYS, &sa, NULL);

	check(raw_getpid() == getpid(), "before: a call from this program's text runs");
	check(syscall(trap_nr, OP_ALLOW_ONLY, 0, 0) != 0, "allow-only with no table is refused");

	check(dl_iterate_phdr(add_object, &n) == 0 && n > 0, "library text registered");
	check(raw_getpid() == getpid(), "while the table is being built nothing traps");
	check(syscall(trap_nr, OP_ALLOW_ONLY, 0, 0) == 0, "allow-only accepted from libc");

	trapped = 0;
	check(raw_getpid() == -78 && trapped == 1, "a call from this program's text traps and does not run");
	check(getpid() > 0 && trapped == 1, "a call through libc runs");
	check(syscall(trap_nr, OP_ALLOW_ADD, (uintptr_t)&raw_getpid & ~0xfffUL, 0x1000) != 0 &&
	    syscall(trap_nr, OP_ADD, (uintptr_t)&raw_getpid & ~0xfffUL, 0x1000) != 0,
	    "the sealed table takes no more ranges of either kind");
	trapped = 0;
	check(raw_getpid() == -78 && trapped == 1, "and still traps after the refused add");

	fflush(stdout);
	pid = fork();
	if (pid == 0) {
		trapped = 0;
		_exit(raw_getpid() == -78 && trapped == 1 ? 0 : 1);
	}
	check(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
	    WEXITSTATUS(status) == 0, "a forked child traps the same way");

	/* The other two ways into the kernel must not get a call through either. */
	check(other_entry(0), "int $0x80 from this program's text runs no system call");
	check(other_entry(1), "sysenter from this program's text runs no system call");

	printf("allow_only: %d failed\n", failed);
	return (failed != 0);
}
