/* An application that asks WinSparkle whether there is a newer version of it. No CRT.
 *
 *   sparkle.exe <address of the appcast> <own version> [<public key of its updates, base64>]
 *
 * Prints "sparkle: newer", "sparkle: none newer", "sparkle: error" or "sparkle: no answer" and exits
 * with 0, 1, 2 or 3.
 */
typedef void *H; typedef unsigned DWORD; typedef unsigned short W;
#define K __declspec(dllimport) __stdcall
K H GetStdHandle(DWORD); K int WriteFile(H, const void *, DWORD, DWORD *, void *);
K void ExitProcess(unsigned); K char *GetCommandLineA(void); K H LoadLibraryA(const char *);
K void *GetProcAddress(H, const char *); K H CreateEventA(void *, int, int, const char *);
K int SetEvent(H); K DWORD WaitForSingleObject(H, DWORD);

static void out(const char *s) { DWORD n = 0, w; while (s[n]) n++; WriteFile(GetStdHandle((DWORD)-11), s, n, &w, 0); }
static H over; static volatile long answer = 3;
static void tell(long a) { if (__atomic_exchange_n(&answer, a, __ATOMIC_SEQ_CST) == 3) SetEvent(over); }
static void found(void) { tell(0); }
static void none(void) { tell(1); }
static void error(void) { tell(2); }
/* The next word of the command line; none has quotes. */
static char *word(char **p) {
    char *s = *p; while (*s == ' ') s++;
    char *e = s; while (*e && *e != ' ') e++;
    *p = *e ? e + 1 : e; *e = 0; return s;
}
static H dll;
static void *f(const char *name) {
    void *p = GetProcAddress(dll, name);
    if (!p) { out("sparkle: missing "); out(name); out("\n"); ExitProcess(9); }
    return p;
}
void mainCRTStartup(void) {
    static const char *say[] = {"sparkle: newer\n", "sparkle: none newer\n", "sparkle: error\n", "sparkle: no answer\n"};
    char *line = GetCommandLineA();
    if (*line == '"') { line++; while (*line && *line != '"') line++; if (*line) line++; } else word(&line);
    char *url = word(&line), *version = word(&line), *key = word(&line);
    W v[32]; int n = 0; for (; version[n] && n < 31; n++) v[n] = (unsigned char)version[n]; v[n] = 0;
    if (!(dll = LoadLibraryA("WinSparkle.dll"))) { out("sparkle: WinSparkle.dll doesn't load\n"); ExitProcess(9); }
    over = CreateEventA(0, 1, 0, 0);
    ((void (*)(const char *))f("win_sparkle_set_appcast_url"))(url);
    ((void (*)(const W *, const W *, const W *))f("win_sparkle_set_app_details"))(L"Atrium", L"Sparkle check", v);
    if (*key && !((int (*)(const char *))f("win_sparkle_set_eddsa_public_key"))(key)) { out("sparkle: key refused\n"); ExitProcess(9); }
    ((void (*)(int))f("win_sparkle_set_automatic_check_for_updates"))(0);
    ((void (*)(void *))f("win_sparkle_set_did_find_update_callback"))(found);
    ((void (*)(void *))f("win_sparkle_set_did_not_find_update_callback"))(none);
    ((void (*)(void *))f("win_sparkle_set_error_callback"))(error);
    ((void (*)(void))f("win_sparkle_init"))();
    ((void (*)(void))f("win_sparkle_check_update_without_ui"))();
    WaitForSingleObject(over, 60000);
    out(say[answer]);
    if (answer == 0) {                          /* now it opens a window of its own: time for that to go wrong */
        WaitForSingleObject(CreateEventA(0, 1, 0, 0), 4000);
        out("sparkle: and still running\n");
    }
    ExitProcess((unsigned)answer);
}
