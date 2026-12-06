cmake_minimum_required(VERSION 3.16)
project(hello_cmake C)

set(HELLO_GREETING_TAG "atrium" CACHE STRING "Greeting tag compiled into hello-cmake")
option(HELLO_ENABLE_BANNER "Emit greeting banner" ON)

add_library(hellohelper SHARED helper.c)
set_target_properties(hellohelper PROPERTIES OUTPUT_NAME "hellohelper")

add_executable(hello-cmake main.c)
target_compile_definitions(hello-cmake PRIVATE
    HELLO_GREETING_TAG="${HELLO_GREETING_TAG}"
)
if(HELLO_ENABLE_BANNER)
    target_compile_definitions(hello-cmake PRIVATE HELLO_ENABLE_BANNER=1)
else()
    target_compile_definitions(hello-cmake PRIVATE HELLO_ENABLE_BANNER=0)
endif()
target_link_libraries(hello-cmake PRIVATE hellohelper)

install(TARGETS hello-cmake RUNTIME DESTINATION bin)
install(TARGETS hellohelper LIBRARY DESTINATION lib)
