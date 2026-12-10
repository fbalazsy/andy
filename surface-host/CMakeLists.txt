cmake_minimum_required(VERSION 3.20)
project(andy_surface_host_tests LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_C_STANDARD 11)

find_package(PkgConfig REQUIRED)
pkg_check_modules(WAYLAND_SERVER REQUIRED IMPORTED_TARGET wayland-server)
pkg_check_modules(WAYLAND_CLIENT REQUIRED IMPORTED_TARGET wayland-client)
pkg_check_modules(LIBDRM REQUIRED IMPORTED_TARGET libdrm)

find_program(WAYLAND_SCANNER wayland-scanner REQUIRED)

set(GEN_DIR "${CMAKE_CURRENT_BINARY_DIR}/generated")
file(MAKE_DIRECTORY "${GEN_DIR}")

function(gen_wayland_protocol XML_PATH BASE_NAME)
    add_custom_command(
        OUTPUT "${GEN_DIR}/${BASE_NAME}-server-protocol.h"
        COMMAND "${WAYLAND_SCANNER}" server-header "${XML_PATH}" "${GEN_DIR}/${BASE_NAME}-server-protocol.h"
        DEPENDS "${XML_PATH}"
        VERBATIM
    )
    add_custom_command(
        OUTPUT "${GEN_DIR}/${BASE_NAME}-client-protocol.h"
        COMMAND "${WAYLAND_SCANNER}" client-header "${XML_PATH}" "${GEN_DIR}/${BASE_NAME}-client-protocol.h"
        DEPENDS "${XML_PATH}"
        VERBATIM
    )
    add_custom_command(
        OUTPUT "${GEN_DIR}/${BASE_NAME}-protocol.c"
        COMMAND "${WAYLAND_SCANNER}" private-code "${XML_PATH}" "${GEN_DIR}/${BASE_NAME}-protocol.c"
        DEPENDS "${XML_PATH}"
        VERBATIM
    )
endfunction()

gen_wayland_protocol("${CMAKE_CURRENT_SOURCE_DIR}/protocols/xdg-shell.xml" "xdg-shell")
gen_wayland_protocol("${CMAKE_CURRENT_SOURCE_DIR}/protocols/linux-dmabuf-v1.xml" "linux-dmabuf-unstable-v1")

add_library(andy_surface_host_core STATIC
    jni/wayland_host.cpp
    jni/host_presentation.cpp
    "${GEN_DIR}/xdg-shell-protocol.c"
    "${GEN_DIR}/linux-dmabuf-unstable-v1-protocol.c"
    "${GEN_DIR}/xdg-shell-server-protocol.h"
    "${GEN_DIR}/linux-dmabuf-unstable-v1-server-protocol.h"
)
target_include_directories(andy_surface_host_core PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/jni"
    "${GEN_DIR}"
)
target_link_libraries(andy_surface_host_core PUBLIC
    PkgConfig::WAYLAND_SERVER
    PkgConfig::LIBDRM
    pthread
)
target_compile_options(andy_surface_host_core PRIVATE
    $<$<COMPILE_LANGUAGE:CXX>:-Wall -Wextra -Werror -Wno-unused-parameter>
)

add_executable(test_wayland_host
    tests/test_wayland_host.cpp
    "${GEN_DIR}/xdg-shell-client-protocol.h"
    "${GEN_DIR}/linux-dmabuf-unstable-v1-client-protocol.h"
)
target_link_libraries(test_wayland_host PRIVATE
    andy_surface_host_core
    PkgConfig::WAYLAND_CLIENT
    PkgConfig::LIBDRM
    pthread
)
target_compile_options(test_wayland_host PRIVATE -Wall -Wextra -Werror -Wno-unused-parameter)

add_executable(surface_host_runner
    tests/surface_host_runner.cpp
)
target_link_libraries(surface_host_runner PRIVATE
    andy_surface_host_core
    pthread
)
target_compile_options(surface_host_runner PRIVATE -Wall -Wextra -Werror -Wno-unused-parameter)

enable_testing()
add_test(NAME test_wayland_host COMMAND test_wayland_host)
