#include <stdio.h>

extern int hello_meson_answer(void);

int main(void) {
#if HELLO_ENABLE_BANNER
    printf("hello-meson[%s]:%s:%d\n", HELLO_GREETING_TAG, __FILE__, hello_meson_answer());
#else
    printf("%s:%d\n", __FILE__, hello_meson_answer());
#endif
    return 0;
}
