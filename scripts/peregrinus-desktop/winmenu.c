/* A Windows program with a menu and standard controls and no drawing of its
 * own, for scripts/installer-apps-vm-check.sh: on Atrium its controls are
 * drawn as Fresco nodes and its menu goes to Forum's bar
 * (docs/spec/peregrinus.md §12). It says on its output what was chosen, and
 * the colour Windows programs ask the system for. No C runtime. */
#include <stdint.h>

typedef struct { int32_t l, t, r, b; } RECT;
typedef struct { void *hwnd; uint32_t msg; uint64_t w; int64_t l; uint32_t time; int32_t x, y; } MSG;
typedef struct {
    uint32_t size, style;
    int64_t (*proc)(void *, uint32_t, uint64_t, int64_t);
    int32_t cls, wnd;
    void *inst, *icon, *cursor, *brush;
    const uint16_t *menu, *name;
    void *small;
} WNDCLASSEXW;

#define API __declspec(dllimport)
API void *GetStdHandle(uint32_t);
API int WriteFile(void *, const void *, uint32_t, uint32_t *, void *);
API __attribute__((noreturn)) void ExitProcess(uint32_t);
API uint16_t RegisterClassExW(const WNDCLASSEXW *);
API void *CreateWindowExW(uint32_t, const uint16_t *, const uint16_t *, uint32_t, int32_t, int32_t, int32_t, int32_t,
    void *, void *, void *, void *);
API int ShowWindow(void *, int);
API int GetMessageW(MSG *, void *, uint32_t, uint32_t);
API int TranslateMessage(const MSG *);
API int64_t DispatchMessageW(const MSG *);
API int64_t DefWindowProcW(void *, uint32_t, uint64_t, int64_t);
API int DestroyWindow(void *);
API void PostQuitMessage(int);
API void *CreateMenu(void);
API void *CreatePopupMenu(void);
API int AppendMenuW(void *, uint32_t, uint64_t, const uint16_t *);
API uint32_t GetSysColor(int);

int _fltused = 0;
#define W(s) ((const uint16_t *)L##s)

static void say(const char *what, uint32_t n)
{
    char b[64];
    uint32_t i = 0, done;
    while (*what && i < 40) b[i++] = *what++;
    b[i++] = ' ';
    for (int s = 20; s >= 0; s -= 4) b[i++] = "0123456789abcdef"[(n >> s) & 15];
    b[i++] = '\n';
    WriteFile(GetStdHandle((uint32_t)-11), b, i, &done, 0);
}

static int64_t proc(void *h, uint32_t m, uint64_t w, int64_t l)
{
    switch (m) {
    case 0x0111: /* WM_COMMAND: from a menu, or a button's click */
        if ((w >> 16) == 0) say(l ? "BUTTON" : "MENU", (uint32_t)(w & 0xffff));
        if (!l && (w & 0xffff) == 0x103) DestroyWindow(h);
        return 0;
    case 0x001a: /* WM_SETTINGCHANGE: light and dark */
        say("COLOR", GetSysColor(5));
        return 0;
    case 0x0002: /* WM_DESTROY */
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(h, m, w, l);
}

void mainCRTStartup(void)
{
    WNDCLASSEXW c = { sizeof c, 0, proc, 0, 0, 0, 0, 0, (void *)6, 0, W("winmenu"), 0 };
    void *bar = CreateMenu(), *file = CreatePopupMenu(), *help = CreatePopupMenu(), *h;
    MSG m;

    RegisterClassExW(&c);
    AppendMenuW(file, 0, 0x101, W("&Say hello\tCtrl+H"));
    AppendMenuW(file, 0x800, 0, 0);
    AppendMenuW(file, 0, 0x103, W("E&xit"));
    AppendMenuW(help, 0, 0x110, W("&About"));
    AppendMenuW(bar, 0x10, (uint64_t)file, W("&File"));
    AppendMenuW(bar, 0x10, (uint64_t)help, W("&Help"));
    h = CreateWindowExW(0, W("winmenu"), W("Menu test"), 0x02cf0000, 60, 60, 460, 260, 0, bar, 0, 0);
    CreateWindowExW(0, W("STATIC"), W("A Windows program on Atrium"), 0x50000000, 20, 16, 400, 24, h, 0, 0, 0);
    CreateWindowExW(0x200, W("EDIT"), W("some text"), 0x50810080, 20, 48, 300, 28, h, (void *)0x201, 0, 0);
    CreateWindowExW(0, W("BUTTON"), W("A check box"), 0x50010003, 20, 90, 300, 24, h, (void *)0x202, 0, 0);
    CreateWindowExW(0, W("BUTTON"), W("Press me"), 0x50010001, 20, 130, 120, 32, h, (void *)0x203, 0, 0);
    ShowWindow(h, 1);
    say("COLOR", GetSysColor(5));
    say("WINDOW", h != 0);
    while (GetMessageW(&m, 0, 0, 0) > 0) {
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
    say("END", (uint32_t)m.w);
    ExitProcess((uint32_t)m.w);
}
