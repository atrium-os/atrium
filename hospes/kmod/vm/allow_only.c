/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * allow_only.c -- test of hospes_trap's allow-only mode (HOSPES_TRAP_ALLOW_ONLY).
 *
 * Registers the text of every loaded object except this program, and the
 * signal trampoline, as the only callers allowed; then makes system calls
 * from its own text (must raise SIGSYS and not run) and through libc (must
 * run), in the parent and in a forked child. Prints PASS/FAIL lines and
 * "allow_only: N failed".
 */
#include <sys/param.h>
#include <sys/module.h>
#include <sys/sysctl.h>
#include <sys/user.h>
#include <sys/wait.h>

#include <link.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>
#include <unistd.h>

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
	struct module_stat st = { .version = sizeof(st) };
	struct kinfo_sigtramp kst;
	int mib[4] = { CTL_KERN, KERN_PROC, KERN_PROC_SIGTRAMP, getpid() };
	size_t len = sizeof(kst);
	struct sigaction sa = { .sa_sigaction = on_sigsys, .sa_flags = SA_SIGINFO };
	int id, n = 0, status;
	pid_t pid;

	setvbuf(stdout, NULL, _IONBF, 0);
	id = modfind("sys/hospes_trap");
	if (id < 0 || modstat(id, &st) != 0) {
		printf("FAIL no hospes_trap module\nallow_only: 1 failed\n");
		return (1);
	}
	trap_nr = st.data.intval;
	sigaction(SIGSYS, &sa, NULL);

	check(raw_getpid() == getpid(), "before: a call from this program's text runs");
	check(syscall(trap_nr, OP_ALLOW_ONLY, 0, 0) != 0, "allow-only with no table is refused");

	check(sysctl(mib, 4, &kst, &len, NULL, 0) == 0, "signal trampoline found");
	check(syscall(trap_nr, OP_ALLOW_ADD, (uintptr_t)kst.ksigtramp_start,
	    (uintptr_t)kst.ksigtramp_end - (uintptr_t)kst.ksigtramp_start) == 0,
	    "signal trampoline registered");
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

	printf("allow_only: %d failed\n", failed);
	return (failed != 0);
}
