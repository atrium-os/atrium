#include <stdio.h>

extern int hello_helper_answer(void);

int main(void) {
#if HELLO_ENABLE_BANNER
    printf("hello-cmake[%s]:%s:%d\n", HELLO_GREETING_TAG, __FILE__, hello_helper_answer());
#else
    printf("%s:%d\n", __FILE__, hello_helper_answer());
#endif
    return 0;
}
